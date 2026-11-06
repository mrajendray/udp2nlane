//! udp2ntcp (Rust): carry one UDP flow over N outbound TCP connections ("lanes"), wire-compatible with the Go prototype.
//!
//!   client: udp2ntcp-rs client -listen 127.0.0.1:3400 -connect relay:8300 -lanes 8 -psk KEY
//!   server: udp2ntcp-rs server -listen 0.0.0.0:8300 -forward 127.0.0.1:51820 -psk KEY
//!
//! Frame: len u16 | seq u32 | payload. Each datagram goes to the least loaded live lane; the receiver restores the order
//! (bounded wait). Per-socket options: congestion control, TCP_NODELAY, TCP_NOTSENT_LOWAT, SO_SNDBUF/SO_RCVBUF.
use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hmac::{Hmac, Mac};
use sha2::Sha256;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader, BufWriter};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{lookup_host, TcpListener, TcpSocket, TcpStream, UdpSocket};
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};

const HDR: usize = 6;
const MAGIC: &[u8; 4] = b"U2N1";
const HOLD_SLOTS: usize = 8192; // reorder window (power of two)

type HmacSha256 = Hmac<Sha256>;

// ------------------------------------------------------------------ configuration
#[derive(Clone)]
struct Cfg {
    listen: String,
    connect: String,
    forward: String,
    lanes: usize,
    psk: String,
    cc: String,
    lowat: i32,
    sndbuf: usize,
    rcvbuf: usize,
    udpbuf: usize,
    queue: usize,
    wait: Duration,
    stats: Duration,
}

fn dur(s: &str) -> Duration {
    if let Some(v) = s.strip_suffix("ms") {
        Duration::from_millis(v.parse().unwrap_or(0))
    } else if let Some(v) = s.strip_suffix('s') {
        Duration::from_secs(v.parse().unwrap_or(0))
    } else {
        Duration::from_millis(s.parse().unwrap_or(0))
    }
}

fn parse(args: &[String]) -> Cfg {
    let mut c = Cfg { listen: String::new(), connect: String::new(), forward: String::new(), lanes: 8, psk: String::new(), cc: "bbr".into(), lowat: 65536,
        sndbuf: 0, rcvbuf: 0, udpbuf: 4 << 20, queue: 16, wait: Duration::from_millis(30), stats: Duration::from_secs(10) };
    let mut i = 0;
    while i < args.len() {
        let k = args[i].trim_start_matches('-').to_string();
        let v = args.get(i + 1).cloned().unwrap_or_default();
        match k.as_str() {
            "listen" => c.listen = v,
            "connect" => c.connect = v,
            "forward" => c.forward = v,
            "lanes" => c.lanes = v.parse().unwrap_or(8),
            "psk" => c.psk = v,
            "cc" => c.cc = v,
            "lowat" => c.lowat = v.parse().unwrap_or(65536),
            "sndbuf" => c.sndbuf = v.parse().unwrap_or(0),
            "rcvbuf" => c.rcvbuf = v.parse().unwrap_or(0),
            "udpbuf" => c.udpbuf = v.parse().unwrap_or(4 << 20),
            "queue" => c.queue = v.parse().unwrap_or(16),
            "wait" => c.wait = dur(&v),
            "hold" => {} // fixed window in this build
            "stats" => c.stats = dur(&v),
            _ => {
                eprintln!("unknown flag -{k}");
                std::process::exit(2);
            }
        }
        i += 2;
    }
    c
}

fn tag(psk: &str, sid: &[u8; 8], idx: u8, n: u8) -> Vec<u8> {
    let mut m = HmacSha256::new_from_slice(psk.as_bytes()).unwrap();
    m.update(MAGIC);
    m.update(sid);
    m.update(&[idx, n]);
    m.finalize().into_bytes().to_vec()
}

fn setsockopt_int(fd: i32, level: i32, name: i32, val: i32) {
    unsafe {
        libc::setsockopt(fd, level, name, &val as *const i32 as *const libc::c_void, 4);
    }
}

fn tune_fd(cfg: &Cfg, fd: i32) {
    if cfg.lowat > 0 {
        setsockopt_int(fd, libc::IPPROTO_TCP, 25, cfg.lowat); // TCP_NOTSENT_LOWAT
    }
    if !cfg.cc.is_empty() {
        let r = unsafe { libc::setsockopt(fd, libc::IPPROTO_TCP, 13, cfg.cc.as_ptr() as *const libc::c_void, cfg.cc.len() as u32) }; // TCP_CONGESTION
        if r != 0 {
            static ONCE: std::sync::Once = std::sync::Once::new();
            ONCE.call_once(|| eprintln!("warning: cannot set congestion control {:?}: {}", cfg.cc, std::io::Error::last_os_error()));
        }
    }
    if cfg.sndbuf > 0 {
        setsockopt_int(fd, libc::SOL_SOCKET, libc::SO_SNDBUF, cfg.sndbuf as i32);
    }
    if cfg.rcvbuf > 0 {
        setsockopt_int(fd, libc::SOL_SOCKET, libc::SO_RCVBUF, cfg.rcvbuf as i32);
    }
    setsockopt_int(fd, libc::IPPROTO_TCP, libc::TCP_NODELAY, 1);
}

// ------------------------------------------------------------------ lane
struct Lane {
    idx: usize,
    alive: AtomicBool,
    q: Mutex<VecDeque<Vec<u8>>>,
    qlen: AtomicUsize, // frames queued or being written
    notify: Notify,
    kick: Notify,
    gen: AtomicU64,
    tx_pk: AtomicU64,
    rx_pk: AtomicU64,
    full: AtomicU64,
    reconnects: AtomicU64,
}

impl Lane {
    fn new(idx: usize) -> Lane {
        Lane { idx, alive: AtomicBool::new(false), q: Mutex::new(VecDeque::new()), qlen: AtomicUsize::new(0), notify: Notify::new(), kick: Notify::new(),
            gen: AtomicU64::new(0), tx_pk: AtomicU64::new(0), rx_pk: AtomicU64::new(0), full: AtomicU64::new(0), reconnects: AtomicU64::new(0) }
    }
}

// ------------------------------------------------------------------ session
struct TxState {
    seq: u32,
    rr: usize,
}

struct Reorder {
    next: u32,
    started: bool,
    slots: Vec<Option<Vec<u8>>>,
    held: usize,
    oldest: Instant,
}

struct Session {
    cfg: Cfg,
    lanes: Vec<Arc<Lane>>,
    udp: Arc<UdpSocket>,
    connected: bool,
    peer: Mutex<Option<SocketAddr>>,
    tx: Mutex<TxState>,
    rb: Mutex<Reorder>,
    delivered: AtomicU64,
    late: AtomicU64,
    skipped: AtomicU64,
    reordered: AtomicU64,
    drops: AtomicU64,
    last_rx: AtomicI64,
}

impl Session {
    fn new(cfg: &Cfg, n: usize, udp: Arc<UdpSocket>, connected: bool) -> Arc<Session> {
        let s = Arc::new(Session {
            cfg: cfg.clone(), lanes: (0..n).map(|i| Arc::new(Lane::new(i))).collect(), udp, connected, peer: Mutex::new(None),
            tx: Mutex::new(TxState { seq: 0, rr: 0 }),
            rb: Mutex::new(Reorder { next: 0, started: false, slots: (0..HOLD_SLOTS).map(|_| None).collect(), held: 0, oldest: Instant::now() }),
            delivered: AtomicU64::new(0), late: AtomicU64::new(0), skipped: AtomicU64::new(0), reordered: AtomicU64::new(0), drops: AtomicU64::new(0),
            last_rx: AtomicI64::new(now_ns()),
        });
        let t = s.clone();
        tokio::spawn(async move {
            loop {
                sleep(Duration::from_millis(2)).await;
                let mut rb = t.rb.lock().unwrap();
                if rb.held > 0 && rb.oldest.elapsed() > t.cfg.wait {
                    t.skip(&mut rb);
                }
            }
        });
        s
    }

    /// frame one datagram and queue it on the least loaded live lane; drop it when every lane is full
    fn send(&self, p: &[u8]) {
        if p.len() > 65535 {
            return;
        }
        let n = self.lanes.len();
        let mut st = self.tx.lock().unwrap();
        let seq = st.seq;
        st.seq = seq.wrapping_add(1);
        let cap = self.cfg.queue;
        let mut best: Option<&Arc<Lane>> = None;
        let mut bl = usize::MAX;
        for k in 0..n {
            let l = &self.lanes[(st.rr + k) % n];
            if !l.alive.load(Relaxed) {
                continue;
            }
            let q = l.qlen.load(Relaxed);
            if q < bl && q < cap {
                best = Some(l);
                bl = q;
                if q == 0 {
                    break;
                }
            }
        }
        st.rr = (st.rr + 1) % n;
        drop(st);
        let Some(l) = best else {
            self.drops.fetch_add(1, Relaxed);
            return;
        };
        let mut fr = Vec::with_capacity(HDR + p.len());
        fr.extend_from_slice(&(p.len() as u16).to_be_bytes());
        fr.extend_from_slice(&seq.to_be_bytes());
        fr.extend_from_slice(p);
        l.qlen.fetch_add(1, Relaxed);
        l.q.lock().unwrap().push_back(fr);
        l.notify.notify_one();
    }

    fn deliver(&self, p: &[u8]) {
        if self.connected {
            let _ = self.udp.try_send(p);
        } else if let Some(a) = *self.peer.lock().unwrap() {
            let _ = self.udp.try_send_to(p, a);
        }
        self.delivered.fetch_add(1, Relaxed);
    }

    fn push(&self, seq: u32, p: Vec<u8>) {
        self.last_rx.store(now_ns(), Relaxed);
        let mut rb = self.rb.lock().unwrap();
        if !rb.started {
            rb.started = true;
            rb.next = seq;
        }
        loop {
            let d = seq.wrapping_sub(rb.next);
            if d == 0 {
                self.deliver(&p);
                rb.next = rb.next.wrapping_add(1);
                self.flush(&mut rb);
                return;
            } else if d >= 0x8000_0000 {
                // arrived after its gap was skipped: still hand it over, WireGuard accepts reordering
                self.late.fetch_add(1, Relaxed);
                self.deliver(&p);
                return;
            } else if (d as usize) < HOLD_SLOTS {
                let i = (seq as usize) & (HOLD_SLOTS - 1);
                if rb.slots[i].is_none() {
                    rb.held += 1;
                }
                if rb.held == 1 {
                    rb.oldest = Instant::now();
                }
                rb.slots[i] = Some(p);
                self.reordered.fetch_add(1, Relaxed);
                return;
            } else if rb.held == 0 {
                // far in the future with nothing waiting: resynchronise
                self.skipped.fetch_add(d as u64, Relaxed);
                rb.next = seq;
            } else {
                self.skip(&mut rb);
            }
        }
    }

    fn flush(&self, rb: &mut Reorder) {
        loop {
            let i = (rb.next as usize) & (HOLD_SLOTS - 1);
            match rb.slots[i].take() {
                Some(p) => {
                    rb.held -= 1;
                    self.deliver(&p);
                    rb.next = rb.next.wrapping_add(1);
                }
                None => break,
            }
        }
        if rb.held > 0 {
            rb.oldest = Instant::now();
        }
    }

    /// give up waiting for the missing datagram(s) in front of the oldest held one
    fn skip(&self, rb: &mut Reorder) {
        if rb.held == 0 {
            return;
        }
        for d in 1..HOLD_SLOTS {
            let i = (rb.next.wrapping_add(d as u32) as usize) & (HOLD_SLOTS - 1);
            if rb.slots[i].is_some() {
                self.skipped.fetch_add(d as u64, Relaxed);
                rb.next = rb.next.wrapping_add(d as u32);
                break;
            }
        }
        self.flush(rb);
    }
}

fn now_ns() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as i64).unwrap_or(0)
}

// ------------------------------------------------------------------ lane I/O
async fn reader(mut r: BufReader<OwnedReadHalf>, s: Arc<Session>, l: Arc<Lane>) {
    let mut h = [0u8; HDR];
    loop {
        if r.read_exact(&mut h).await.is_err() {
            return;
        }
        let n = u16::from_be_bytes([h[0], h[1]]) as usize;
        let seq = u32::from_be_bytes([h[2], h[3], h[4], h[5]]);
        let mut p = vec![0u8; n];
        if r.read_exact(&mut p).await.is_err() {
            return;
        }
        l.rx_pk.fetch_add(1, Relaxed);
        s.push(seq, p);
    }
}

async fn writer(mut w: BufWriter<OwnedWriteHalf>, l: Arc<Lane>) {
    loop {
        let fr = l.q.lock().unwrap().pop_front();
        match fr {
            Some(fr) => {
                if w.write_all(&fr).await.is_err() {
                    return;
                }
                l.qlen.fetch_sub(1, Relaxed);
                l.tx_pk.fetch_add(1, Relaxed);
            }
            None => {
                if w.flush().await.is_err() {
                    return;
                }
                l.notify.notified().await;
            }
        }
    }
}

async fn run_lane(s: Arc<Session>, l: Arc<Lane>, stream: TcpStream) {
    l.kick.notify_waiters(); // end a previous connection of this lane
    let my = l.gen.fetch_add(1, Relaxed) + 1;
    l.q.lock().unwrap().clear();
    l.qlen.store(0, Relaxed);
    l.alive.store(true, Relaxed);
    let (r, w) = stream.into_split();
    let rd = reader(BufReader::with_capacity(64 << 10, r), s.clone(), l.clone());
    let wr = writer(BufWriter::with_capacity(64 << 10, w), l.clone());
    tokio::select! { _ = rd => {}, _ = wr => {}, _ = l.kick.notified() => {} }
    if l.gen.load(Relaxed) == my {
        l.alive.store(false, Relaxed);
    }
}

// ------------------------------------------------------------------ client
async fn connect_lane(cfg: &Cfg, s: &Session, sid: &[u8; 8], idx: usize) -> std::io::Result<TcpStream> {
    let addr = lookup_host(&cfg.connect).await?.next().ok_or_else(|| std::io::Error::other("cannot resolve"))?;
    let sock = if addr.is_ipv4() { TcpSocket::new_v4()? } else { TcpSocket::new_v6()? };
    tune_fd(cfg, sock.as_raw_fd());
    let mut c = timeout(Duration::from_secs(10), sock.connect(addr)).await??;
    let mut hs = Vec::with_capacity(46);
    hs.extend_from_slice(MAGIC);
    hs.extend_from_slice(sid);
    hs.push(idx as u8);
    hs.push(s.lanes.len() as u8);
    hs.extend_from_slice(&tag(&cfg.psk, sid, idx as u8, s.lanes.len() as u8));
    timeout(Duration::from_secs(10), c.write_all(&hs)).await??;
    let mut ack = [0u8; 1];
    timeout(Duration::from_secs(10), c.read_exact(&mut ack)).await??;
    if ack[0] != 1 {
        return Err(std::io::Error::other("rejected"));
    }
    Ok(c)
}

async fn run_client(cfg: Cfg) {
    let udp = UdpSocket::bind(&cfg.listen).await.expect("listen");
    set_udp_bufs(&udp, cfg.udpbuf);
    let udp = Arc::new(udp);
    let mut sid = [0u8; 8];
    getrandom::getrandom(&mut sid).unwrap();
    let s = Session::new(&cfg, cfg.lanes, udp.clone(), false);
    for l in s.lanes.iter().cloned() {
        let (s, cfg) = (s.clone(), cfg.clone());
        tokio::spawn(async move {
            let mut back = Duration::from_millis(300);
            loop {
                if let Ok(c) = connect_lane(&cfg, &s, &sid, l.idx).await {
                    back = Duration::from_millis(300);
                    l.reconnects.fetch_add(1, Relaxed);
                    run_lane(s.clone(), l.clone(), c).await;
                }
                sleep(back).await;
                back = (back * 2).min(Duration::from_secs(5));
            }
        });
    }
    if !cfg.stats.is_zero() {
        let s2 = s.clone();
        tokio::spawn(async move {
            loop {
                sleep(s2.cfg.stats).await;
                print_stats("client", &s2);
            }
        });
    }
    let mut buf = vec![0u8; 65536];
    loop {
        let (n, a) = match udp.recv_from(&mut buf).await {
            Ok(x) => x,
            Err(_) => continue,
        };
        {
            let mut p = s.peer.lock().unwrap();
            if *p != Some(a) {
                *p = Some(a);
            }
        }
        s.send(&buf[..n]);
    }
}

fn set_udp_bufs(u: &UdpSocket, n: usize) {
    let fd = u.as_raw_fd();
    setsockopt_int(fd, libc::SOL_SOCKET, libc::SO_RCVBUF, n as i32);
    setsockopt_int(fd, libc::SOL_SOCKET, libc::SO_SNDBUF, n as i32);
}

// ------------------------------------------------------------------ server
async fn run_server(cfg: Cfg) {
    let ln = TcpListener::bind(&cfg.listen).await.expect("listen");
    let fwd: SocketAddr = lookup_host(&cfg.forward).await.expect("forward").next().expect("forward");
    let sessions: Arc<tokio::sync::Mutex<HashMap<[u8; 8], Arc<Session>>>> = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
    if !cfg.stats.is_zero() {
        let (ss, cfg2) = (sessions.clone(), cfg.clone());
        tokio::spawn(async move {
            loop {
                sleep(cfg2.stats).await;
                let list: Vec<_> = ss.lock().await.iter().map(|(k, v)| (k[..4].iter().map(|b| format!("{b:02x}")).collect::<String>(), v.clone())).collect();
                for (n, s) in list {
                    print_stats(&n, &s);
                }
            }
        });
    }
    loop {
        let (c, _) = match ln.accept().await {
            Ok(x) => x,
            Err(_) => continue,
        };
        let (cfg, sessions) = (cfg.clone(), sessions.clone());
        tokio::spawn(async move {
            tune_fd(&cfg, c.as_raw_fd());
            let mut c = c;
            let mut hs = [0u8; 46];
            if timeout(Duration::from_secs(10), c.read_exact(&mut hs)).await.is_err() || &hs[..4] != MAGIC {
                return;
            }
            let mut sid = [0u8; 8];
            sid.copy_from_slice(&hs[4..12]);
            let (idx, n) = (hs[12] as usize, hs[13] as usize);
            if n == 0 || n > 64 || idx >= n {
                return;
            }
            let mut m = HmacSha256::new_from_slice(cfg.psk.as_bytes()).unwrap();
            m.update(MAGIC);
            m.update(&sid);
            m.update(&[idx as u8, n as u8]);
            if m.verify_slice(&hs[14..]).is_err() {
                return;
            }
            // lookup and creation under one lock, so lanes that connect at the same moment share one session
            let s = {
                let mut map = sessions.lock().await;
                match map.get(&sid).cloned() {
                    Some(s) => s,
                    None => {
                        let udp = match UdpSocket::bind("127.0.0.1:0").await {
                            Ok(u) => u,
                            Err(_) => return,
                        };
                        if udp.connect(fwd).await.is_err() {
                            return;
                        }
                        set_udp_bufs(&udp, cfg.udpbuf);
                        let s = Session::new(&cfg, n, Arc::new(udp), true);
                        map.insert(sid, s.clone());
                        let s2 = s.clone();
                        tokio::spawn(async move {
                            let mut buf = vec![0u8; 65536];
                            while let Ok(k) = s2.udp.recv(&mut buf).await {
                                s2.send(&buf[..k]);
                            }
                        });
                        s
                    }
                }
            };
            if idx >= s.lanes.len() || c.write_all(&[1]).await.is_err() {
                return;
            }
            let l = s.lanes[idx].clone();
            l.reconnects.fetch_add(1, Relaxed);
            run_lane(s, l, c).await;
        });
    }
}

fn print_stats(name: &str, s: &Session) {
    let held = s.rb.lock().unwrap().held;
    let mut line = format!("[{}] delivered={} reordered={} late={} skipped={} drops={} held={} lanes:", name, s.delivered.load(Relaxed), s.reordered.load(Relaxed),
        s.late.load(Relaxed), s.skipped.load(Relaxed), s.drops.load(Relaxed), held);
    for l in &s.lanes {
        line += &format!(" {}{{up={} tx={} rx={} q={} full={} re={}}}", l.idx, l.alive.load(Relaxed) as u8, l.tx_pk.load(Relaxed), l.rx_pk.load(Relaxed),
            l.qlen.load(Relaxed), l.full.load(Relaxed), l.reconnects.load(Relaxed));
    }
    eprintln!("{line}");
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 || (args[1] != "client" && args[1] != "server") {
        eprintln!("usage: udp2ntcp-rs client|server [-listen A] [-connect A] [-forward A] [-lanes N] -psk KEY [-cc bbr] [-lowat B] [-sndbuf B] [-rcvbuf B] [-udpbuf B] [-queue N] [-wait 30ms] [-stats 10s]");
        std::process::exit(2);
    }
    let cfg = parse(&args[2..]);
    if cfg.psk.is_empty() || cfg.listen.is_empty() {
        eprintln!("-psk and -listen are required");
        std::process::exit(2);
    }
    if args[1] == "client" {
        if cfg.connect.is_empty() {
            eprintln!("client needs -connect");
            std::process::exit(2);
        }
        run_client(cfg).await;
    } else {
        if cfg.forward.is_empty() {
            eprintln!("server needs -forward");
            std::process::exit(2);
        }
        run_server(cfg).await;
    }
}
