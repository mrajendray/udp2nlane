// udp2ntcp: carry one UDP flow (for example WireGuard) over N outbound TCP connections ("lanes").
//
//	client (site_a):  udp2ntcp client -listen 127.0.0.1:3400 -connect relay:8300 -lanes 8 -psk KEY
//	server (relay): udp2ntcp server -listen 0.0.0.0:8300  -forward 127.0.0.1:51820 -psk KEY
//
// Every datagram is framed (len u16, seq u32) and sent on the least-loaded lane, so ONE inner flow can use ALL lanes.
// The receiver puts the datagrams back in order (bounded wait) before handing them to the UDP socket, so the inner TCP does not
// see the reordering that per-packet striping over independent TCP connections causes.
// Per-lane socket options (BBR, TCP_NODELAY, TCP_NOTSENT_LOWAT, SO_SNDBUF) are set on the socket, not system-wide.
package main

import (
	"bufio"
	"crypto/hmac"
	"crypto/rand"
	"crypto/sha256"
	"encoding/binary"
	"flag"
	"fmt"
	"io"
	"log"
	"net"
	"os"
	"sync"
	"sync/atomic"
	"syscall"
	"time"
)

const (
	hdrLen     = 6
	maxPayload = 65535
	magic      = "U2N1"
)

var (
	mode     = ""
	fListen  = flag.String("listen", "", "client: UDP address to listen on; server: TCP address to listen on")
	fConnect = flag.String("connect", "", "client: server TCP address")
	fForward = flag.String("forward", "", "server: UDP address to forward to")
	fLanes   = flag.Int("lanes", 8, "client: number of TCP lanes")
	fPSK     = flag.String("psk", "", "shared secret (required)")
	fCC      = flag.String("cc", "bbr", "TCP congestion control for the lanes ('' = system default)")
	fLowat   = flag.Int("lowat", 65536, "TCP_NOTSENT_LOWAT per lane in bytes (0 = off)")
	fSndbuf  = flag.Int("sndbuf", 0, "SO_SNDBUF per lane in bytes (0 = system default / autotune)")
	fRcvbuf  = flag.Int("rcvbuf", 0, "SO_RCVBUF per lane in bytes (0 = system default / autotune)")
	fUDPbuf  = flag.Int("udpbuf", 4<<20, "UDP socket buffer in bytes")
	fQueue   = flag.Int("queue", 16, "frames queued per lane before the lane counts as full")
	fWait    = flag.Duration("wait", 30*time.Millisecond, "longest wait for a missing datagram before the gap is skipped")
	fHold    = flag.Int("hold", 8192, "most datagrams held back for reordering")
	fStats   = flag.Duration("stats", 10*time.Second, "print statistics this often (0 = off)")
)

func seqBefore(a, b uint32) bool { return int32(a-b) < 0 } // a is older than b

// ------------------------------------------------------------------ one lane
type lane struct {
	idx                        int
	out                        chan []byte
	alive                      atomic.Bool
	conn                       net.Conn
	mu                         sync.Mutex
	txPk, rxPk, txB, rxB, full atomic.Uint64
	reconnects                 atomic.Uint64
}

// ------------------------------------------------------------------ session (the set of lanes of one UDP flow)
type session struct {
	id        [8]byte
	lanes     []*lane
	udp       *net.UDPConn
	peer      atomic.Pointer[net.UDPAddr] // client mode: where replies go (last sender of the local UDP socket)
	connected bool                        // server mode: udp is connected to the forward address
	seq       uint32
	rr        int
	txMu      sync.Mutex

	rmu                                        sync.Mutex
	next                                       uint32
	started                                    bool
	held                                       map[uint32][]byte
	oldest                                     time.Time
	delivered, late, skipped, reordered, drops atomic.Uint64
	lastRx                                     atomic.Int64
}

func newSession(id [8]byte, n int, udp *net.UDPConn, connected bool) *session {
	s := &session{id: id, udp: udp, connected: connected, held: map[uint32][]byte{}}
	for i := 0; i < n; i++ {
		s.lanes = append(s.lanes, &lane{idx: i, out: make(chan []byte, *fQueue)})
	}
	go s.reorderTicker()
	return s
}

// send frames one datagram and puts it on the least loaded live lane; drops it if every lane is full (bounded queue = bounded delay)
func (s *session) send(p []byte) {
	if len(p) > maxPayload {
		return
	}
	s.txMu.Lock()
	seq := s.seq
	s.seq++
	var best *lane
	bl := 1 << 30
	n := len(s.lanes)
	for k := 0; k < n; k++ {
		l := s.lanes[(s.rr+k)%n]
		if !l.alive.Load() {
			continue
		}
		if q := len(l.out); q < bl && q < cap(l.out) {
			best, bl = l, q
			if q == 0 {
				break
			}
		}
	}
	s.rr = (s.rr + 1) % n
	if best == nil {
		s.txMu.Unlock()
		s.drops.Add(1)
		return
	}
	fr := make([]byte, hdrLen+len(p))
	binary.BigEndian.PutUint16(fr[0:2], uint16(len(p)))
	binary.BigEndian.PutUint32(fr[2:6], seq)
	copy(fr[hdrLen:], p)
	select {
	case best.out <- fr:
	default:
		best.full.Add(1)
		s.drops.Add(1)
	}
	s.txMu.Unlock()
}

func (s *session) deliver(p []byte) {
	if s.connected {
		s.udp.Write(p)
	} else if a := s.peer.Load(); a != nil {
		s.udp.WriteToUDP(p, a)
	}
	s.delivered.Add(1)
}

// push is called by the lane readers
func (s *session) push(seq uint32, p []byte) {
	s.rmu.Lock()
	defer s.rmu.Unlock()
	s.lastRx.Store(time.Now().UnixNano())
	if !s.started {
		s.started, s.next = true, seq
	}
	switch {
	case seq == s.next:
		s.deliver(p)
		s.next++
		s.flushLocked()
	case seqBefore(seq, s.next): // arrived after its gap was skipped: still hand it over, WireGuard accepts reordering
		s.late.Add(1)
		s.deliver(p)
	default:
		if len(s.held) == 0 {
			s.oldest = time.Now()
		}
		s.held[seq] = append([]byte(nil), p...)
		s.reordered.Add(1)
		if len(s.held) > *fHold {
			s.skipLocked()
		}
	}
}

func (s *session) flushLocked() {
	for {
		p, ok := s.held[s.next]
		if !ok {
			break
		}
		delete(s.held, s.next)
		s.deliver(p)
		s.next++
	}
	if len(s.held) > 0 {
		s.oldest = time.Now()
	}
}

func (s *session) skipLocked() {
	if len(s.held) == 0 {
		return
	}
	var min uint32
	first := true
	for k := range s.held {
		if first || seqBefore(k, min) {
			min, first = k, false
		}
	}
	s.skipped.Add(uint64(min - s.next))
	s.next = min
	s.flushLocked()
}

func (s *session) reorderTicker() {
	t := time.NewTicker(2 * time.Millisecond)
	for range t.C {
		s.rmu.Lock()
		if len(s.held) > 0 && time.Since(s.oldest) > *fWait {
			s.skipLocked()
		}
		s.rmu.Unlock()
	}
}

// ------------------------------------------------------------------ lane I/O
func tune(c net.Conn) {
	if tc, ok := c.(*net.TCPConn); ok {
		tc.SetNoDelay(true)
		if *fSndbuf > 0 {
			tc.SetWriteBuffer(*fSndbuf)
		}
		if *fRcvbuf > 0 {
			tc.SetReadBuffer(*fRcvbuf)
		}
		if rc, err := tc.SyscallConn(); err == nil {
			rc.Control(func(fd uintptr) {
				if *fLowat > 0 {
					syscall.SetsockoptInt(int(fd), syscall.IPPROTO_TCP, 25, *fLowat) // TCP_NOTSENT_LOWAT
				}
				if *fCC != "" {
					if err := syscall.SetsockoptString(int(fd), syscall.IPPROTO_TCP, 13, *fCC); err != nil { // TCP_CONGESTION
						ccWarn.Do(func() { log.Printf("warning: cannot set congestion control %q: %v", *fCC, err) })
					}
				}
			})
		}
	}
}

var ccWarn sync.Once

func (l *lane) run(s *session, c net.Conn) {
	l.mu.Lock()
	l.conn = c
	l.mu.Unlock()
	// drop frames queued for the previous connection of this lane
	for len(l.out) > 0 {
		<-l.out
	}
	l.alive.Store(true)
	quit := make(chan struct{})
	wdone := make(chan struct{})
	go func() { // writer: ends when the connection fails or the reader below has ended
		defer close(wdone)
		w := bufio.NewWriterSize(c, 64<<10)
		for {
			select {
			case fr := <-l.out:
				if _, err := w.Write(fr); err != nil {
					c.Close()
					return
				}
				l.txPk.Add(1)
				l.txB.Add(uint64(len(fr)))
				for len(l.out) > 0 {
					fr = <-l.out
					if _, err := w.Write(fr); err != nil {
						c.Close()
						return
					}
					l.txPk.Add(1)
					l.txB.Add(uint64(len(fr)))
				}
				if err := w.Flush(); err != nil {
					c.Close()
					return
				}
			case <-quit:
				return
			}
		}
	}()
	// reader (this goroutine)
	r := bufio.NewReaderSize(c, 64<<10)
	var h [hdrLen]byte
	for {
		if _, err := io.ReadFull(r, h[:]); err != nil {
			break
		}
		n := int(binary.BigEndian.Uint16(h[0:2]))
		seq := binary.BigEndian.Uint32(h[2:6])
		p := make([]byte, n)
		if _, err := io.ReadFull(r, p); err != nil {
			break
		}
		l.rxPk.Add(1)
		l.rxB.Add(uint64(n + hdrLen))
		s.push(seq, p)
	}
	c.Close()
	close(quit)
	<-wdone
	l.mu.Lock()
	if l.conn == c { // not replaced by a newer connection meanwhile
		l.alive.Store(false)
	}
	l.mu.Unlock()
}

func mac(sid []byte, idx, n int) []byte {
	m := hmac.New(sha256.New, []byte(*fPSK))
	m.Write([]byte(magic))
	m.Write(sid)
	m.Write([]byte{byte(idx), byte(n)})
	return m.Sum(nil)
}

// ------------------------------------------------------------------ client
func runClient() {
	laddr, err := net.ResolveUDPAddr("udp", *fListen)
	must(err)
	udp, err := net.ListenUDP("udp", laddr)
	must(err)
	udp.SetReadBuffer(*fUDPbuf)
	udp.SetWriteBuffer(*fUDPbuf)
	var id [8]byte
	rand.Read(id[:])
	s := newSession(id, *fLanes, udp, false)
	for i := range s.lanes {
		go func(l *lane) {
			back := 300 * time.Millisecond
			for {
				d := net.Dialer{Timeout: 10 * time.Second}
				c, err := d.Dial("tcp", *fConnect)
				if err == nil {
					tune(c)
					hs := append([]byte(magic), s.id[:]...)
					hs = append(hs, byte(l.idx), byte(len(s.lanes)))
					hs = append(hs, mac(s.id[:], l.idx, len(s.lanes))...)
					c.SetDeadline(time.Now().Add(10 * time.Second))
					if _, err = c.Write(hs); err == nil {
						var ack [1]byte
						if _, err = io.ReadFull(c, ack[:]); err == nil && ack[0] == 1 {
							c.SetDeadline(time.Time{})
							back = 300 * time.Millisecond
							l.reconnects.Add(1)
							l.run(s, c)
						}
					}
					c.Close()
				}
				time.Sleep(back)
				if back < 5*time.Second {
					back *= 2
				}
			}
		}(s.lanes[i])
	}
	go stats(map[string]*session{"client": s})
	buf := make([]byte, 65536)
	for {
		n, a, err := udp.ReadFromUDP(buf)
		if err != nil {
			log.Fatal(err)
		}
		if p := s.peer.Load(); p == nil || p.Port != a.Port || !p.IP.Equal(a.IP) {
			s.peer.Store(a)
		}
		s.send(buf[:n])
	}
}

// ------------------------------------------------------------------ server
func runServer() {
	ln, err := net.Listen("tcp", *fListen)
	must(err)
	faddr, err := net.ResolveUDPAddr("udp", *fForward)
	must(err)
	var mu sync.Mutex
	sessions := map[[8]byte]*session{}
	go func() {
		for range time.Tick(30 * time.Second) { // forget sessions without live lanes and traffic
			mu.Lock()
			for id, s := range sessions {
				alive := false
				for _, l := range s.lanes {
					alive = alive || l.alive.Load()
				}
				if !alive && time.Since(time.Unix(0, s.lastRx.Load())) > 2*time.Minute {
					s.udp.Close()
					delete(sessions, id)
				}
			}
			mu.Unlock()
		}
	}()
	go func() {
		for range time.Tick(*fStats + time.Hour*boolToInt(*fStats == 0)) {
			mu.Lock()
			m := map[string]*session{}
			for id, s := range sessions {
				m[fmt.Sprintf("%x", id[:4])] = s
			}
			mu.Unlock()
			printStats(m)
		}
	}()
	for {
		c, err := ln.Accept()
		if err != nil {
			log.Fatal(err)
		}
		go func(c net.Conn) {
			tune(c)
			c.SetDeadline(time.Now().Add(10 * time.Second))
			hs := make([]byte, len(magic)+8+2+32)
			if _, err := io.ReadFull(c, hs); err != nil || string(hs[:4]) != magic {
				c.Close()
				return
			}
			var id [8]byte
			copy(id[:], hs[4:12])
			idx, n := int(hs[12]), int(hs[13])
			if !hmac.Equal(hs[14:], mac(id[:], idx, n)) || idx >= n || n == 0 || n > 64 {
				c.Close()
				return
			}
			mu.Lock()
			s := sessions[id]
			if s == nil {
				udp, err := net.DialUDP("udp", &net.UDPAddr{IP: net.IPv4(127, 0, 0, 1)}, faddr)
				if err != nil {
					mu.Unlock()
					c.Close()
					log.Print(err)
					return
				}
				udp.SetReadBuffer(*fUDPbuf)
				udp.SetWriteBuffer(*fUDPbuf)
				s = newSession(id, n, udp, true)
				sessions[id] = s
				go func() { // replies from the WireGuard server go back over the lanes
					buf := make([]byte, 65536)
					for {
						k, err := udp.Read(buf)
						if err != nil {
							return
						}
						s.send(buf[:k])
					}
				}()
			}
			mu.Unlock()
			if idx >= len(s.lanes) {
				c.Close()
				return
			}
			c.SetDeadline(time.Time{})
			c.Write([]byte{1})
			l := s.lanes[idx]
			l.reconnects.Add(1)
			l.mu.Lock()
			if l.conn != nil {
				l.conn.Close()
			}
			l.mu.Unlock()
			l.run(s, c)
		}(c)
	}
}

func boolToInt(b bool) time.Duration {
	if b {
		return 1
	}
	return 0
}

// ------------------------------------------------------------------ stats, main
func stats(m map[string]*session) {
	if *fStats == 0 {
		return
	}
	for range time.Tick(*fStats) {
		printStats(m)
	}
}

func printStats(m map[string]*session) {
	for name, s := range m {
		line := fmt.Sprintf("[%s] delivered=%d reordered=%d late=%d skipped=%d drops=%d held=%d lanes:", name, s.delivered.Load(), s.reordered.Load(), s.late.Load(), s.skipped.Load(), s.drops.Load(), len(s.held))
		for _, l := range s.lanes {
			up := 0
			if l.alive.Load() {
				up = 1
			}
			line += fmt.Sprintf(" %d{up=%d tx=%d rx=%d q=%d full=%d re=%d}", l.idx, up, l.txPk.Load(), l.rxPk.Load(), len(l.out), l.full.Load(), l.reconnects.Load())
		}
		log.Print(line)
	}
}

func must(err error) {
	if err != nil {
		log.Fatal(err)
	}
}

func main() {
	if len(os.Args) < 2 || (os.Args[1] != "client" && os.Args[1] != "server") {
		fmt.Fprintln(os.Stderr, "usage: udp2ntcp client|server [flags]   (see -h)")
		os.Exit(2)
	}
	mode = os.Args[1]
	flag.CommandLine.Parse(os.Args[2:])
	if *fPSK == "" || *fListen == "" {
		log.Fatal("-psk and -listen are required")
	}
	if mode == "client" {
		if *fConnect == "" {
			log.Fatal("client needs -connect")
		}
		runClient()
	} else {
		if *fForward == "" {
			log.Fatal("server needs -forward")
		}
		runServer()
	}
}
