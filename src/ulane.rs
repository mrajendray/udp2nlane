//! UDP lane, step 2 of .agent/kb/UDPLANE.md: one lane carried in UDP datagrams, WITHOUT repair (no retransmission, no FEC, no congestion rule, no header tag, no migration).
//! The point of this step is the CPU gate (UDPLANE section 14 f): what a datagram lane costs per Mbit against plain WireGuard. A lost datagram is a lost frame; the session
//! reorder buffer skips it after its wait, exactly like plain WireGuard over a lossy line.
//!
//! Datagram: type(1) | token(8, LE) | pn(4, LE) | flags(1) | [ack block 16] | frames...      (DHDR = 14)
//!   flags bit 0: an ack block follows; bit 1: ack-eliciting without frames (keepalive).
//!   ack block: largest pn (4) | ack delay in us (4) | window (8): bit k = pn (largest - k) was received.
//! Handshake (UDP, the U2N4 messages): HELLO (client, >= 40 bytes so the answer is never bigger than the question) -> CHAL (server: magic + challenge, kept per source address
//! for 10 s) -> AUTH (client: the 122-byte signed message) -> ACCEPT (server: the lane token + the 73-byte signed answer). Both client messages are retransmitted by a timer.
use super::*;

pub const T_HELLO: u8 = 1;
pub const T_CHAL: u8 = 2;
pub const T_AUTH: u8 = 3;
pub const T_ACCEPT: u8 = 4;
pub const T_DATA: u8 = 5;
pub const T_RESET: u8 = 6; // server -> client: data for a token the server does not know (it restarted): re-dial now. Unauthenticated in step 2 (the header tag is a later step).
const DHDR: usize = 14;
const ACKB: usize = 16;
pub const MTU: usize = 1450;
const ACK_EVERY: u32 = 8;
const ACK_DELAY_NS: i64 = 5_000_000;
const KEEPALIVE: Duration = Duration::from_secs(15);
const DEAD_NO_ACK_NS: i64 = 2_000_000_000; // ack-eliciting datagrams out and nothing acknowledged for this long: the lane is dead
const DEAD_SILENCE_NS: i64 = 20_000_000_000; // nothing received at all (a live peer sends a keepalive every 15 s)
const RING: usize = 4096;
const BATCH: usize = 32; // datagrams per sendmmsg

struct Rx {
    any: bool,
    largest: u32,
    win: u64,
    largest_ns: i64,
    pending: bool,
    first_ns: i64,
    count: u32,
}

/// the per-connection state of a UDP lane (one per handshake; a re-dial makes a new one)
pub struct UState {
    pub token: u64,
    pn_tx: AtomicU32,
    sent_ns: Vec<AtomicI64>,
    have_ack: AtomicBool,
    acked_largest: AtomicU32,
    scanned: AtomicU32,
    rx: Mutex<Rx>,
    ack_now: Notify,
    last_rx_ns: AtomicI64,
    last_ack_ns: AtomicI64,
    eliciting_out: AtomicU32, // ack-eliciting datagrams sent since the last ack arrived
    srtt_us: AtomicU32,
    pub dg_tx: AtomicU64,
    pub dg_rx: AtomicU64,
    pub acks_tx: AtomicU64,
    pub acked: AtomicU64, // datagrams the peer confirmed (judged 3 behind its largest ack)
    pub lost: AtomicU64,  // datagrams that were not in the peer's window when judged
    pub srtt_us_pub: AtomicU32,
    inflight: Mutex<InFl>,        // step 3 (a): frames of the datagrams that are not yet judged, until the ack frees them
    pub inflight_n: AtomicU32,    // datagrams in the store (gauge)
    pub inflight_evicted: AtomicU64, // datagrams pushed out of a full store (never judged)
}

/// the inflight store: datagram (pn, number of frames) in send order, and the frames of all of them flat in the same order (one allocation-free push per frame)
struct InFl {
    ents: VecDeque<(u32, u16)>,
    frames: VecDeque<Vec<u8>>,
}

impl UState {
    pub fn new(token: u64) -> UState {
        let now = now_ns();
        UState {
            token,
            pn_tx: AtomicU32::new(0),
            sent_ns: (0..RING).map(|_| AtomicI64::new(0)).collect(),
            have_ack: AtomicBool::new(false),
            acked_largest: AtomicU32::new(0),
            scanned: AtomicU32::new(0),
            rx: Mutex::new(Rx { any: false, largest: 0, win: 0, largest_ns: 0, pending: false, first_ns: 0, count: 0 }),
            ack_now: Notify::new(),
            last_rx_ns: AtomicI64::new(now),
            last_ack_ns: AtomicI64::new(now),
            eliciting_out: AtomicU32::new(0),
            srtt_us: AtomicU32::new(0),
            dg_tx: AtomicU64::new(0),
            dg_rx: AtomicU64::new(0),
            acks_tx: AtomicU64::new(0),
            acked: AtomicU64::new(0),
            lost: AtomicU64::new(0),
            srtt_us_pub: AtomicU32::new(0),
            inflight: Mutex::new(InFl { ents: VecDeque::with_capacity(RING), frames: VecDeque::with_capacity(RING) }),
            inflight_n: AtomicU32::new(0),
            inflight_evicted: AtomicU64::new(0),
        }
    }

    fn rx_note(&self, pn: u32, eliciting: bool, now: i64) {
        let mut wake = false;
        {
            let mut r = self.rx.lock().unwrap();
            if !r.any {
                r.any = true;
                r.largest = pn;
                r.win = 1;
                r.largest_ns = now;
            } else if pn > r.largest {
                let d = pn - r.largest;
                r.win = if d >= 64 { 0 } else { r.win << d };
                r.win |= 1;
                r.largest = pn;
                r.largest_ns = now;
            } else {
                let back = r.largest - pn;
                if back < 64 {
                    r.win |= 1u64 << back;
                }
            }
            if eliciting {
                r.count += 1;
                if !r.pending {
                    r.pending = true;
                    r.first_ns = now;
                    wake = true;
                }
                if r.count >= ACK_EVERY {
                    wake = true;
                }
            }
        }
        if wake {
            self.ack_now.notify_one();
        }
    }

    /// (ack due now, ack pending at all, ns until it is due)
    fn ack_state(&self, now: i64) -> (bool, bool, i64) {
        let r = self.rx.lock().unwrap();
        if !r.pending {
            return (false, false, i64::MAX);
        }
        let left = ACK_DELAY_NS - (now - r.first_ns);
        (r.count >= ACK_EVERY || left <= 0, true, left.max(0))
    }

    fn take_ack(&self, now: i64) -> Option<[u8; ACKB]> {
        let mut r = self.rx.lock().unwrap();
        if !r.pending {
            return None;
        }
        r.pending = false;
        r.count = 0;
        let mut b = [0u8; ACKB];
        b[..4].copy_from_slice(&r.largest.to_le_bytes());
        b[4..8].copy_from_slice(&(((now - r.largest_ns) / 1000).clamp(0, u32::MAX as i64) as u32).to_le_bytes());
        b[8..].copy_from_slice(&r.win.to_le_bytes());
        Some(b)
    }

    fn on_ack(&self, l: &Lane, b: &[u8], now: i64) {
        let largest = u32::from_le_bytes(b[..4].try_into().unwrap());
        let delay_us = u32::from_le_bytes(b[4..8].try_into().unwrap()) as i64;
        let win = u64::from_le_bytes(b[8..16].try_into().unwrap());
        let first = !self.have_ack.swap(true, Relaxed);
        if !first && largest <= self.acked_largest.load(Relaxed) {
            return; // an old ack, or one that tells nothing new
        }
        self.acked_largest.store(largest, Relaxed);
        self.last_ack_ns.store(now, Relaxed);
        self.eliciting_out.store(0, Relaxed);
        let sent = self.sent_ns[largest as usize % RING].load(Relaxed);
        if sent > 0 {
            let rtt = ((now - sent) / 1000 - delay_us).max(1) as u32;
            let old = self.srtt_us.load(Relaxed);
            let srtt = if old == 0 { rtt } else { old - old / 8 + rtt / 8 };
            self.srtt_us.store(srtt, Relaxed);
            self.srtt_us_pub.store(srtt, Relaxed);
            l.rtt_us.store(srtt, Relaxed);
        }
        // judge every datagram at least 3 behind the largest: in the peer's window = acknowledged, not in it = lost
        let to = largest.saturating_sub(3);
        let from = (self.scanned.load(Relaxed) + 1).max(largest.saturating_sub(63));
        let (mut ok, mut bad) = (0u64, 0u64);
        let mut pn = from;
        while pn <= to {
            if (win >> (largest - pn)) & 1 == 1 {
                ok += 1;
            } else {
                bad += 1;
            }
            pn += 1;
        }
        if to > self.scanned.load(Relaxed) {
            self.scanned.store(to, Relaxed);
        }
        self.acked.fetch_add(ok, Relaxed);
        self.lost.fetch_add(bad, Relaxed);
        // step 3 (a): everything judged (at least 3 behind the largest ack) leaves the store, acked or lost; its frame buffers go back to the pool
        if to > 0 {
            let mut g = self.inflight.lock().unwrap();
            if g.ents.front().map_or(false, |e| e.0 <= to) {
                let mut pool = l.fpool.lock().unwrap();
                while let Some(&(p, n)) = g.ents.front() {
                    if p > to {
                        break;
                    }
                    g.ents.pop_front();
                    for _ in 0..n {
                        if let Some(fr) = g.frames.pop_front() {
                            if pool.len() < 8192 {
                                pool.push(fr);
                            }
                        }
                    }
                }
                self.inflight_n.store(g.ents.len() as u32, Relaxed);
            }
        }
    }
}

/// the socket a lane sends on: connected (client) or to the peer's address (server, shared socket)
pub struct USock {
    pub sock: Arc<UdpSocket>,
    pub peer: Option<SocketAddr>,
}

impl USock {
    async fn send(&self, b: &[u8]) -> std::io::Result<usize> {
        match self.peer {
            None => self.sock.send(b).await,
            Some(a) => self.sock.send_to(b, a).await,
        }
    }
}

/// send the datagrams that sit back to back in `big` (their lengths in `sizes`) with one sendmmsg; with `gso`, runs of equal size go out as one message with UDP_SEGMENT (the kernel
/// cuts it into exactly our datagrams again). Returns how many datagrams were accepted.
fn send_batch(fd: i32, peer: Option<SocketAddr>, big: &[u8], sizes: &[usize], gso: bool) -> std::io::Result<usize> {
    const SOL_UDP: i32 = 17;
    const UDP_SEGMENT: i32 = 103;
    let mut sa: libc::sockaddr_in = unsafe { std::mem::zeroed() };
    let mut named = false;
    if let Some(p) = peer {
        match p {
            SocketAddr::V4(v4) => {
                sa.sin_family = libc::AF_INET as u16;
                sa.sin_port = v4.port().to_be();
                sa.sin_addr.s_addr = u32::from_ne_bytes(v4.ip().octets());
                named = true;
            }
            SocketAddr::V6(_) => return Err(std::io::Error::other("ipv6 peers are not supported by the step-2 batch path")),
        }
    }
    let mut iov: Vec<libc::iovec> = Vec::with_capacity(sizes.len());
    let mut off = 0usize;
    for &sz in sizes {
        iov.push(libc::iovec { iov_base: big[off..].as_ptr() as *mut libc::c_void, iov_len: sz });
        off += sz;
    }
    // runs: (first, count)
    let mut runs: Vec<(usize, usize)> = Vec::with_capacity(sizes.len());
    let mut i = 0;
    while i < sizes.len() {
        let mut j = i + 1;
        if gso {
            while j < sizes.len() && sizes[j] == sizes[i] && j - i < 64 && (j - i + 1) * sizes[i] <= 60_000 {
                j += 1;
            }
        }
        runs.push((i, j - i));
        i = j;
    }
    let space = unsafe { libc::CMSG_SPACE(2) } as usize;
    let words = space / 8 + 1;
    let mut ctrl: Vec<u64> = if gso { vec![0u64; words * runs.len()] } else { Vec::new() };
    let mut msgs: Vec<libc::mmsghdr> = Vec::with_capacity(runs.len());
    for (k, &(first, count)) in runs.iter().enumerate() {
        let mut h: libc::msghdr = unsafe { std::mem::zeroed() };
        h.msg_iov = &mut iov[first] as *mut libc::iovec;
        h.msg_iovlen = count as _;
        if named {
            h.msg_name = &mut sa as *mut libc::sockaddr_in as *mut libc::c_void;
            h.msg_namelen = std::mem::size_of::<libc::sockaddr_in>() as u32;
        }
        if gso && count > 1 {
            h.msg_control = ctrl[k * words..].as_mut_ptr() as *mut libc::c_void;
            h.msg_controllen = space as _;
            unsafe {
                let cm = libc::CMSG_FIRSTHDR(&h);
                (*cm).cmsg_level = SOL_UDP;
                (*cm).cmsg_type = UDP_SEGMENT;
                (*cm).cmsg_len = libc::CMSG_LEN(2) as _;
                *(libc::CMSG_DATA(cm) as *mut u16) = sizes[first] as u16;
            }
        }
        msgs.push(libc::mmsghdr { msg_hdr: h, msg_len: 0 });
    }
    let r = unsafe { libc::sendmmsg(fd, msgs.as_mut_ptr(), msgs.len() as _, libc::MSG_DONTWAIT as _) };
    if r < 0 {
        return Err(std::io::Error::last_os_error());
    }
    let dg: usize = runs.iter().take(r as usize).map(|&(_, c)| c).sum();
    TX_CALLS.fetch_add(1, Relaxed);
    TX_MSGS.fetch_add(r as u64, Relaxed);
    TX_DGRAMS.fetch_add(dg as u64, Relaxed);
    Ok(dg)
}

fn header_into(buf: &mut Vec<u8>, token: u64, pn: u32, flags: u8) {
    buf.push(T_DATA);
    buf.extend_from_slice(&token.to_le_bytes());
    buf.extend_from_slice(&pn.to_le_bytes());
    buf.push(flags);
}

fn header(buf: &mut Vec<u8>, token: u64, pn: u32, flags: u8) {
    buf.clear();
    buf.push(T_DATA);
    buf.extend_from_slice(&token.to_le_bytes());
    buf.extend_from_slice(&pn.to_le_bytes());
    buf.push(flags);
}

/// a received data datagram: the ack block, then the frames. false = the session is gone
pub async fn on_data(s: &Session, l: &Lane, u: &UState, d: &[u8]) -> bool {
    if d.len() < DHDR {
        return true;
    }
    let now = now_ns();
    u.last_rx_ns.store(now, Relaxed);
    let pn = u32::from_le_bytes(d[9..13].try_into().unwrap());
    let flags = d[13];
    let mut off = DHDR;
    if flags & 1 != 0 {
        if d.len() < DHDR + ACKB {
            return true;
        }
        u.on_ack(l, &d[DHDR..DHDR + ACKB], now);
        off += ACKB;
    }
    u.dg_rx.fetch_add(1, Relaxed);
    u.rx_note(pn, off < d.len() || flags & 2 != 0, now);
    if off < d.len() && consume_frames(s, l, d, off, d.len()).await.is_none() {
        return false;
    }
    true
}

/// frames of the lane queues into datagrams (and acks, keepalives); returns when the lane is dead
async fn writer(s: Arc<Session>, l: Arc<Lane>, u: Arc<UState>, tx: Arc<USock>) {
    let mut g = l.rxs.lock().await; // one writer per lane at a time
    let (nrx, frx) = &mut *g;
    let mut my_gen = s.reset_gen.load(Relaxed);
    let mut buf: Vec<u8> = Vec::with_capacity(2048);
    let mut big: Vec<u8> = Vec::with_capacity(BATCH * MTU);
    let mut sizes: Vec<usize> = Vec::with_capacity(BATCH);
    let mut gso = s.cfg.lane_gso; // falls back to plain sendmmsg for good if this kernel or socket cannot do UDP_SEGMENT
    let mut carry: Option<Vec<u8>> = None;
    let mut last_tx = Instant::now();
    let mut last_batch = Instant::now() - Duration::from_secs(10);
    let gather = Duration::from_micros(s.cfg.gather_us);
    let mut done: Vec<Vec<u8>> = Vec::with_capacity(16);
    let mut dgs: Vec<(u32, u16)> = Vec::with_capacity(BATCH);
    loop {
        // the first frame (the one that did not fit last time, or the next queued), or a timer
        let first: Option<Vec<u8>> = if let Some(c) = carry.take() {
            Some(c)
        } else if let Ok(f) = frx.try_recv() {
            Some(f)
        } else if let Ok(f) = nrx.try_recv() {
            Some(f)
        } else {
            let now = now_ns();
            let (_, pending, left) = u.ack_state(now);
            let mut wait = Duration::from_millis(500);
            if pending {
                wait = wait.min(Duration::from_nanos(left.max(100_000) as u64));
            }
            wait = wait.min(KEEPALIVE.saturating_sub(last_tx.elapsed()).max(Duration::from_millis(1)));
            tokio::select! {
                biased;
                f = frx.recv() => match f { Some(f) => Some(f), None => return },
                n = nrx.recv() => match n { Some(n) => Some(n), None => return },
                _ = u.ack_now.notified() => None,
                _ = sleep(wait) => None,
            }
        };
        let now = now_ns();
        // death: ack-eliciting datagrams went out and nothing was acknowledged for 2 s, or nothing at all arrived for 20 s
        if (u.eliciting_out.load(Relaxed) > 0 && now - u.last_ack_ns.load(Relaxed) > DEAD_NO_ACK_NS) || now - u.last_rx_ns.load(Relaxed) > DEAD_SILENCE_NS {
            if let Some(f) = first {
                let _ = l.ntx.send(f); // back into the lane queue: requeue moves it to the other lanes with the rest
            }
            return;
        }
        let Some(first) = first else {
            // a timer: an ack that is due, or a keepalive
            if u.ack_state(now).0 {
                if let Some(a) = u.take_ack(now) {
                    let pn = u.pn_tx.fetch_add(1, Relaxed);
                    u.sent_ns[pn as usize % RING].store(now, Relaxed);
                    header(&mut buf, u.token, pn, 1);
                    buf.extend_from_slice(&a);
                    let _ = tx.send(&buf).await;
                    u.dg_tx.fetch_add(1, Relaxed);
                    u.acks_tx.fetch_add(1, Relaxed);
                    last_tx = Instant::now();
                }
            } else if last_tx.elapsed() >= KEEPALIVE {
                let pn = u.pn_tx.fetch_add(1, Relaxed);
                u.sent_ns[pn as usize % RING].store(now, Relaxed);
                let ack = u.take_ack(now);
                header(&mut buf, u.token, pn, 2 | ack.is_some() as u8);
                if let Some(a) = ack {
                    buf.extend_from_slice(&a);
                }
                u.eliciting_out.fetch_add(1, Relaxed);
                let _ = tx.send(&buf).await;
                u.dg_tx.fetch_add(1, Relaxed);
                last_tx = Instant::now();
            }
            continue;
        };
        if s.reset_gen.load(Relaxed) != my_gen {
            // the session was reset (server epoch changed): everything queued belongs to the old sequence space
            my_gen = s.reset_gen.load(Relaxed);
            let mut n = 1usize;
            while frx.try_recv().is_ok() {
                n += 1;
            }
            while nrx.try_recv().is_ok() {
                n += 1;
            }
            let _ = l.qlen.try_update(Relaxed, Relaxed, |v| Some(v.saturating_sub(n)));
            l.room.notify_waiters();
            continue;
        }
        // up to BATCH datagrams from what is queued now (no waiting for more): each = header, (an ack in the first one), frames until the next does not fit
        big.clear();
        sizes.clear();
        done.clear();
        dgs.clear();
        let ack = u.take_ack(now);
        let t_batch = Instant::now();
        let mut next = Some(first);
        while sizes.len() < BATCH {
            let f0 = match next.take() {
                Some(f) => f,
                None => {
                    if let Some(c) = carry.take() {
                        c
                    } else if let Ok(f) = frx.try_recv() {
                        f
                    } else if let Ok(f) = nrx.try_recv() {
                        f
                    } else if !gather.is_zero() && sizes.len() < 8 && last_batch.elapsed() < gather * 2 + Duration::from_micros(500) && t_batch.elapsed() < gather {
                        // traffic is flowing but thin: wait a little (at most `gather` after the first frame) so the sendmmsg carries more than one datagram
                        let dl = tokio::time::Instant::from_std(t_batch + gather);
                        let got = tokio::select! {
                            biased;
                            f = frx.recv() => f,
                            n = nrx.recv() => n,
                            _ = tokio::time::sleep_until(dl) => None,
                        };
                        match got {
                            Some(f) => f,
                            None => break,
                        }
                    } else {
                        break;
                    }
                }
            };
            let start = big.len();
            let pn = u.pn_tx.fetch_add(1, Relaxed);
            let with_ack = if sizes.is_empty() { ack } else { None };
            header_into(&mut big, u.token, pn, with_ack.is_some() as u8);
            if let Some(a) = with_ack {
                big.extend_from_slice(&a);
            }
            if big.len() - start + f0.len() > MTU {
                // cannot ever fit (the lane MTU is below the frame): count and drop; the header written for it is taken back
                big.truncate(start);
                s.oversize.fetch_add(1, Relaxed);
                let _ = l.qlen.try_update(Relaxed, Relaxed, |v| Some(v.saturating_sub(1)));
                continue;
            }
            let nb = done.len();
            big.extend_from_slice(&f0);
            done.push(f0);
            loop {
                let f = if let Ok(f) = frx.try_recv() {
                    f
                } else if let Ok(f) = nrx.try_recv() {
                    f
                } else {
                    break;
                };
                if big.len() - start + f.len() > MTU {
                    carry = Some(f);
                    break;
                }
                big.extend_from_slice(&f);
                done.push(f);
            }
            u.sent_ns[pn as usize % RING].store(now, Relaxed);
            dgs.push((pn, (done.len() - nb) as u16));
            sizes.push(big.len() - start);
        }
        if sizes.is_empty() {
            continue;
        }
        last_batch = Instant::now();
        u.eliciting_out.fetch_add(sizes.len() as u32, Relaxed);
        let count = done.len();
        {
            // the store is filled BEFORE the datagrams leave, so an ack can never find its entry missing
            let mut g = u.inflight.lock().unwrap();
            for &(p, n) in dgs.iter() {
                g.ents.push_back((p, n));
            }
            for fr in done.drain(..) {
                g.frames.push_back(fr);
            }
            if g.ents.len() > RING {
                let mut pool = l.fpool.lock().unwrap();
                while g.ents.len() > RING {
                    let (_, n) = g.ents.pop_front().unwrap();
                    u.inflight_evicted.fetch_add(1, Relaxed);
                    for _ in 0..n {
                        if let Some(fr) = g.frames.pop_front() {
                            if pool.len() < 8192 {
                                pool.push(fr);
                            }
                        }
                    }
                }
            }
            u.inflight_n.store(g.ents.len() as u32, Relaxed);
        }
        // one sendmmsg for the batch; a full socket buffer waits for writability, any other error drops the rest (a lost datagram is a lost datagram)
        let fd = tx.sock.as_raw_fd();
        let (mut sent, mut off) = (0usize, 0usize);
        while sent < sizes.len() {
            let r = tx.sock.try_io(Interest::WRITABLE, || send_batch(fd, tx.peer, &big[off..], &sizes[sent..], gso));
            match r {
                Ok(k) if k > 0 => {
                    off += sizes[sent..sent + k].iter().sum::<usize>();
                    sent += k;
                }
                Ok(_) => break,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if tx.sock.writable().await.is_err() {
                        break;
                    }
                }
                Err(e) if gso && matches!(e.raw_os_error(), Some(libc::EIO) | Some(libc::EOPNOTSUPP) | Some(libc::EINVAL) | Some(libc::ENOPROTOOPT)) => {
                    gso = false; // retry the same datagrams without GSO
                }
                Err(_) => break,
            }
        }
        u.dg_tx.fetch_add(sizes.len() as u64, Relaxed);
        last_tx = Instant::now();
        l.qlen.fetch_sub(count, Relaxed);
        l.tx_pk.fetch_add(count as u64, Relaxed);
        l.wr.fetch_add(1, Relaxed);
        l.wb.fetch_add(big.len() as u64, Relaxed);
        l.room.notify_waiters();
    }
}

/// the client's receive loop of one lane: recvmmsg batches
async fn client_reader(s: Arc<Session>, l: Arc<Lane>, u: Arc<UState>, sock: Arc<UdpSocket>) {
    let mut rb = RecvBatch::with_gro(BATCH, if s.cfg.lane_gro { Some(sock.as_raw_fd()) } else { None });
    loop {
        match read_batch(&sock, &mut rb).await {
            Ok(n) => {
                for i in 0..n {
                  for d in rb.segs(i) {
                    if d.is_empty() {
                        continue;
                    }
                    if d[0] == T_DATA {
                        if !on_data(&s, &l, &u, d).await {
                            return;
                        }
                    } else if d[0] == T_RESET && d.len() >= 9 && u64::from_le_bytes(d[1..9].try_into().unwrap()) == u.token {
                        return;
                    }
                  }
                }
            }
            Err(_) => sleep(Duration::from_millis(5)).await, // e.g. ICMP port unreachable on a connected socket: the dead-lane rules decide
        }
    }
}

/// run one UDP lane connection until it ends (the counterpart of run_lane)
pub async fn run(s: Arc<Session>, l: Arc<Lane>, u: Arc<UState>, tx: Arc<USock>, lport: u64, rd: Option<Arc<UdpSocket>>) {
    l.kick.notify_waiters(); // end a previous connection of this lane
    let my = l.gen.fetch_add(1, Relaxed) + 1;
    s.requeue(&l).await;
    l.woff.store(0, Relaxed);
    l.alive.store(true, Relaxed);
    l.room.notify_waiters();
    l.fd.store(-1, Relaxed); // no tcp_info for this lane
    l.lport.store(lport, Relaxed);
    l.transport.store(3, Relaxed);
    *l.ustate.lock().unwrap() = Some(u.clone());
    let wr = writer(s.clone(), l.clone(), u.clone(), tx);
    let reader = async {
        match rd {
            Some(sock) => client_reader(s.clone(), l.clone(), u.clone(), sock).await,
            None => std::future::pending::<()>().await,
        }
    };
    tokio::select! { _ = wr => {}, _ = reader => {}, _ = l.kick.notified() => {} }
    if l.gen.load(Relaxed) == my {
        l.alive.store(false, Relaxed);
        s.requeue(&l).await;
    }
}

// ------------------------------------------------------------------ client
/// one UDP connection of a client lane: handshake over datagrams, then run. Err = it never got to run.
pub async fn client_lane_once(cfg: &Cfg, s: &Arc<Session>, l: &Arc<Lane>, sid: &[u8; 8]) -> std::io::Result<()> {
    let addr = lookup_host(&cfg.connect_udp).await?.next().ok_or_else(|| std::io::Error::other("cannot resolve"))?;
    let sock = UdpSocket::bind(if addr.is_ipv4() { "0.0.0.0:0" } else { "[::]:0" }).await?;
    sock.connect(addr).await?;
    let lport = sock.local_addr().map(|a| a.port() as u64).unwrap_or(0);
    set_udp_bufs(&sock, cfg.udpbuf.max(4 << 20));
    let mut buf = vec![0u8; 2048];
    // HELLO -> CHAL (retransmitted every second, 5 tries)
    let mut hello = vec![0u8; 40];
    hello[0] = T_HELLO;
    getrandom::getrandom(&mut hello[1..]).unwrap();
    let mut challenge = [0u8; 32];
    let mut got = false;
    for _ in 0..5 {
        sock.send(&hello).await?;
        if let Ok(Ok(n)) = timeout(Duration::from_secs(1), sock.recv(&mut buf)).await {
            if n == 1 + CH_LEN && buf[0] == T_CHAL && &buf[1..5] == MAGIC4 {
                challenge.copy_from_slice(&buf[5..37]);
                got = true;
                break;
            }
        }
    }
    if !got {
        return Err(std::io::Error::other("no answer to HELLO (udp blocked, or not a udp2nlane server)"));
    }
    let n_lanes = s.lanes.len();
    let (hs, cnonce, pk) = client_auth_msg(cfg, &challenge, sid, l.idx, n_lanes)?;
    let mut auth = Vec::with_capacity(1 + CLI_HS);
    auth.push(T_AUTH);
    auth.extend_from_slice(&hs);
    let mut accepted: Option<(u64, [u8; SRV_ACK])> = None;
    for _ in 0..3 {
        sock.send(&auth).await?;
        if let Ok(Ok(n)) = timeout(Duration::from_secs(1), sock.recv(&mut buf)).await {
            if n == 1 + 8 + SRV_ACK && buf[0] == T_ACCEPT {
                let token = u64::from_le_bytes(buf[1..9].try_into().unwrap());
                let mut ack = [0u8; SRV_ACK];
                ack.copy_from_slice(&buf[9..9 + SRV_ACK]);
                accepted = Some((token, ack));
                break;
            }
        }
    }
    let Some((token, ack)) = accepted else {
        return Err(std::io::Error::other("no ACCEPT"));
    };
    let epoch = client_check_ack(cfg, &ack, &challenge, &cnonce, &pk, sid, l.idx, n_lanes)?;
    if epoch != 0 {
        s.on_epoch(epoch).await;
    }
    l.reconnects.fetch_add(1, Relaxed);
    let sock = Arc::new(sock);
    let u = Arc::new(UState::new(token));
    run(s.clone(), l.clone(), u, Arc::new(USock { sock: sock.clone(), peer: None }), lport, Some(sock)).await;
    Ok(())
}

// ------------------------------------------------------------------ server
struct Pend {
    challenge: [u8; 32],
    t: Instant,
    accept: Option<Vec<u8>>,
}

pub struct ULane {
    u: Arc<UState>,
    s: Arc<Session>,
    l: Arc<Lane>,
    peer: SocketAddr,
}

#[derive(Default)]
struct Table {
    pending: HashMap<SocketAddr, Pend>,
    lanes: HashMap<u64, Arc<ULane>>,
}

/// the server's UDP lane port: handshakes, then data datagrams routed by lane token
pub async fn serve(sock: Arc<UdpSocket>, cfg: Cfg, sessions: Arc<tokio::sync::Mutex<HashMap<[u8; 8], Arc<Session>>>>, relay: Option<Arc<Relay>>, fwd: SocketAddr) {
    let Some(sk) = cfg.ident.clone() else {
        return;
    };
    let table: Arc<Mutex<Table>> = Arc::new(Mutex::new(Table::default()));
    let limit: Mutex<HashMap<std::net::IpAddr, (Instant, u32)>> = Mutex::new(HashMap::new());
    let mut rb = RecvBatch::with_gro(BATCH, if cfg.lane_gro { Some(sock.as_raw_fd()) } else { None });
    let mut resets: HashMap<SocketAddr, Instant> = HashMap::new();
    let mut cache: Option<(u64, Arc<ULane>)> = None; // the lane of the last data datagram: most datagrams of a batch belong to one lane, so they skip the table lock
    loop {
        let cnt = match read_batch(&sock, &mut rb).await {
            Ok(n) => n,
            Err(_) => continue,
        };
        for i in 0..cnt {
        let Some(from) = rb.addr(i) else { continue }; // step 2: IPv4 lanes only
        for buf in rb.segs(i) {
        let n = buf.len();
        if n == 0 {
            continue;
        }
        match buf[0] {
            T_DATA if n >= DHDR => {
                let token = u64::from_le_bytes(buf[1..9].try_into().unwrap());
                if !matches!(&cache, Some((t, _)) if *t == token) {
                    cache = table.lock().unwrap().lanes.get(&token).cloned().map(|ul| (token, ul));
                }
                if let Some((_, ul)) = &cache {
                    if ul.peer == from && !on_data(&ul.s, &ul.l, &ul.u, buf).await {
                        continue;
                    }
                } else {
                    // an unknown token (this server restarted, or the lane was replaced): tell the client to re-dial, at most every 100 ms per source
                    if resets.len() > 4096 {
                        resets.retain(|_, t| t.elapsed() < Duration::from_millis(100));
                    }
                    if resets.get(&from).map(|t| t.elapsed() >= Duration::from_millis(100)).unwrap_or(true) {
                        resets.insert(from, Instant::now());
                        let mut r = [0u8; 9];
                        r[0] = T_RESET;
                        r[1..].copy_from_slice(&token.to_le_bytes());
                        let _ = sock.send_to(&r, from).await;
                    }
                }
            }
            T_HELLO if n >= 40 => {
                if !accept_allowed(&limit, from.ip()) {
                    continue;
                }
                let mut challenge = [0u8; 32];
                getrandom::getrandom(&mut challenge).unwrap();
                {
                    let mut t = table.lock().unwrap();
                    if t.pending.len() > 4096 {
                        t.pending.retain(|_, p| p.t.elapsed() < Duration::from_secs(10));
                    }
                    if t.pending.len() > 8192 {
                        continue;
                    }
                    t.pending.insert(from, Pend { challenge, t: Instant::now(), accept: None });
                }
                let mut r = [0u8; 1 + CH_LEN];
                r[0] = T_CHAL;
                r[1..5].copy_from_slice(MAGIC4);
                r[5..].copy_from_slice(&challenge);
                let _ = sock.send_to(&r, from).await;
            }
            T_AUTH if n == 1 + CLI_HS => {
                let (challenge, again) = {
                    let t = table.lock().unwrap();
                    match t.pending.get(&from) {
                        Some(p) if p.t.elapsed() < Duration::from_secs(10) => (p.challenge, p.accept.clone()),
                        _ => continue,
                    }
                };
                if let Some(acc) = again {
                    let _ = sock.send_to(&acc, from).await; // the client did not get the first ACCEPT
                    continue;
                }
                let mut hs = [0u8; CLI_HS];
                hs.copy_from_slice(&buf[1..n]);
                let Some(a) = auth_session(&cfg, &sessions, &relay, fwd, &hs, &challenge, &from.to_string()).await else {
                    continue;
                };
                let mut token_b = [0u8; 8];
                getrandom::getrandom(&mut token_b).unwrap();
                let token = u64::from_le_bytes(token_b);
                let mut acc = Vec::with_capacity(1 + 8 + SRV_ACK);
                acc.push(T_ACCEPT);
                acc.extend_from_slice(&token.to_le_bytes());
                acc.extend_from_slice(&server_ack(&sk, &a, &challenge));
                let (s, l) = (a.s.clone(), a.s.lanes[a.idx].clone());
                let u = Arc::new(UState::new(token));
                let ul = Arc::new(ULane { u: u.clone(), s: s.clone(), l: l.clone(), peer: from });
                {
                    let mut t = table.lock().unwrap();
                    if let Some(p) = t.pending.get_mut(&from) {
                        p.accept = Some(acc.clone());
                    }
                    // a re-dial of the same lane replaces the old connection
                    t.lanes.retain(|_, o| !(Arc::ptr_eq(&o.s, &s) && o.l.idx == l.idx));
                    t.lanes.insert(token, ul);
                }
                let _ = sock.send_to(&acc, from).await;
                l.reconnects.fetch_add(1, Relaxed);
                let (table2, sock2) = (table.clone(), sock.clone());
                tokio::spawn(async move {
                    let port = sock2.local_addr().map(|a| a.port() as u64).unwrap_or(0);
                    run(s, l, u, Arc::new(USock { sock: sock2, peer: Some(from) }), port, None).await;
                    table2.lock().unwrap().lanes.remove(&token);
                });
            }
            _ => {}
        }
        }
        }
    }
}
