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
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicI64, AtomicU32, AtomicU64, AtomicU8, AtomicUsize, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use hmac::{Hmac, Mac};
use sha2::Sha256;
use tokio::io::{AsyncReadExt, AsyncWriteExt, BufReader, Interest};
use tokio::net::tcp::{OwnedReadHalf, OwnedWriteHalf};
use tokio::net::{lookup_host, TcpListener, TcpSocket, TcpStream, UdpSocket};
use tokio::sync::{mpsc, Mutex as TMutex, Notify};
use tokio::time::{sleep, timeout};

const HDR: usize = 6;
const MAGIC: &[u8; 4] = b"U2N1";
static LIVE_SESSIONS: AtomicI64 = AtomicI64::new(0);
const MAX_DATAGRAM: usize = 16383; // the frame length field has 14 bits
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
    fast: usize,        // datagrams of at most this many bytes take the fast path (0 = off)
    hedge: bool,        // fast-path datagrams are sent on two lanes (WireGuard drops the duplicate)
    adaptive: bool,     // reorder wait follows the RTT spread between lanes (between waitmin and wait)
    waitmin: Duration,
    health: bool,       // lane health from TCP_INFO: penalty after retransmits, skip lanes in RTO recovery
    batch: usize,       // recvmmsg/sendmmsg batch size (1 = off)
    qdelay: Duration,   // per-lane queue limit as a time budget at the lane's pacing rate (0 = fixed -queue frames); -queue is then the floor
    qmax: usize,        // ceiling for the time-budget queue limit, in frames
    poll: Duration,     // how often TCP_INFO is read
    kill0: u64,         // test only: lane 0 closes its connection after writing this many frames (0 = off)
    user_timeout: u32,  // -user-timeout MS: TCP_USER_TIMEOUT on every lane, a lane with unacknowledged data for this long is closed (0 = off)
    session_idle: Duration, // server: a session with no live lane and no traffic for this long is removed
    pacing: u64,        // -pacing-total MBIT: SO_MAX_PACING_RATE on every lane = total / lanes (0 = off)
    testdrop: u64,      // test only: the writer silently skips every Nth data frame (simulates a frame lost on the wire)
    evac: bool,         // -evacuate: a lane that is resting (cwnd<=4 with data out, or RTO running) gets no new frames and its outstanding frames are copied to a healthy lane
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
        sndbuf: 0, rcvbuf: 0, udpbuf: 1 << 20, queue: 256, wait: Duration::from_millis(500), stats: Duration::from_secs(10),
        fast: 0, hedge: false, adaptive: false, waitmin: Duration::from_millis(5), health: false, batch: 1, qdelay: Duration::ZERO, qmax: 1024, poll: Duration::from_millis(25), kill0: 0, evac: false, testdrop: 0, pacing: 0, user_timeout: 5000, session_idle: Duration::from_secs(86_400) };
    let mut i = 0;
    let mut poll_set = false;
    while i < args.len() {
        let k = args[i].trim_start_matches('-').to_string();
        if k == "evacuate" {
            // boolean flags: bare, or with 0/1
            let has_val = args.get(i + 1).map(|x| !x.starts_with('-')).unwrap_or(false);
            let on = if has_val { args[i + 1] != "0" } else { true };
            c.evac = on;
            i += if has_val { 2 } else { 1 };
            continue;
        }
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
            "udpbuf" => c.udpbuf = v.parse().unwrap_or(1 << 20),
            "queue" => c.queue = v.parse().unwrap_or(256),
            "wait" => c.wait = dur(&v),
            "hold" => {} // fixed window in this build
            "stats" => c.stats = dur(&v),
            "fast" => c.fast = v.parse().unwrap_or(0),
            "hedge" => c.hedge = v == "1",
            "adaptive" => c.adaptive = v == "1",
            "waitmin" => c.waitmin = dur(&v),
            "health" => c.health = v == "1",
            "qdelay" => c.qdelay = dur(&v),
            "qmax" => c.qmax = v.parse().unwrap_or(1024),
            "poll" => {
                c.poll = dur(&v);
                poll_set = true;
            }
            "test-drop-every" => c.testdrop = v.parse().unwrap_or(0),
            "pacing-total" => c.pacing = v.parse().unwrap_or(0),
            "user-timeout" => c.user_timeout = v.parse().unwrap_or(5000),
            "session-idle" => c.session_idle = Duration::from_secs(v.parse().unwrap_or(86_400)),
            "kill-lane0-after" => c.kill0 = v.parse().unwrap_or(0),
            "batch" => c.batch = v.parse::<usize>().unwrap_or(1).clamp(1, 64),
            _ => {
                eprintln!("unknown flag -{k}");
                std::process::exit(2);
            }
        }
        i += 2;
    }
    if c.evac && !poll_set {
        c.poll = Duration::from_millis(5); // these features need a fresh view of the kernel state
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

/// cap the pacing rate of one lane socket: total Mbit/s divided by the number of lanes (BBR honours SO_MAX_PACING_RATE)
fn set_pacing(cfg: &Cfg, fd: i32, lanes: usize) {
    if cfg.pacing > 0 && lanes > 0 {
        let per = (cfg.pacing * 125_000 / lanes as u64).min(u32::MAX as u64) as u32; // bytes per second
        unsafe {
            libc::setsockopt(fd, libc::SOL_SOCKET, 47, &per as *const u32 as *const libc::c_void, 4); // SO_MAX_PACING_RATE
        }
    }
}

fn tune_fd(cfg: &Cfg, fd: i32) {
    if cfg.lowat > 0 {
        setsockopt_int(fd, libc::IPPROTO_TCP, 25, cfg.lowat); // TCP_NOTSENT_LOWAT
    }
    if !cfg.cc.is_empty() {
        let r = unsafe { libc::setsockopt(fd, libc::IPPROTO_TCP, 13, cfg.cc.as_ptr() as *const libc::c_void, cfg.cc.len() as u32) }; // TCP_CONGESTION
        if r != 0 {
            // a tunnel that silently runs on the wrong congestion control is worse than one that does not start
            eprintln!("error: cannot set congestion control {:?}: {} (use -cc \"\" to run with the system default)", cfg.cc, std::io::Error::last_os_error());
            std::process::exit(2);
        }
    }
    if cfg.sndbuf > 0 {
        setsockopt_int(fd, libc::SOL_SOCKET, libc::SO_SNDBUF, cfg.sndbuf as i32);
    }
    if cfg.rcvbuf > 0 {
        setsockopt_int(fd, libc::SOL_SOCKET, libc::SO_RCVBUF, cfg.rcvbuf as i32);
    }
    setsockopt_int(fd, libc::IPPROTO_TCP, libc::TCP_NODELAY, 1);
    // dead-peer detection: a lane that keeps unacknowledged data for user_timeout ms is closed; an idle lane is probed by keepalive
    if cfg.user_timeout > 0 {
        setsockopt_int(fd, libc::IPPROTO_TCP, 18, cfg.user_timeout as i32); // TCP_USER_TIMEOUT
        setsockopt_int(fd, libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1);
        setsockopt_int(fd, libc::IPPROTO_TCP, 4, 3); // TCP_KEEPIDLE (s)
        setsockopt_int(fd, libc::IPPROTO_TCP, 5, 1); // TCP_KEEPINTVL (s)
        setsockopt_int(fd, libc::IPPROTO_TCP, 6, 3); // TCP_KEEPCNT
    }
}

// ------------------------------------------------------------------ lane
struct Lane {
    idx: usize,
    fpool: FramePool,
    room: Arc<Notify>,    // notified when queue space was freed or a lane came up
    killed: AtomicBool,
    alive: AtomicBool,
    ntx: mpsc::UnboundedSender<Vec<u8>>,  // normal frames
    ftx: mpsc::UnboundedSender<Vec<u8>>,  // fast-path frames (served first)
    rxs: TMutex<(mpsc::UnboundedReceiver<Vec<u8>>, mpsc::UnboundedReceiver<Vec<u8>>)>, // held by the lane's current writer
    qlen: AtomicUsize, // frames queued or being written (counted until the kernel has accepted them)
    pending: Mutex<Vec<Vec<u8>>>, // the batch the writer is putting into the socket (re-queued if the lane dies)
    kick: Notify,
    gen: AtomicU64,
    fd: AtomicI32,
    pen: AtomicUsize,      // scheduler penalty from lane health
    cw4_since: AtomicI64,      // start of the current episode with snd_cwnd <= 4 and data outstanding (0 = none): BBR ProbeRTT looks like this
    cw4_episodes: AtomicU64,
    cw4_longest_ns: AtomicU64,
    loss_entries: AtomicU64,   // entries into TCP Loss state (RTO)
    recov_entries: AtomicU64,  // entries into TCP Recovery state (fast recovery)
    ca_prev: AtomicU8,
    resting: AtomicBool,   // evacuation: no new frames here; its frames were copied elsewhere
    ok_polls: AtomicU32,
    ring: Mutex<VecDeque<Vec<u8>>>, // the last 512 data frames written to this lane (for evacuation)
    cap: AtomicUsize,      // queue limit in frames (dynamic with -qdelay)
    rto: AtomicBool,       // lane is in RTO recovery
    last_retrans: AtomicU32,
    rtt_us: AtomicU32,
    tx_pk: AtomicU64,
    rx_pk: AtomicU64,
    full: AtomicU64,
    reconnects: AtomicU64,
}

impl Lane {
    fn new(idx: usize, fpool: FramePool, room: Arc<Notify>) -> Lane {
        let (ntx, nrx) = mpsc::unbounded_channel();
        let (ftx, frx) = mpsc::unbounded_channel();
        Lane { idx, fpool, room, killed: AtomicBool::new(false), alive: AtomicBool::new(false), ntx, ftx, rxs: TMutex::new((nrx, frx)), qlen: AtomicUsize::new(0), pending: Mutex::new(Vec::new()), kick: Notify::new(),
            gen: AtomicU64::new(0), fd: AtomicI32::new(-1), pen: AtomicUsize::new(0), cw4_since: AtomicI64::new(0), cw4_episodes: AtomicU64::new(0), cw4_longest_ns: AtomicU64::new(0), loss_entries: AtomicU64::new(0), recov_entries: AtomicU64::new(0), ca_prev: AtomicU8::new(0), resting: AtomicBool::new(false), ok_polls: AtomicU32::new(0), ring: Mutex::new(VecDeque::new()), cap: AtomicUsize::new(16), rto: AtomicBool::new(false), last_retrans: AtomicU32::new(0), rtt_us: AtomicU32::new(0), tx_pk: AtomicU64::new(0), rx_pk: AtomicU64::new(0), full: AtomicU64::new(0), reconnects: AtomicU64::new(0) }
    }
}

// ------------------------------------------------------------------ session
enum Msg {
    Data(u32, Vec<u8>),
}

struct Reorder {
    next: u32,
    started: bool,
    slots: Vec<Option<Vec<u8>>>,
    held: usize,
    oldest: Instant,
    at: Vec<Instant>, // arrival time per slot
    pool: Vec<Vec<u8>>, // recycled payload buffers (no allocation per received packet in steady state)
}

type FramePool = Arc<Mutex<Vec<Vec<u8>>>>; // recycled send frames, shared by the sender and the lane writers

struct Session {
    cfg: Cfg,
    lanes: Vec<Arc<Lane>>,
    fpool: FramePool,
    room: Arc<Notify>,
    hold_hist: Vec<AtomicU64>, // delivered packets that waited in the reorder buffer, by wait: <1,<2,<5,<10,<20,<50,<100,<200,<500 ms, >=500 ms
    hold_max_ns: AtomicU64,
    overflow_skips: AtomicU64,
    oversize: AtomicU64,
    tasks: Mutex<Vec<tokio::task::AbortHandle>>, // background tasks of the session, aborted when the server removes it
    late_dropped: AtomicU64,
    dup_dropped: AtomicU64,
    udp: Arc<UdpSocket>,
    connected: bool,
    peer: Mutex<Option<SocketAddr>>,
    seq: AtomicU32,
    rr: AtomicUsize,
    wait_ns: AtomicU64,
    fast_tx: AtomicU64,
    fast_rx: AtomicU64,
    skipped_rto: AtomicU64,
    replayed: AtomicU64, // frames copied by evacuation
    evac_ev: AtomicU64,
    rest2: AtomicU64,
    restall: AtomicU64,
    rtx: mpsc::Sender<Msg>, // lane readers -> the reorder task (it owns the reorder buffer: no lock)
    held: AtomicUsize,
    delivered: AtomicU64,
    late: AtomicU64,
    skipped: AtomicU64,
    reordered: AtomicU64,
    drops: AtomicU64,
    last_rx: AtomicI64,
}

impl Drop for Session {
    fn drop(&mut self) {
        LIVE_SESSIONS.fetch_sub(1, Relaxed);
    }
}

impl Session {
    fn new(cfg: &Cfg, n: usize, udp: Arc<UdpSocket>, connected: bool) -> Arc<Session> {
        LIVE_SESSIONS.fetch_add(1, Relaxed);
        let fpool: FramePool = Arc::new(Mutex::new(Vec::new()));
        let room = Arc::new(Notify::new());
        let (rtx, rrx) = mpsc::channel::<Msg>(8192);
        let s = Arc::new(Session {
            cfg: cfg.clone(), lanes: (0..n).map(|i| { let l = Lane::new(i, fpool.clone(), room.clone()); l.cap.store(cfg.queue, Relaxed); Arc::new(l) }).collect(), fpool: fpool.clone(), room: room.clone(), hold_hist: (0..10).map(|_| AtomicU64::new(0)).collect(), hold_max_ns: AtomicU64::new(0), overflow_skips: AtomicU64::new(0), oversize: AtomicU64::new(0), tasks: Mutex::new(Vec::new()), late_dropped: AtomicU64::new(0), dup_dropped: AtomicU64::new(0), udp, connected, peer: Mutex::new(None),
            seq: AtomicU32::new(0), rr: AtomicUsize::new(0), wait_ns: AtomicU64::new(cfg.wait.as_nanos() as u64), fast_tx: AtomicU64::new(0), fast_rx: AtomicU64::new(0), skipped_rto: AtomicU64::new(0),
            rtx, held: AtomicUsize::new(0), replayed: AtomicU64::new(0), evac_ev: AtomicU64::new(0), rest2: AtomicU64::new(0), restall: AtomicU64::new(0),
            delivered: AtomicU64::new(0), late: AtomicU64::new(0), skipped: AtomicU64::new(0), reordered: AtomicU64::new(0), drops: AtomicU64::new(0),
            last_rx: AtomicI64::new(now_ns()),
        });
        let h = tokio::spawn(s.clone().reorder_task(rrx));
        s.tasks.lock().unwrap().push(h.abort_handle());
        {   // the poll task always runs now: it also keeps the lane-state counters
            let t = s.clone();
            let h = tokio::spawn(async move { t.poll_lanes().await });
            s.tasks.lock().unwrap().push(h.abort_handle());
        }
        s
    }

    /// every 25 ms: read TCP_INFO of each live lane; penalty after new retransmits, skip lanes in RTO recovery, adaptive reorder wait
    async fn poll_lanes(self: Arc<Self>) {
        loop {
            sleep(self.cfg.poll).await;
            let (mut lo, mut hi, mut n) = (u32::MAX, 0u32, 0);
            for l in &self.lanes {
                let fd = l.fd.load(Relaxed);
                if fd < 0 || !l.alive.load(Relaxed) {
                    continue;
                }
                let mut buf = [0u8; 256];
                let mut len = buf.len() as u32;
                let r = unsafe { libc::getsockopt(fd, libc::IPPROTO_TCP, 11, buf.as_mut_ptr() as *mut libc::c_void, &mut len) }; // TCP_INFO
                if r != 0 || len < 104 {
                    continue;
                }
                let u32at = |o: usize| u32::from_ne_bytes([buf[o], buf[o + 1], buf[o + 2], buf[o + 3]]);
                let (ca, retransmits, rtt, total) = (buf[1], buf[2], u32at(68), u32at(100)); // tcpi_ca_state: 0 open, 1 disorder, 2 cwr, 3 recovery, 4 loss
                let (unacked, notsent) = (u32at(24), if len >= 148 { u32at(144) } else { 0 }); // offsets from linux/tcp.h on this kernel
                {
                    // lane-state counters: episodes with a congestion window of 4 packets or less while data is outstanding, and entries into Recovery / Loss
                    let (cwnd, now) = (u32at(80), now_ns());
                    let low = cwnd <= 4 && unacked > 0;
                    let since = l.cw4_since.load(Relaxed);
                    if low && since == 0 {
                        l.cw4_since.store(now, Relaxed);
                    } else if !low && since != 0 {
                        l.cw4_episodes.fetch_add(1, Relaxed);
                        l.cw4_longest_ns.fetch_max((now - since) as u64, Relaxed);
                        l.cw4_since.store(0, Relaxed);
                    }
                    let pc = l.ca_prev.load(Relaxed);
                    if ca == 4 && pc != 4 {
                        l.loss_entries.fetch_add(1, Relaxed);
                    }
                    if ca == 3 && pc < 3 {
                        l.recov_entries.fetch_add(1, Relaxed);
                    }
                    l.ca_prev.store(ca, Relaxed);
                    if self.cfg.evac {
                        let sick = low || retransmits > 0 || ca == 4;
                        if sick {
                            l.ok_polls.store(0, Relaxed);
                            if !l.resting.swap(true, Relaxed) {
                                self.evacuate(l, unacked as usize + notsent as usize / 1400);
                            }
                        } else if l.resting.load(Relaxed) && l.ok_polls.fetch_add(1, Relaxed) + 1 >= 2 {
                            l.resting.store(false, Relaxed);
                        }
                    }
                }
                let prev = l.last_retrans.swap(total, Relaxed);
                let old = l.pen.load(Relaxed);
                let mut pen = if self.cfg.poll < Duration::from_millis(12) { old * 4 / 5 } else { old / 2 }; // decay per poll
                if total != prev {
                    pen = 8; // new retransmissions on this lane
                }
                if ca >= 3 {
                    pen = pen.max(16); // fast recovery or RTO loss: the lane is head-of-line blocked
                } else if ca >= 1 {
                    pen = pen.max(4);
                }
                l.pen.store(pen, Relaxed);
                l.rto.store(retransmits > 0 || ca >= 3, Relaxed);
                l.rtt_us.store(rtt, Relaxed);
                if !self.cfg.qdelay.is_zero() && len >= 112 {
                    let pacing = u64::from_ne_bytes([buf[104], buf[105], buf[106], buf[107], buf[108], buf[109], buf[110], buf[111]]); // bytes per second
                    let frames = (pacing as f64 * self.cfg.qdelay.as_secs_f64() / 1400.0) as usize;
                    l.cap.store(frames.clamp(self.cfg.queue, self.cfg.qmax.max(self.cfg.queue)), Relaxed);
                }
                if rtt > 0 {
                    lo = lo.min(rtt);
                    hi = hi.max(rtt);
                    n += 1;
                }
            }
            if self.cfg.evac {
                let live = self.lanes.iter().filter(|l| l.alive.load(Relaxed)).count();
                let rest = self.lanes.iter().filter(|l| l.alive.load(Relaxed) && l.resting.load(Relaxed)).count();
                if rest >= 2 {
                    self.rest2.fetch_add(1, Relaxed);
                }
                if live > 0 && rest == live {
                    self.restall.fetch_add(1, Relaxed);
                }
            }
            if self.cfg.adaptive && n >= 2 {
                let spread = Duration::from_micros((hi - lo) as u64);
                let w = (Duration::from_millis(2) + spread.mul_f64(1.5)).clamp(self.cfg.waitmin, self.cfg.wait);
                self.wait_ns.store(w.as_nanos() as u64, Relaxed);
            }
        }
    }

    /// least loaded live lane: queued frames + health penalty; lanes in RTO recovery are skipped; `fast` ignores the queue limit
    fn pick(&self, not: Option<usize>, fast: bool) -> Option<&Arc<Lane>> {
        let n = self.lanes.len();
        let start = self.rr.fetch_add(1, Relaxed) % n;
        for pass in 0..2 {
            let mut best: Option<&Arc<Lane>> = None;
            let mut bs = usize::MAX;
            for k in 0..n {
                let l = &self.lanes[(start + k) % n];
                if !l.alive.load(Relaxed) || Some(l.idx) == not {
                    continue;
                }
                if pass == 0 && ((self.cfg.health && l.rto.load(Relaxed)) || (self.cfg.evac && l.resting.load(Relaxed))) {
                    self.skipped_rto.fetch_add(1, Relaxed);
                    continue;
                }
                let q = l.qlen.load(Relaxed);
                if !fast && q >= l.cap.load(Relaxed) {
                    continue;
                }
                let score = q + if self.cfg.health { l.pen.load(Relaxed) } else { 0 };
                if score < bs {
                    best = Some(l);
                    bs = score;
                    if score == 0 {
                        break;
                    }
                }
            }
            if best.is_some() || !(self.cfg.health || self.cfg.evac) {
                return best;
            }
            // every lane is flagged (recovery / RTO): use the least loaded one anyway instead of dropping
        }
        None
    }

    /// frames that never reached the kernel of a lane that ended go to the other live lanes (their sequence numbers are taken,
    /// so the receiver would otherwise wait for them until the reorder timeout)
    async fn requeue(&self, l: &Lane) {
        l.alive.store(false, Relaxed); // first: nothing new is queued here from now on (run_lane sets it again for a new connection)
        let mut frames: Vec<Vec<u8>> = std::mem::take(&mut *l.pending.lock().unwrap());
        {
            let mut g = l.rxs.lock().await;
            while let Ok(f) = g.1.try_recv() {
                frames.push(f);
            }
            while let Ok(f) = g.0.try_recv() {
                frames.push(f);
            }
        }
        // subtract what was taken out; a frame another thread queued meanwhile stays counted
        let n = frames.len();
        let _ = l.qlen.try_update(Relaxed, Relaxed, |v| Some(v.saturating_sub(n)));
        for fr in frames {
            match self.pick(Some(l.idx), true) {
                Some(o) => Self::enqueue(o, fr, false),
                None => Self::enqueue(l, fr, false), // no other lane is up: the lane keeps its backlog for when it comes back (not a drop)
            }
        }
    }

    fn frame(&self) -> Vec<u8> {
        let mut v = self.fpool.lock().unwrap().pop().unwrap_or_else(|| Vec::with_capacity(2048));
        v.clear();
        v
    }

    fn enqueue(l: &Lane, fr: Vec<u8>, front: bool) {
        l.qlen.fetch_add(1, Relaxed);
        let _ = if front { l.ftx.send(fr) } else { l.ntx.send(fr) };
    }

    /// frame one datagram and queue it on the least loaded live lane; drop it when every lane is full
    fn send(&self, p: &[u8]) {
        if p.len() > MAX_DATAGRAM {
            self.oversize.fetch_add(1, Relaxed);
            return;
        }
        if self.cfg.fast > 0 && p.len() <= self.cfg.fast {
            // small datagram (ping, ACK, keepalive): no sequence number, front of the least loaded lane, optionally on a second lane too
            let mut fr = self.frame();
            fr.extend_from_slice(&((p.len() as u16) | 0x8000).to_be_bytes());
            fr.extend_from_slice(&[0, 0, 0, 0]);
            fr.extend_from_slice(p);
            let Some(a) = self.pick(None, true) else {
                self.drops.fetch_add(1, Relaxed);
                return;
            };
            self.fast_tx.fetch_add(1, Relaxed);
            if self.cfg.hedge {
                if let Some(b) = self.pick(Some(a.idx), true) {
                    Self::enqueue(b, fr.clone(), true);
                }
            }
            Self::enqueue(a, fr, true);
            return;
        }
        if !self.try_send_normal(p) {
            self.drops.fetch_add(1, Relaxed);
        }
    }

    /// lane l just went to rest: copy what it still holds (frames in its pending write plus the newest `outstanding` frames of its ring,
    /// sized by TCP_INFO unacked + notsent, +10% +16, capped by the ring) to the front of the best other lane that is not resting.
    /// The receiver drops whichever copy arrives second.
    fn evacuate(&self, l: &Lane, outstanding: usize) {
        let k = outstanding + outstanding / 10 + 16;
        let mut frames: Vec<Vec<u8>> = {
            let ring = l.ring.lock().unwrap();
            let n = ring.len();
            ring.iter().skip(n.saturating_sub(k)).cloned().collect()
        };
        frames.extend(l.pending.lock().unwrap().iter().filter(|f| f.len() >= HDR && f[0] & 0xc0 == 0).cloned());
        if frames.is_empty() {
            return;
        }
        match self.pick(Some(l.idx), true) {
            Some(t) if !t.resting.load(Relaxed) => {
                self.evac_ev.fetch_add(1, Relaxed);
                for fr in frames {
                    self.replayed.fetch_add(1, Relaxed);
                    Self::enqueue(t, fr, true);
                }
            }
            _ => {} // nowhere to go (all lanes resting): counted by restall
        }
    }

    /// queue a normal datagram on the least loaded lane; false when every lane is full (nothing is consumed: no sequence number)
    fn try_send_normal(&self, p: &[u8]) -> bool {
        let Some(l) = self.pick(None, false) else {
            return false;
        };
        let seq = self.seq.fetch_add(1, Relaxed);
        let mut fr = self.frame();
        fr.extend_from_slice(&(p.len() as u16).to_be_bytes());
        fr.extend_from_slice(&seq.to_be_bytes());
        fr.extend_from_slice(p);
        Self::enqueue(l, fr, false);
        true
    }

    /// like send(), but when every lane is full it WAITS for room instead of dropping: the pressure goes back into the kernel's
    /// UDP receive buffer, which is the only place packets are lost (and which is small, so the inner TCP sees it early)
    async fn send_wait(&self, p: &[u8]) {
        if p.len() > MAX_DATAGRAM {
            self.oversize.fetch_add(1, Relaxed);
            return;
        }
        if self.cfg.fast > 0 && p.len() <= self.cfg.fast {
            self.send(p);
            return;
        }
        loop {
            let notified = self.room.notified();
            tokio::pin!(notified);
            notified.as_mut().enable(); // register before checking, so a wake-up between the check and the wait is not lost
            if self.try_send_normal(p) {
                return;
            }
            notified.await;
        }
    }

    fn deliver(&self, p: &[u8]) {
        if self.connected {
            let _ = self.udp.try_send(p);
        } else if let Some(a) = *self.peer.lock().unwrap() {
            let _ = self.udp.try_send_to(p, a);
        }
        self.delivered.fetch_add(1, Relaxed);
    }

    /// with batching, in-order datagrams are collected and written to the UDP socket with one sendmmsg while the reorder lock is held
    fn emit(&self, pool: &mut Vec<Vec<u8>>, out: &mut Vec<Vec<u8>>, p: Vec<u8>) {
        if self.cfg.batch > 1 {
            out.push(p);
        } else {
            self.deliver(&p);
            if pool.len() < 8192 {
                pool.push(p);
            }
        }
    }

    fn drain_out(&self, out: &mut Vec<Vec<u8>>, pool: &mut Vec<Vec<u8>>) {
        if out.is_empty() {
            return;
        }
        if out.len() == 1 {
            self.deliver(&out[0]);
        } else {
            self.send_many(out);
        }
        for v in out.drain(..) {
            if pool.len() < 8192 {
                pool.push(v);
            }
        }
    }

    fn send_many(&self, out: &[Vec<u8>]) {
        let fd = self.udp.as_raw_fd();
        let peer = *self.peer.lock().unwrap();
        let mut sa: libc::sockaddr_in = unsafe { std::mem::zeroed() };
        let mut named = false;
        if !self.connected {
            match peer {
                Some(SocketAddr::V4(v4)) => {
                    sa.sin_family = libc::AF_INET as u16;
                    sa.sin_port = v4.port().to_be();
                    sa.sin_addr.s_addr = u32::from_ne_bytes(v4.ip().octets());
                    named = true;
                }
                _ => {
                    for p in out {
                        self.deliver(p);
                    }
                    return;
                }
            }
        }
        for chunk in out.chunks(64) {
            let mut iov: Vec<libc::iovec> = chunk.iter().map(|p| libc::iovec { iov_base: p.as_ptr() as *mut libc::c_void, iov_len: p.len() }).collect();
            let mut msgs: Vec<libc::mmsghdr> = Vec::with_capacity(chunk.len());
            for i in 0..chunk.len() {
                let mut h: libc::msghdr = unsafe { std::mem::zeroed() };
                h.msg_iov = &mut iov[i] as *mut libc::iovec;
                h.msg_iovlen = 1;
                if named {
                    h.msg_name = &mut sa as *mut libc::sockaddr_in as *mut libc::c_void;
                    h.msg_namelen = std::mem::size_of::<libc::sockaddr_in>() as u32;
                }
                msgs.push(libc::mmsghdr { msg_hdr: h, msg_len: 0 });
            }
            let r = unsafe { libc::sendmmsg(fd, msgs.as_mut_ptr(), msgs.len() as u32, libc::MSG_DONTWAIT) };
            let sent = if r > 0 { r as usize } else { 0 };
            self.delivered.fetch_add(sent as u64, Relaxed);
        }
    }

    /// the task that owns the reorder buffer: lane readers send (seq, payload) here; it restores the order and delivers
    async fn reorder_task(self: Arc<Self>, mut rx: mpsc::Receiver<Msg>) {
        let mut rb = new_reorder();
        let mut out: Vec<Vec<u8>> = Vec::new();
        let mut tick = tokio::time::interval(Duration::from_millis(2));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                m = rx.recv() => {
                    let Some(m) = m else { return };
                    self.handle(&mut rb, &mut out, m);
                    for _ in 0..63 {
                        match rx.try_recv() {
                            Ok(m2) => self.handle(&mut rb, &mut out, m2),
                            Err(_) => break,
                        }
                    }
                    self.drain_out(&mut out, &mut rb.pool);
                }
                _ = tick.tick() => {
                    self.expire(&mut rb, &mut out);
                    self.drain_out(&mut out, &mut rb.pool);
                }
            }
            self.held.store(rb.held, Relaxed);
        }
    }

    /// skip every gap whose wait has run out, in one pass (not one gap per tick)
    fn expire(&self, rb: &mut Reorder, out: &mut Vec<Vec<u8>>) {
        let wait = Duration::from_nanos(self.wait_ns.load(Relaxed));
        while rb.held > 0 && rb.oldest.elapsed() > wait {
            let before = rb.next;
            self.skip(rb, out);
            if rb.next == before {
                break; // no progress: nothing more to skip
            }
        }
    }

    fn handle(&self, rb: &mut Reorder, out: &mut Vec<Vec<u8>>, m: Msg) {
        match m {
            Msg::Data(seq, p) => self.push_owned(rb, out, seq, p),
        }
    }

    fn push_owned(&self, rb: &mut Reorder, out: &mut Vec<Vec<u8>>, seq: u32, p: Vec<u8>) {
        self.last_rx.store(now_ns(), Relaxed);
        rb.started = true; // a fresh session expects sequence 0; a session that resumes far ahead is resynchronised below
        loop {
            let d = seq.wrapping_sub(rb.next);
            if d == 0 {
                self.emit(&mut rb.pool, out, p);
                rb.next = rb.next.wrapping_add(1);
                self.flush(rb, out);
                return;
            } else if d >= 0x8000_0000 {
                // arrived after its gap was skipped: still hand it over, WireGuard accepts reordering
                // arrived after its gap was skipped (or a duplicate of a replayed frame): not delivered, so the inner TCP never sees
                // an out-of-order or repeated packet; it counts as one loss, which is what it was
                self.late.fetch_add(1, Relaxed);
                self.late_dropped.fetch_add(1, Relaxed);
                if rb.pool.len() < 8192 {
                    rb.pool.push(p);
                }
                return;
            } else if (d as usize) < HOLD_SLOTS {
                let i = (seq as usize) & (HOLD_SLOTS - 1);
                if rb.slots[i].is_some() {
                    self.dup_dropped.fetch_add(1, Relaxed); // already waiting: a duplicate
                    return;
                }
                rb.held += 1;
                rb.at[i] = Instant::now();
                if rb.held == 1 {
                    rb.oldest = rb.at[i];
                }
                rb.slots[i] = Some(p);
                self.reordered.fetch_add(1, Relaxed);
                return;
            } else if rb.held == 0 {
                // far in the future with nothing waiting: resynchronise
                self.skipped.fetch_add(d as u64, Relaxed);
                rb.next = seq;
            } else {
                self.overflow_skips.fetch_add(1, Relaxed); // the 8192-slot window is full: a gap is skipped early
                self.skip(rb, out);
            }
        }
    }

    fn note_hold(&self, d: Duration) {
        let us = d.as_micros() as u64;
        const B: [u64; 9] = [1000, 2000, 5000, 10_000, 20_000, 50_000, 100_000, 200_000, 500_000];
        let i = B.iter().position(|&b| us < b).unwrap_or(9);
        self.hold_hist[i].fetch_add(1, Relaxed);
        self.hold_max_ns.fetch_max(d.as_nanos() as u64, Relaxed);
    }

    fn flush(&self, rb: &mut Reorder, out: &mut Vec<Vec<u8>>) {
        let now = Instant::now();
        loop {
            let i = (rb.next as usize) & (HOLD_SLOTS - 1);
            match rb.slots[i].take() {
                Some(p) => {
                    rb.held -= 1;
                    self.note_hold(now.saturating_duration_since(rb.at[i]));
                    self.emit(&mut rb.pool, out, p);
                    rb.next = rb.next.wrapping_add(1);
                }
                None => break,
            }
        }
        if rb.held > 0 {
            // the packets still waiting have been waiting since they arrived, not since now
            for d in 0..HOLD_SLOTS {
                let i = (rb.next.wrapping_add(d as u32) as usize) & (HOLD_SLOTS - 1);
                if rb.slots[i].is_some() {
                    rb.oldest = rb.at[i];
                    break;
                }
            }
        }
    }

    /// give up waiting for the missing datagram(s) in front of the oldest held one
    fn skip(&self, rb: &mut Reorder, out: &mut Vec<Vec<u8>>) {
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
        self.flush(rb, out);
    }
}

fn new_reorder() -> Reorder {
    let now0 = Instant::now();
    Reorder { next: 0, started: false, slots: (0..HOLD_SLOTS).map(|_| None).collect(), held: 0, oldest: now0, at: vec![now0; HOLD_SLOTS], pool: Vec::new() }
}

// ------------------------------------------------------------------ recvmmsg batch
struct RecvBatch {
    bufs: Vec<Vec<u8>>,
    iov: Vec<libc::iovec>,
    msgs: Vec<libc::mmsghdr>,
    addrs: Vec<libc::sockaddr_storage>,
}

// the raw pointers inside point into this struct's own heap buffers and the struct is used by one task at a time
unsafe impl Send for RecvBatch {}

impl RecvBatch {
    fn new(n: usize) -> Box<RecvBatch> {
        let mut rb = Box::new(RecvBatch { bufs: (0..n).map(|_| vec![0u8; 16384]).collect(), iov: Vec::new(), msgs: Vec::new(), addrs: vec![unsafe { std::mem::zeroed() }; n] });
        for i in 0..n {
            rb.iov.push(libc::iovec { iov_base: rb.bufs[i].as_mut_ptr() as *mut libc::c_void, iov_len: 16384 });
        }
        for i in 0..n {
            let mut h: libc::msghdr = unsafe { std::mem::zeroed() };
            h.msg_iov = &mut rb.iov[i] as *mut libc::iovec;
            h.msg_iovlen = 1;
            h.msg_name = &mut rb.addrs[i] as *mut libc::sockaddr_storage as *mut libc::c_void;
            h.msg_namelen = std::mem::size_of::<libc::sockaddr_storage>() as u32;
            rb.msgs.push(libc::mmsghdr { msg_hdr: h, msg_len: 0 });
        }
        rb
    }

    fn recv(&mut self, fd: i32) -> std::io::Result<usize> {
        for m in self.msgs.iter_mut() {
            m.msg_hdr.msg_namelen = std::mem::size_of::<libc::sockaddr_storage>() as u32;
        }
        let r = unsafe { libc::recvmmsg(fd, self.msgs.as_mut_ptr(), self.msgs.len() as u32, libc::MSG_DONTWAIT, std::ptr::null_mut()) };
        if r < 0 {
            Err(std::io::Error::last_os_error())
        } else {
            Ok(r as usize)
        }
    }

    fn packet(&self, i: usize) -> &[u8] {
        &self.bufs[i][..self.msgs[i].msg_len as usize]
    }

    fn addr(&self, i: usize) -> Option<SocketAddr> {
        let ss = &self.addrs[i];
        if ss.ss_family as i32 == libc::AF_INET {
            let sin = unsafe { &*(ss as *const libc::sockaddr_storage as *const libc::sockaddr_in) };
            Some(SocketAddr::from((std::net::Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)), u16::from_be(sin.sin_port))))
        } else {
            None
        }
    }
}

async fn read_batch(udp: &UdpSocket, rb: &mut RecvBatch) -> std::io::Result<usize> {
    loop {
        udp.readable().await?;
        match udp.try_io(Interest::READABLE, || rb.recv(udp.as_raw_fd())) {
            Ok(n) => return Ok(n),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => continue,
            Err(e) => return Err(e),
        }
    }
}

fn now_ns() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_nanos() as i64).unwrap_or(0)
}

// ------------------------------------------------------------------ lane I/O
async fn reader(mut r: BufReader<OwnedReadHalf>, s: Arc<Session>, l: Arc<Lane>) {
    let mut h = [0u8; HDR];
    let mut buf: Vec<u8> = vec![0u8; 32768];
    loop {
        if r.read_exact(&mut h).await.is_err() {
            return;
        }
        let raw = u16::from_be_bytes([h[0], h[1]]);
        let (fast, par, n) = (raw & 0x8000 != 0, raw & 0x8000 == 0 && raw & 0x4000 != 0, (raw & 0x3fff) as usize);
        let seq = u32::from_be_bytes([h[2], h[3], h[4], h[5]]);
        if r.read_exact(&mut buf[..n]).await.is_err() {
            return;
        }
        l.rx_pk.fetch_add(1, Relaxed);
        if fast {
            s.fast_rx.fetch_add(1, Relaxed);
            s.last_rx.store(now_ns(), Relaxed);
            s.deliver(&buf[..n]); // no sequence number: bypasses the reorder buffer
        } else if par {
            // bit 14 was the parity flag of v0.0.6; the frame is read and ignored
        } else {
            let p = buf[..n].to_vec();
            if s.rtx.send(Msg::Data(seq, p)).await.is_err() {
                return;
            }
        }
    }
}

async fn writer(mut w: OwnedWriteHalf, l: Arc<Lane>, s: Arc<Session>, kill0: u64, replay: bool, testdrop: u64) {
    let mut dcount: u64 = 0;
    let mut g = l.rxs.lock().await; // one writer per lane at a time
    let (nrx, frx) = &mut *g;
    let mut buf: Vec<u8> = Vec::with_capacity(32768);
    loop {
        // the first frame (waiting for it if the lane is idle), fast-path frames first
        let first = if let Ok(f) = frx.try_recv() {
            f
        } else if let Ok(f) = nrx.try_recv() {
            f
        } else {
            tokio::select! {
                biased;
                f = frx.recv() => match f { Some(f) => f, None => return },
                n = nrx.recv() => match n { Some(n) => n, None => return },
            }
        };
        if replay && l.resting.load(Relaxed) {
            // resting lane: hand queued frames to a healthy lane instead of writing them into a stalled connection
            if let Some(t) = s.pick(Some(l.idx), true) {
                if !t.resting.load(Relaxed) {
                    let _ = l.qlen.try_update(Relaxed, Relaxed, |v| Some(v.saturating_sub(1)));
                    let front = first.len() >= HDR && first[0] & 0x80 != 0;
                    Session::enqueue(t, first, front);
                    continue;
                }
            }
        }
        let mut batch = std::mem::take(&mut *l.pending.lock().unwrap());
        batch.clear();
        buf.clear();
        if testdrop > 0 && first.len() >= HDR && first[0] & 0xc0 == 0 {
            dcount += 1;
        }
        if !(testdrop > 0 && first.len() >= HDR && first[0] & 0xc0 == 0 && dcount % testdrop == 0) {
            buf.extend_from_slice(&first);
        }
        batch.push(first);
        while buf.len() < 14000 {
            let f = if let Ok(f) = frx.try_recv() {
                f
            } else if let Ok(f) = nrx.try_recv() {
                f
            } else {
                break;
            };
            if testdrop > 0 && f.len() >= HDR && f[0] & 0xc0 == 0 {
                dcount += 1;
                if dcount % testdrop == 0 {
                    batch.push(f); // counted as sent, never written
                    continue;
                }
            }
            buf.extend_from_slice(&f);
            batch.push(f);
        }
        let count = batch.len();
        *l.pending.lock().unwrap() = batch; // kept here while the write is in progress, so a dying lane can hand them over
        if w.write_all(&buf).await.is_err() {
            return;
        }
        // only now are they in the kernel socket
        l.qlen.fetch_sub(count, Relaxed);
        l.tx_pk.fetch_add(count as u64, Relaxed);
        l.room.notify_waiters();
        let mut done = std::mem::take(&mut *l.pending.lock().unwrap());
        if replay {
            let mut ring = l.ring.lock().unwrap();
            for fr in done.iter() {
                if fr.len() >= HDR && fr[0] & 0xc0 == 0 {
                    // data frames only (not fast-path, not parity)
                    if ring.len() >= 512 {
                        ring.pop_front();
                    }
                    ring.push_back(fr.clone());
                }
            }
        }
        {
            let mut pool = l.fpool.lock().unwrap();
            for fr in done.drain(..) {
                if pool.len() < 8192 {
                    pool.push(fr);
                }
            }
        }
        *l.pending.lock().unwrap() = done;
        if kill0 > 0 && l.idx == 0 && !l.killed.load(Relaxed) && l.tx_pk.load(Relaxed) >= kill0 {
            // fault injection (test only): close this lane's connection; run_lane re-queues what is left on the other lanes
            l.killed.store(true, Relaxed);
            let _ = w.shutdown().await;
            return;
        }
    }
}

async fn run_lane(s: Arc<Session>, l: Arc<Lane>, stream: TcpStream) {
    l.kick.notify_waiters(); // end a previous connection of this lane
    let my = l.gen.fetch_add(1, Relaxed) + 1;
    s.requeue(&l).await; // frames left by a previous connection of this lane go to the other lanes
    l.alive.store(true, Relaxed);
    l.room.notify_waiters();
    l.fd.store(stream.as_raw_fd(), Relaxed);
    l.pen.store(0, Relaxed);
    l.rto.store(false, Relaxed);
    let (r, w) = stream.into_split();
    let rd = reader(BufReader::with_capacity(64 << 10, r), s.clone(), l.clone());
    let wr = writer(w, l.clone(), s.clone(), s.cfg.kill0, s.cfg.evac, s.cfg.testdrop);
    tokio::select! { _ = rd => {}, _ = wr => {}, _ = l.kick.notified() => {} }
    if l.gen.load(Relaxed) == my {
        l.alive.store(false, Relaxed);
        l.fd.store(-1, Relaxed);
        s.requeue(&l).await;
    }
}

// ------------------------------------------------------------------ client
async fn connect_lane(cfg: &Cfg, s: &Session, sid: &[u8; 8], idx: usize) -> std::io::Result<TcpStream> {
    let addr = lookup_host(&cfg.connect).await?.next().ok_or_else(|| std::io::Error::other("cannot resolve"))?;
    let sock = if addr.is_ipv4() { TcpSocket::new_v4()? } else { TcpSocket::new_v6()? };
    tune_fd(cfg, sock.as_raw_fd());
    set_pacing(cfg, sock.as_raw_fd(), cfg.lanes);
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
    if cfg.batch > 1 {
        let mut rb = RecvBatch::new(cfg.batch);
        loop {
            let n = match read_batch(&udp, &mut rb).await {
                Ok(n) => n,
                Err(_) => continue,
            };
            if let Some(a) = rb.addr(0) {
                let mut p = s.peer.lock().unwrap();
                if *p != Some(a) {
                    *p = Some(a);
                }
            }
            for i in 0..n {
                s.send_wait(rb.packet(i)).await;
            }
        }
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
        s.send_wait(&buf[..n]).await;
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
    {
        // sessions without a live lane and without traffic for session_idle are removed and their tasks stopped
        let (ss, cfg2) = (sessions.clone(), cfg.clone());
        tokio::spawn(async move {
            loop {
                sleep(Duration::from_secs(5)).await;
                let mut map = ss.lock().await;
                if !cfg2.stats.is_zero() {
                    eprintln!("[server] sessions_in_map={} sessions_live={}", map.len(), LIVE_SESSIONS.load(Relaxed));
                }
                let idle = cfg2.session_idle.as_nanos() as i64;
                let dead: Vec<[u8; 8]> = map
                    .iter()
                    .filter(|(_, s)| !s.lanes.iter().any(|l| l.alive.load(Relaxed)) && now_ns() - s.last_rx.load(Relaxed) > idle)
                    .map(|(k, _)| *k)
                    .collect();
                for k in dead {
                    if let Some(s) = map.remove(&k) {
                        for h in s.tasks.lock().unwrap().drain(..) {
                            h.abort();
                        }
                    }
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
                        let h = tokio::spawn(async move {
                            if s2.cfg.batch > 1 {
                                let mut rb = RecvBatch::new(s2.cfg.batch);
                                while let Ok(n) = read_batch(&s2.udp, &mut rb).await {
                                    for i in 0..n {
                                        s2.send_wait(rb.packet(i)).await;
                                    }
                                }
                            } else {
                                let mut buf = vec![0u8; 65536];
                                while let Ok(k) = s2.udp.recv(&mut buf).await {
                                    s2.send_wait(&buf[..k]).await;
                                }
                            }
                        });
                        s.tasks.lock().unwrap().push(h.abort_handle());
                        s
                    }
                }
            };
            set_pacing(&cfg, c.as_raw_fd(), n);
            if idx >= s.lanes.len() || c.write_all(&[1]).await.is_err() {
                return;
            }
            let l = s.lanes[idx].clone();
            l.reconnects.fetch_add(1, Relaxed);
            run_lane(s, l, c).await;
        });
    }
}

fn lane_retx(fd: i32) -> (u64, u64) {
    if fd < 0 {
        return (0, 0);
    }
    let mut buf = [0u8; 256];
    let mut len = buf.len() as u32;
    let r = unsafe { libc::getsockopt(fd, libc::IPPROTO_TCP, 11, buf.as_mut_ptr() as *mut libc::c_void, &mut len) };
    if r != 0 || len < 104 {
        return (0, 0);
    }
    let segs = u32::from_ne_bytes([buf[100], buf[101], buf[102], buf[103]]) as u64;
    let bytes = if len >= 216 { u64::from_ne_bytes([buf[208], buf[209], buf[210], buf[211], buf[212], buf[213], buf[214], buf[215]]) } else { segs * 1448 };
    (segs, bytes)
}

fn print_stats(name: &str, s: &Session) {
    let held = s.held.load(Relaxed);
    let (mut rsegs, mut rbytes) = (0u64, 0u64);
    for l in &s.lanes {
        let (a, b) = lane_retx(l.fd.load(Relaxed));
        rsegs += a;
        rbytes += b;
    }
    let hist: Vec<String> = s.hold_hist.iter().map(|h| h.load(Relaxed).to_string()).collect();
    let mut line = format!("[{}] delivered={} reordered={} late={} (dropped {}, dup {}) skipped={} drops={} held={} fast_tx={} fast_rx={} rto_skips={} wait={}ms oversize={} replayed={} hold_hist={} hold_max_ms={:.1} overflow={} retx_segs={} retx_bytes={} cwnd4_ep={} cwnd4_max_ms={:.0} loss_entries={} recov_entries={} evac_ev={} rest2={} restall={} lanes:", name, s.delivered.load(Relaxed), s.reordered.load(Relaxed),
        s.late.load(Relaxed), s.late_dropped.load(Relaxed), s.dup_dropped.load(Relaxed), s.skipped.load(Relaxed), s.drops.load(Relaxed), held, s.fast_tx.load(Relaxed), s.fast_rx.load(Relaxed), s.skipped_rto.load(Relaxed), s.wait_ns.load(Relaxed) / 1_000_000, s.oversize.load(Relaxed), s.replayed.load(Relaxed), hist.join(","), s.hold_max_ns.load(Relaxed) as f64 / 1e6, s.overflow_skips.load(Relaxed), rsegs, rbytes,
        s.lanes.iter().map(|l| l.cw4_episodes.load(Relaxed)).sum::<u64>(), s.lanes.iter().map(|l| l.cw4_longest_ns.load(Relaxed)).max().unwrap_or(0) as f64 / 1e6,
        s.lanes.iter().map(|l| l.loss_entries.load(Relaxed)).sum::<u64>(), s.lanes.iter().map(|l| l.recov_entries.load(Relaxed)).sum::<u64>(), s.evac_ev.load(Relaxed), s.rest2.load(Relaxed), s.restall.load(Relaxed));
    for l in &s.lanes {
        line += &format!(" {}{{up={} tx={} rx={} q={}/{} re={}}}", l.idx, l.alive.load(Relaxed) as u8, l.tx_pk.load(Relaxed), l.rx_pk.load(Relaxed),
            l.qlen.load(Relaxed), l.cap.load(Relaxed), l.reconnects.load(Relaxed));
    }
    eprintln!("{line}");
}

fn main() {
    // glibc malloc fragments badly across many threads when sessions come and go (measured: server RSS grew 7-12 MB per 100 client restarts
    // with the defaults and stayed flat with these two limits): few arenas, and big blocks (the 8192-slot tables) always returned to the OS.
    // This must happen BEFORE the runtime starts its worker threads, so main builds the runtime by hand.
    #[cfg(target_env = "gnu")]
    unsafe {
        libc::mallopt(libc::M_ARENA_MAX, 2);
        libc::mallopt(libc::M_MMAP_THRESHOLD, 65536);
    }
    tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("runtime").block_on(real_main());
}

async fn real_main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() >= 2 && (args[1] == "version" || args[1] == "--version") {
        println!("udp2ntcp-rs {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    if args.len() < 2 || (args[1] != "client" && args[1] != "server") {
        eprintln!("usage: udp2ntcp-rs client|server [-listen A] [-connect A] [-forward A] [-lanes N] -psk KEY [-cc bbr] [-lowat B] [-sndbuf B] [-rcvbuf B] [-udpbuf B] [-queue N] [-wait 30ms] [-stats 10s]");
        std::process::exit(2);
    }
    let cfg = parse(&args[2..]);
    if cfg.psk.is_empty() || cfg.listen.is_empty() {
        eprintln!("-psk and -listen are required");
        std::process::exit(2);
    }
    if args[1] == "client" && (cfg.lanes == 0 || cfg.lanes > 64) {
        eprintln!("-lanes must be between 1 and 64");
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

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg() -> Cfg {
        let mut c = parse(&[]);
        c.psk = "k".into();
        c.wait = Duration::from_millis(50);
        c.batch = 1;
        c
    }

    /// a session whose UDP output is a connected socket we can read from
    async fn session(n: usize) -> (Arc<Session>, UdpSocket) {
        let rx = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let tx = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        tx.connect(rx.local_addr().unwrap()).await.unwrap();
        tx.writable().await.unwrap(); // let the runtime register the socket as writable before the session sends
        (Session::new(&cfg(), n, Arc::new(tx), true), rx)
    }

    #[tokio::test]
    async fn every_expired_gap_is_skipped_in_one_pass() {
        let (s, rx) = session(2).await;
        let mut rb = new_reorder();
        let mut out = Vec::new();
        for seq in [1u32, 3, 5] {
            s.push_owned(&mut rb, &mut out, seq, vec![seq as u8; 10]); // gaps at 0, 2, 4
        }
        assert_eq!(rb.held, 3);
        let old = Instant::now() - Duration::from_secs(1);
        for seq in [1usize, 3, 5] {
            rb.at[seq] = old; // they have all been waiting for a second
        }
        rb.oldest = old;
        s.expire(&mut rb, &mut out); // ONE call
        s.drain_out(&mut out, &mut rb.pool);
        assert_eq!(rb.held, 0, "all three gaps must go in one pass");
        assert_eq!(s.skipped.load(Relaxed), 3);
        let mut buf = [0u8; 64];
        for want in [1u8, 3, 5] {
            let n = tokio::time::timeout(Duration::from_secs(1), rx.recv(&mut buf)).await.unwrap().unwrap();
            assert_eq!((n, buf[0]), (10, want));
        }
    }

    #[tokio::test]
    async fn requeue_moves_the_backlog_and_keeps_the_count_right() {
        let (s, _rx) = session(2).await;
        for l in &s.lanes {
            l.alive.store(true, Relaxed);
        }
        for i in 0..10u8 {
            Session::enqueue(&s.lanes[0], vec![i; 8], false);
        }
        assert_eq!(s.lanes[0].qlen.load(Relaxed), 10);
        s.requeue(&s.lanes[0]).await;
        assert_eq!(s.lanes[0].qlen.load(Relaxed), 0, "the dead lane's count is subtracted, not stored as 0 over a racing enqueue");
        assert_eq!(s.lanes[1].qlen.load(Relaxed), 10);
        assert_eq!(s.drops.load(Relaxed), 0);
        assert!(!s.lanes[0].alive.load(Relaxed));
    }

    #[tokio::test]
    async fn a_lane_keeps_its_backlog_when_no_other_lane_is_up() {
        let (s, _rx) = session(2).await;
        for i in 0..5u8 {
            Session::enqueue(&s.lanes[0], vec![i; 8], false);
        }
        // lane 1 was never up
        s.requeue(&s.lanes[0]).await;
        assert_eq!(s.drops.load(Relaxed), 0, "no drops: the frames stay on the lane");
        assert_eq!(s.lanes[0].qlen.load(Relaxed), 5);
        let mut g = s.lanes[0].rxs.lock().await;
        let mut got = 0;
        while g.0.try_recv().is_ok() {
            got += 1;
        }
        assert_eq!(got, 5);
    }

    #[tokio::test]
    async fn oversize_datagrams_are_refused() {
        let (s, _rx) = session(1).await;
        s.lanes[0].alive.store(true, Relaxed);
        s.send_wait(&vec![0u8; MAX_DATAGRAM + 1]).await;
        assert_eq!(s.oversize.load(Relaxed), 1);
        assert_eq!(s.lanes[0].qlen.load(Relaxed), 0);
        s.send_wait(&vec![0u8; MAX_DATAGRAM]).await;
        assert_eq!(s.lanes[0].qlen.load(Relaxed), 1);
    }

    #[test]
    fn lanes_flag_and_defaults() {
        let c = parse(&["-lanes".into(), "4".into(), "-user-timeout".into(), "3000".into()]);
        assert_eq!((c.lanes, c.user_timeout), (4, 3000));
        assert_eq!(parse(&[]).user_timeout, 5000);
    }
}
