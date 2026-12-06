#![allow(
    clippy::too_many_arguments,
    clippy::type_complexity,
    clippy::needless_range_loop
)]
//! udp2nlane (formerly udp2ntcp): carry one UDP flow over N outbound TCP connections ("lanes"), (the wire format is its own since U2N3; no longer compatible with the Go prototype).
//!
//!   client: udp2nlane client -listen 127.0.0.1:3400 -connect relay:8300 -lanes 8 -psk KEY
//!   server: udp2nlane server -listen 0.0.0.0:8300 -forward 127.0.0.1:51820 -psk KEY
//!
//! Frame: len u16 | seq u32 | payload. Each datagram goes to the least loaded live lane; the receiver restores the order
//! (bounded wait). Per-socket options: congestion control, TCP_NODELAY, TCP_NOTSENT_LOWAT, SO_SNDBUF/SO_RCVBUF.
mod metrics;
mod tls;
mod ulane;
#[allow(dead_code)]
mod ws;
use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::os::fd::AsRawFd;
use std::sync::atomic::{
    AtomicBool, AtomicI32, AtomicI64, AtomicU32, AtomicU64, AtomicU8, AtomicUsize,
    Ordering::Relaxed,
};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::{engine::general_purpose::STANDARD as B64, Engine};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, Interest};
use tokio::net::{lookup_host, TcpListener, TcpSocket, TcpStream, UdpSocket};
use tokio::sync::{mpsc, Mutex as TMutex, Notify};
use tokio::time::{sleep, timeout};

const HDR: usize = 6;
const CHAN_SKIP: u8 = 255; // reserved channel id of the skip notice (fast frame, payload = u32 sequence numbers)
const FLAG_FAST: u16 = 0x8000;
const FLAG_CHAN: u16 = 0x4000; // v0.0.26: one channel byte follows the 6-byte header (absent = channel 0, today's behaviour: forward to the local WireGuard)

/// append one frame: len u16 (bit 15 fast path, bit 14 channel byte present) + seq u32 (0 for fast-path frames) + [channel u8] + payload
fn build_frame(fr: &mut Vec<u8>, p: &[u8], seq: u32, fast: bool, chan: u8) {
    let len =
        p.len() as u16 | if fast { FLAG_FAST } else { 0 } | if chan != 0 { FLAG_CHAN } else { 0 };
    fr.extend_from_slice(&len.to_be_bytes());
    fr.extend_from_slice(&seq.to_be_bytes());
    if chan != 0 {
        fr.push(chan);
    }
    fr.extend_from_slice(p);
}

/// the header fields of a frame: (fast, has channel byte, payload length, sequence)
fn parse_header(h: &[u8; HDR]) -> (bool, bool, usize, u32) {
    let raw = u16::from_be_bytes([h[0], h[1]]);
    (
        raw & FLAG_FAST != 0,
        raw & FLAG_CHAN != 0,
        (raw & 0x3fff) as usize,
        u32::from_be_bytes([h[2], h[3], h[4], h[5]]),
    )
}
const MAGIC4: &[u8; 4] = b"U2N4"; // v0.0.27: Ed25519 identities (like WireGuard keys); the lanes still carry WireGuard ciphertext, there is no data-plane crypto
type PubKey = [u8; 32];
const CH_LEN: usize = 36; // server -> client: magic 4 + challenge 32
const CLI_HS: usize = 122; // client -> server: public key 32 + session id 8 + lane index 1 + lane count 1 + client nonce 16 + signature 64
const SRV_ACK: usize = 73; // server -> client: 1 + epoch 8 + signature 64
static LIVE_SESSIONS: AtomicI64 = AtomicI64::new(0);
pub static BAD_TAG: AtomicU64 = AtomicU64::new(0); // UDP lane datagrams dropped because the header tag did not verify (before any parsing)
pub static BAD_COOKIE: AtomicU64 = AtomicU64::new(0); // AUTH datagrams dropped because the cookie was not one we issued (before any signature work)
pub static HELLOS: AtomicU64 = AtomicU64::new(0); // HELLO datagrams answered with a stateless cookie
pub static WIRE_MISMATCH: AtomicU64 = AtomicU64::new(0); // wire-version mismatches: a server refusing a HELLO of another version, or a client receiving the refusal
const MAX_DATAGRAM: usize = 16383; // the frame length field has 14 bits
const HOLD_SLOTS: usize = 8192; // reorder window (power of two)

// ------------------------------------------------------------------ peers and the relay's channel table (v0.0.27)
struct SiteCfg {
    name: String,
    rate: u64,        // Mbit/s bucket toward this site (0 = the server's -rate-total)
    intake: Duration, // CoDel target of this site's session (zero = the server's -intake-delay)
}

#[derive(Default)]
struct RelayTable {
    sites: HashMap<PubKey, SiteCfg>,
    routes: HashMap<(PubKey, u8), (PubKey, u8)>, // (site, channel) -> (site, channel), both directions stored
    device_ports: Vec<(String, String)>, // (port, site name): parsed, served from a later version
}

/// the peers file: `site NAME PUBLICKEY [rate MBIT] [intake MS]` (an allowed client), `route A:CHAN B:CHAN` (site names, bidirectional),
/// `device-port PORT SITE`; `#` comments. Without a site line for its public key nobody gets in.
fn parse_peers(text: &str) -> Result<RelayTable, String> {
    let mut t = RelayTable::default();
    let mut names: HashMap<String, PubKey> = HashMap::new();
    for (ln, l) in text.lines().enumerate() {
        let l = l.split('#').next().unwrap_or("").trim();
        if l.is_empty() {
            continue;
        }
        let w: Vec<&str> = l.split_whitespace().collect();
        let err = |m: &str| format!("line {}: {}", ln + 1, m);
        match w[0] {
            "site" => {
                if w.len() < 3 {
                    return Err(err("site NAME PUBLICKEY [rate MBIT] [intake MS]"));
                }
                let pk = parse_pub(w[2]).map_err(|e| err(&e))?;
                let (mut rate, mut intake) = (0u64, Duration::ZERO);
                let mut i = 3;
                while i + 1 < w.len() {
                    match w[i] {
                        "rate" => rate = w[i + 1].parse().map_err(|_| err("bad rate"))?,
                        "intake" => intake = dur_or_zero(w[i + 1]),
                        o => return Err(err(&format!("unknown site option {o}"))),
                    }
                    i += 2;
                }
                if names.insert(w[1].to_string(), pk).is_some() || t.sites.contains_key(&pk) {
                    return Err(err("duplicate site name or key"));
                }
                t.sites.insert(
                    pk,
                    SiteCfg {
                        name: w[1].to_string(),
                        rate,
                        intake,
                    },
                );
            }
            "route" => {
                if w.len() != 3 {
                    return Err(err("route SITE:CHAN SITE:CHAN"));
                }
                let end = |x: &str| -> Result<(PubKey, u8), String> {
                    let (n, c) = x.split_once(':').ok_or_else(|| err("expected SITE:CHAN"))?;
                    let id = *names
                        .get(n)
                        .ok_or_else(|| err(&format!("unknown site {n} (declare sites first)")))?;
                    let c: u8 = c.parse().map_err(|_| err("bad channel"))?;
                    if c == 0 || c >= 64 {
                        return Err(err("static route channels are 1..63"));
                    }
                    Ok((id, c))
                };
                let (a, b) = (end(w[1])?, end(w[2])?);
                if t.routes.contains_key(&a) || t.routes.contains_key(&b) {
                    return Err(err("a (site, channel) can be in one route only"));
                }
                t.routes.insert(a, b);
                t.routes.insert(b, a);
            }
            "device-port" => {
                if w.len() != 3 {
                    return Err(err("device-port PORT SITE"));
                }
                if !names.contains_key(w[2]) {
                    return Err(err("unknown site"));
                }
                t.device_ports.push((w[1].to_string(), w[2].to_string()));
            }
            o => return Err(err(&format!("unknown directive {o}"))),
        }
    }
    Ok(t)
}

/// the first channel number of the dynamic range (away devices); 1..63 are static routes
const DYN_FIRST: u8 = 64;
const DEV_IDLE: Duration = Duration::from_secs(180); // a device channel idle this long is freed
const DEV_REUSE_IDLE: Duration = Duration::from_secs(30); // a full pool reuses the least recently used channel only if it was idle this long

/// a public UDP port on the relay where the away devices of one site connect (dual-stack)
struct DevPort {
    port: u16,
    site: PubKey,
    site_name: String,
    sock: Arc<UdpSocket>,
    chan_new: AtomicU64,
    chan_expired: AtomicU64,
    chan_full: AtomicU64, // a new source found no free channel
    rate_drop: AtomicU64, // dropped by the per-source bucket or the allocation limiter
    no_site: AtomicU64,   // the site is not connected
    rx_pk: AtomicU64,
    rx_bytes: AtomicU64,
    tx_pk: AtomicU64,
    tx_bytes: AtomicU64,
}

struct DevEntry {
    chan: u8,
    last: Instant,
    tokens: f64, // per-source bucket: 5,000 packets/s, burst 2,000
    t: Instant,
}

#[derive(Default)]
struct DevState {
    by_addr: HashMap<(PubKey, SocketAddr), DevEntry>,
    by_chan: HashMap<(PubKey, u8), (SocketAddr, Arc<DevPort>)>,
    alloc_tokens: HashMap<PubKey, (f64, Instant)>, // new channels per site: 20 per second, burst 40
}

/// the channel of a device source, allocated on first sight; Err(true) = rate limited, Err(false) = no free channel
fn dev_channel(
    st: &mut DevState,
    dp: &Arc<DevPort>,
    from: SocketAddr,
    now: Instant,
) -> Result<u8, bool> {
    let key = (dp.site, from);
    if let Some(e) = st.by_addr.get_mut(&key) {
        e.tokens = (e.tokens + now.duration_since(e.t).as_secs_f64() * 5000.0).min(2000.0);
        e.t = now;
        if e.tokens < 1.0 {
            return Err(true);
        }
        e.tokens -= 1.0;
        e.last = now;
        return Ok(e.chan);
    }
    let a = st.alloc_tokens.entry(dp.site).or_insert((40.0, now));
    a.0 = (a.0 + now.duration_since(a.1).as_secs_f64() * 20.0).min(40.0);
    a.1 = now;
    if a.0 < 1.0 {
        return Err(true);
    }
    // the lowest free dynamic channel of this site, else the least recently used one if it has been idle long enough
    let used: std::collections::HashSet<u8> = st
        .by_chan
        .keys()
        .filter(|(k, _)| *k == dp.site)
        .map(|(_, c)| *c)
        .collect();
    let chan = match (DYN_FIRST..=255u8).find(|c| !used.contains(c)) {
        Some(c) => c,
        None => {
            let lru = st
                .by_addr
                .iter()
                .filter(|((k, _), _)| *k == dp.site)
                .min_by_key(|(_, e)| e.last)
                .map(|((_, a), e)| (*a, e.chan, e.last));
            match lru {
                Some((addr, c, last)) if now.duration_since(last) > DEV_REUSE_IDLE => {
                    st.by_addr.remove(&(dp.site, addr));
                    st.by_chan.remove(&(dp.site, c));
                    dp.chan_expired.fetch_add(1, Relaxed);
                    c
                }
                _ => return Err(false),
            }
        }
    };
    st.alloc_tokens.get_mut(&dp.site).unwrap().0 -= 1.0;
    st.by_addr.insert(
        key,
        DevEntry {
            chan,
            last: now,
            tokens: 2000.0,
            t: now,
        },
    );
    st.by_chan.insert((dp.site, chan), (from, dp.clone()));
    dp.chan_new.fetch_add(1, Relaxed);
    Ok(chan)
}

/// free the channels of devices that have been quiet for DEV_IDLE
fn dev_expire(st: &mut DevState, now: Instant) {
    let dead: Vec<(PubKey, SocketAddr, u8)> = st
        .by_addr
        .iter()
        .filter(|(_, e)| now.duration_since(e.last) > DEV_IDLE)
        .map(|((k, a), e)| (*k, *a, e.chan))
        .collect();
    for (k, a, c) in dead {
        st.by_addr.remove(&(k, a));
        if let Some((_, dp)) = st.by_chan.remove(&(k, c)) {
            dp.chan_expired.fetch_add(1, Relaxed);
        }
    }
}

fn bind_dual(port: u16) -> std::io::Result<UdpSocket> {
    use socket2::{Domain, Socket, Type};
    let sock = match Socket::new(Domain::IPV6, Type::DGRAM, None) {
        Ok(s) if s.set_only_v6(false).is_ok() => {
            s.bind(&SocketAddr::from(([0u16; 8], port)).into())?;
            s
        }
        _ => {
            // no IPv6 on this host: IPv4 only
            let s = Socket::new(Domain::IPV4, Type::DGRAM, None)?;
            s.bind(&SocketAddr::from(([0u8; 4], port)).into())?;
            s
        }
    };
    sock.set_nonblocking(true)?;
    UdpSocket::from_std(sock.into())
}

/// the relay's live state: which session currently serves which site, and its counters
struct Relay {
    path: String,
    mtime: Mutex<Option<std::time::SystemTime>>,
    cur_table: Mutex<Arc<RelayTable>>, // the peers file, re-read when it changes (add or revoke a site without a restart)
    current: Mutex<HashMap<PubKey, Arc<Session>>>,
    devs: Mutex<DevState>,
    devports: std::sync::OnceLock<Vec<Arc<DevPort>>>,
    sites_pub: Mutex<HashMap<PubKey, String>>, // site -> the public address of its newest lane connection (for the metrics and, later, hole punching)
    fwd: AtomicU64,                            // frames re-framed to another session
    no_route: AtomicU64,                       // frames on a (site, channel) with no route
    route_down: AtomicU64,                     // route found, destination site not connected
    takeover: AtomicU64,                       // a session replaced the live session of its key id
}

impl Relay {
    /// the peers table as it is now; `refresh` (at every handshake) re-reads the file when it changed, a broken edit keeps the old table
    fn snapshot(&self) -> Arc<RelayTable> {
        self.cur_table.lock().unwrap().clone()
    }

    fn refresh(&self) {
        let m = std::fs::metadata(&self.path)
            .and_then(|m| m.modified())
            .ok();
        let mut last = self.mtime.lock().unwrap();
        if *last == m {
            return;
        }
        *last = m;
        match std::fs::read_to_string(&self.path)
            .map_err(|e| e.to_string())
            .and_then(|t| parse_peers(&t))
        {
            Ok(t) => {
                eprintln!(
                    "[peers] reloaded {}: {} sites, {} route ends",
                    self.path,
                    t.sites.len(),
                    t.routes.len()
                );
                *self.cur_table.lock().unwrap() = Arc::new(t);
            }
            Err(e) => eprintln!("[peers] {}: {e}; keeping the previous table", self.path),
        }
    }
}

/// a client-side dynamic channel: the local socket of one away device (closed when idle)
struct DynSock {
    sock: Arc<UdpSocket>,
    last: AtomicI64,
}

/// a client-side channel: a local UDP port that stands for the far side of a route
struct ChanSock {
    sock: Arc<UdpSocket>,
    last: Mutex<Option<SocketAddr>>, // where the site's WireGuard last sent from: replies go there
}

// ------------------------------------------------------------------ configuration
#[derive(Clone)]
struct Cfg {
    listen: String,
    connect: String,
    listen_ws: String, // -listen-ws ADDR (server): lanes over WebSocket, same session table as -listen
    transport: String, // -transport tcp|ws|wss|auto (client): auto starts at the lowest transport that has an address and falls back upward
    probe_s: u64, // -probe-s N (test knob): the first probe of a better transport N seconds after a fallback (default 60); later 2x, 4x, 8x, capped at 10x
    behind_proxy: bool, // -behind-proxy 1: the lane socket ends at a reverse proxy, so the path-steering socket options and rules are off
    cap_rule: u8, // -cap-rule 0|1|2|3|4 (default 4 = the jitter-robust delay signal with a drifting floor, see lane_cap_loop; 3 = the delay branch anchors the cap on the lane's delivery rate: cap = min(cap, 0.95 x best of the last 8 windows) when delay > floor + 5 ms, 2 windows of hold, growth only below floor + 3 ms): 1 = the cap cuts on loss only with a delay rise (> 2 % and delay > floor + 5 ms over two 1 MB judgements) or on loss > 10 % (policer), and climbs back to the pre-cut level at x1.1 per window after ANY cut (memory 60 s); 2 = the same signal, the fast climb only after a loss cut (a delay cut means the queue was real: no fast climb); 0 = the 0.0.50 rule (> 2 % twice)
    lanes_udp: usize, // -lanes-udp K: with UDP and TCP addresses both given, lanes 0..K-1 use UDP and the others TCP (default: all lanes UDP while the session is on UDP)
    codel_interval_auto: bool, // -codel-interval-auto 0|1 (default 1 since 0.1.2-qtarget2, 0.1.3 D13b): with UDP lanes and -rtt-auto, the intake CoDel interval is max(2 x largest lane RTT, 20 ms) instead of max(100 ms, 5 x RTT)
    cap_qfloor_ms: f64, // -cap-qfloor-ms MS (default 5, test knob): the floor of cap rule 4's delay threshold, max(MS, 2 x jitter)
    lane_cap: bool, // -lane-cap 0|1 (default 1): per-lane send-rate caps for UDP lanes (needs -rate-total, no -rate-auto): see UDP2NLANE-STEP4-DESIGN.md section 2
    gather_us: u64, // -lane-gather-us N (default 1000, 0 = off): a UDP lane writer waits for more frames when traffic is flowing, so low-rate directions still batch: min(N us, 7 datagrams at the lane's current rate, never more than 8 datagrams)
    lane_gro: bool, // -lane-gro 0|1 (default 1): UDP_GRO on the UDP lane sockets (falls back by itself when the kernel refuses)
    lane_reorder_adapt: bool, // -lane-reorder-adapt 1 (0.0.59): while more than 20 % of the datagrams a lane judged lost turn out to have arrived (spurious), its time threshold grows by srtt/4 per window (up to +1 x srtt) and its packet threshold doubles (up to +192); both decay by half in a quiet window
    lane_slid_repair: bool, // -lane-slid-repair 0|1 (default 1; attribution switch of the spurious-fix work): 0 frees a datagram that slid out of the ack window unjudged instead of judging it lost (the pre-0.0.58 behaviour)
    lane_probe_run: usize, // -lane-probe-run N (default 512): the most stored datagrams a probe judges lost together; the first probe of a silence judges its two oldest, the run only after one more evidence interval without an advancing ack (2 = the probe before the tail repair)
    lane_tail_repair: bool, // -lane-tail-repair 0|1 (default 1 since 0.0.58, 0 switches it off): a probe timeout judges every stored datagram older than srtt x 9/8 + 5 ms lost together (at most 512), and a datagram that slid out of the 256-bit ack window unjudged is judged lost and repaired instead of freed
    lane_pace: bool, // -lane-pace 0|1 (default 0): UDP lane writers send runs of at most U2N_PACE (8) datagrams spaced at 1.25 x the lane cap, instead of trains of up to 32 (.agent/release/udp-pacing.md)
    lane_gso: bool, // -lane-gso 0|1 (default 1 since 0.0.57; falls back by itself when the kernel refuses): UDP lanes send runs of equal-size datagrams as one UDP_SEGMENT message
    listen_udp: String, // -listen-udp ADDR (server): UDP lanes (no repair yet; .agent/kb/UDPLANE.md step 2)
    connect_udp: String, // -connect-udp HOST:PORT (client): every lane is a UDP lane
    listen_wss: String, // -listen-wss ADDR (server): lanes over WebSocket inside TLS (rustls); -tls-cert/-tls-key or a self-signed certificate next to the key file, pin printed
    connect_wss: String, // -connect-wss HOST:PORT (client): lanes over wss; needs -tls-pin HEX or -tls-ca FILE
    tls_cert: Option<String>,
    tls_key: Option<String>,
    tls_pin: Option<String>,
    tls_ca: Option<String>,
    tls_client: Option<Arc<rustls::ClientConfig>>,
    connect_ws: String, // -connect-ws HOST:PORT (client): all lanes over WebSocket (HTTP Upgrade on /u2n)
    forward: String,
    lanes: usize,
    udp_gso: bool, // -udp-gso 1: equal-sized datagrams towards the local UDP socket go out with UDP_SEGMENT (one skb per run)
    metrics: Option<String>, // -metrics ADDR: Prometheus text over HTTP (v0.0.28)
    key_file: Option<String>, // -key-file PATH: this end's private key (base64 seed; `udp2nlane genkey`)
    server_key: Option<String>, // client: -server-key PUBLIC: the server's public key; a server that cannot sign with it is refused
    peers: Option<String>, // server: -peers FILE: the allowed clients (public keys) and, in relay mode, the routes
    ident: Option<Arc<SigningKey>>, // loaded from key_file at start
    server_pub: Option<PubKey>,
    device_forward: Option<String>, // client: -device-forward ADDR: where the frames of dynamic channels go (the site's WireGuard)
    listen_chans: Vec<(u8, u16, Option<SocketAddr>)>, // client: -listen-chan K:PORT[:HOST:WGPORT] (repeatable): channel K on local UDP port PORT; the optional address is where the site's WireGuard listens (frames go there from the start, so a WireGuard that never sends first still receives)
    cc: String,
    lowat: i32,
    sndbuf: usize,
    rcvbuf: usize,
    udpbuf: usize,
    queue: usize,
    wait: Duration,
    stats: Duration,
    fast: usize,  // datagrams of at most this many bytes take the fast path (0 = off)
    hedge: bool,  // fast-path datagrams are sent on two lanes (WireGuard drops the duplicate)
    batch: usize, // recvmmsg/sendmmsg batch size (1 = off)
    kill0: u64, // test only: lane 0 closes its connection after writing this many frames (0 = off)
    user_timeout: u32, // -user-timeout MS: TCP_USER_TIMEOUT on every lane, a lane with unacknowledged data for this long is closed (0 = off)
    session_idle: Duration, // server: a session with no live lane and no traffic for this long is removed
    intake: Duration, // -intake-delay MS: user-space intake queue with CoDel (target = this value, interval 100 ms); zero = off
    redial: bool, // -lane-redial 1 (client): a lane whose retransmitted share stays far above the others' is closed with a reset and dialled again from a new source port
    queue_ms: Duration, // -queue-ms MS (v0.0.17): per-lane queue limit = lane rate x MS / 1400 frames, floor 4, ceiling 1024 (0 = off)
    lowat_ms: Duration, // -lowat-ms MS: TCP_NOTSENT_LOWAT = lane rate x MS, 4 KB..256 KB, re-applied when the rate moves > 25% (0 = off)
    udpbuf_ms: Duration, // -udpbuf-ms MS: kernel UDP buffer = sum of lane rates x MS, 256 KB..16 MB; only with the intake queue off (0 = off)
    udp_wait_auto: bool, // -udp-wait-auto 1 (default 0): when every live lane is UDP the reorder wait is clamp(6 x largest lane RTT, 120..500 ms) instead of the 500 ms floor that covers TCP lanes' ProbeRTT stalls; UDP lanes have none, and repair needs only ~2.5 RTT
    rtt_auto: bool, // -rtt-auto 1: -wait (when not given) = clamp(8 x largest lane RTT, 500..1000 ms), CoDel interval = max(100 ms, 5 x RTT)
    wait_set: bool,
    intake_set: bool, // -intake-delay was given: the lane-type default (TCP/WS lanes 2 ms, UDP lanes 5 ms) does not apply
    lane_redial_wait: bool, // -lane-redial-wait 0|1 (default 1 since 0.0.59): when a lane ends, the reorder wait for the gaps that exist at that moment is doubled once
    lane_redial_floor: bool, // -lane-redial-floor 0|1 (default 1 since 0.0.59; also narrows the park strike window to 120 s): the re-dial rule's median term is at least the session's recent loss floor and 0.5 %
    weight: usize, // -lane-weight K (v0.0.21): pick() adds K x (lane retransmitted share over 3 s relative to the median of the others, capped at 20) frames to a lane's queue depth; 0 = off
    hold: usize, // -hold SLOTS: reorder window in packets (0 = grows with the measured packet rate, 0.5 s worth, 8192..65536)
    lane_rest: bool, // -lane-rest 1: track each lane's BBR min-RTT timer (TCP_CC_INFO) and rest the lane across its expiry, one lane at a time
    lossless: bool, // -lossless 1: keep written frames per lane until the kernel reports them acknowledged; a dying lane re-sends them on the others
    kill_rst: bool, // test only: -kill-lane0-after closes with a reset (linger 0) instead of a clean shutdown
    epoch: bool, // -epoch 1 (both ends): magic U2N2, server nonce, server epoch in the answer; the client resets once when the epoch changes
    seq_start: u32, // test only: first sequence number (both ends), to cross the 2^32 wrap
    rate_auto: Option<(u64, u64)>, // -rate-auto MIN:MAX Mbit: the bucket rate follows the lanes' retransmitted share (needs no -rate-total; starts at MAX)
    loss_target: f64,              // -loss-target PCT (default 0.5)
    rate: u64, // -rate-total MBIT: one token bucket at the intake for all lanes (frame bytes); lanes stay uncapped unless -pacing-total is also given (a loose per-socket cap that only smooths bursts) (0 = off)
    pacing: u64, // -pacing-total MBIT: SO_MAX_PACING_RATE on every lane = total / lanes (0 = off)
    testdrop: u64, // test only: the writer silently skips every Nth data frame (simulates a frame lost on the wire)
}

/// TCP_INFO poll period of the lanes. 25 ms is the value chosen in 0.0.4 when the lane state loop was written; it was the -poll flag until 0.0.57.
const LANE_POLL: Duration = Duration::from_millis(25);

/// a duration with no complaint: a garbage value reads as zero (the peers file keeps this reading)
fn dur_or_zero(s: &str) -> Duration {
    if let Some(v) = s.strip_suffix("ms") {
        Duration::from_millis(v.parse().unwrap_or(0))
    } else if let Some(v) = s.strip_suffix('s') {
        Duration::from_secs(v.parse().unwrap_or(0))
    } else {
        Duration::from_millis(s.parse().unwrap_or(0))
    }
}

/// every flag of `client` and `server`: (name, value, what it does). The defaults in `-h` are read from the `Cfg` initialiser (`default_of`), so help and defaults cannot drift; a unit test checks that this table and the parser's arms list the same names and that every default is accepted back.
const FLAGS: &[(&str, &str, &str)] = &[
    ("listen", "ADDR", "server: TCP lane listen address (host:port)"),
    ("connect", "HOST:PORT", "client: TCP lane server address"),
    ("listen-ws", "ADDR", "server: lanes over WebSocket on this address"),
    ("transport", "tcp|ws|wss|udp|auto", "client: transport (auto starts at the lowest transport with an address and falls back upward)"),
    ("probe-s", "N", "test knob: seconds to the first probe of a better transport after a fallback"),
    ("behind-proxy", "0|1", "the lane socket ends at a reverse proxy: path-steering options and rules are off"),
    ("lane-gso", "0|1", "UDP lanes send runs of equal-size datagrams as one UDP_SEGMENT message"),
    ("lane-pace", "0|1", "UDP lanes under the lane cap send spaced runs of 8 datagrams instead of trains of 32 (costs sender CPU)"),
    ("lane-tail-repair", "0|1", "UDP lane repair of a burst that ends the traffic"),
    ("lane-slid-repair", "0|1", "attribution switch: judge a datagram that slid out of the ack window lost (0 frees it unjudged)"),
    ("lane-probe-run", "N", "the most stored datagrams a probe judges lost together once the silence has lasted one more evidence interval (2 = the pre-tail-repair probe)"),
    ("lane-reorder-adapt", "0|1", "experimental: raise the loss thresholds while a lane's judged losses prove spurious"),
    ("cap-qfloor-ms", "MS", "test knob: floor of cap rule 4's delay threshold max(MS, 2 x jitter)"),
    ("codel-interval-auto", "0|1", "with UDP lanes the intake CoDel interval is max(2 x lane RTT, 20 ms), not max(100 ms, 5 x RTT) (needs -rtt-auto)"),
    ("cap-rule", "0-4", "UDP lane cap rule (4 = jitter-robust delay signal with a drifting floor)"),
    ("lanes-udp", "K", "with UDP and TCP addresses both given, lanes 0..K-1 use UDP and the others TCP"),
    ("lane-cap", "0|1", "per-lane send-rate caps for UDP lanes (needs -rate-total)"),
    ("lane-gather-us", "US", "UDP lane writer waits up to US microseconds to batch thin traffic (0 = off)"),
    ("lane-gro", "0|1", "UDP_GRO on the UDP lane sockets"),
    ("listen-udp", "ADDR", "server: UDP lanes on this address"),
    ("connect-udp", "HOST:PORT", "client: every lane is a UDP lane to this address"),
    ("listen-wss", "ADDR", "server: lanes over WebSocket inside TLS on this address"),
    ("connect-wss", "HOST:PORT", "client: lanes over wss (needs -tls-pin or -tls-ca)"),
    ("tls-cert", "FILE", "server: TLS certificate for -listen-wss"),
    ("tls-key", "FILE", "server: TLS private key for -listen-wss"),
    ("tls-pin", "HEX", "client: pinned certificate hash for -connect-wss"),
    ("tls-ca", "FILE", "client: CA file for -connect-wss"),
    ("connect-ws", "HOST:PORT", "client: all lanes over WebSocket"),
    ("forward", "ADDR", "server: where the decoded datagrams go (the local WireGuard)"),
    ("lanes", "N", "client: number of lanes"),
    ("udp-gso", "0|1", "equal-sized datagrams towards the local UDP socket go out with UDP_SEGMENT"),
    ("metrics", "ADDR", "Prometheus text over HTTP on this address"),
    ("threads", "N", "worker threads, N >= 1 (also TOKIO_WORKER_THREADS; default: 1 on x86, 2 on other arches with 4+ cpus, else 1)"),
    ("device-forward", "ADDR", "client: where the frames of dynamic channels go"),
    ("key-file", "PATH", "this end's private key (udp2nlane genkey)"),
    ("server-key", "PUBLIC", "client: the server's public key"),
    ("peers", "FILE", "server: allowed clients (public keys) and, in relay mode, the routes"),
    ("listen-chan", "K:PORT[:HOST:WGPORT]", "client: channel K on local UDP port PORT (repeatable)"),
    ("cc", "NAME", "TCP congestion control of the TCP lanes (empty = system default; a missing algorithm warns and uses the default)"),
    ("lowat", "BYTES", "TCP_NOTSENT_LOWAT of the TCP lanes"),
    ("sndbuf", "BYTES", "SO_SNDBUF of the lanes (0 = kernel default)"),
    ("rcvbuf", "BYTES", "SO_RCVBUF of the lanes (0 = kernel default)"),
    ("udpbuf", "BYTES", "kernel UDP buffer of the local socket (4 MiB while the intake delay is on, 1 MiB with -intake-delay 0; a given value wins)"),
    ("queue", "FRAMES", "per-lane queue length ceiling"),
    ("wait", "MS", "reorder wait before a gap is skipped (500 or 500ms or 2s)"),
    ("queue-ms", "MS", "per-lane queue limit as time at the lane's rate (0 = off)"),
    ("lowat-ms", "MS", "TCP_NOTSENT_LOWAT as time at the lane's rate (0 = off)"),
    ("udpbuf-ms", "MS", "kernel UDP buffer as time at the lane rates (0 = off)"),
    ("lane-weight", "K", "queue-depth penalty of a lane with a high retransmitted share (0 = off; UDP lanes under the lane cap are exempt)"),
    ("hold", "SLOTS", "reorder window in packets (0 = grows with the packet rate)"),
    ("rtt-auto", "0|1", "reorder wait and CoDel interval follow the largest lane RTT"),
    ("udp-wait-auto", "0|1", "with only UDP lanes the reorder wait follows the lane RTT"),
    ("stats", "MS", "stats line period (0 = off)"),
    ("fast", "BYTES", "datagrams up to this size take the fast path (0 = off)"),
    ("hedge", "0|1", "fast-path datagrams are sent on two lanes"),
    ("test-drop-every", "N", "test only: the writer skips every Nth data frame"),
    ("pacing-total", "MBIT", "SO_MAX_PACING_RATE on every lane = total / lanes (0 = off)"),
    ("intake-delay", "MS", "user-space intake queue with CoDel, the latency budget (0 = off)"),
    ("lane-redial-wait", "0|1", "a lane end doubles the reorder wait once for the gaps that open within three waits"),
    ("lane-redial-floor", "0|1", "floor on the re-dial rule's median term; a lane is parked after three re-dials within two minutes"),
    ("rate-auto", "MIN:MAX", "bucket rate follows the lanes' retransmitted share, in Mbit"),
    ("loss-target", "PCT", "target retransmitted share of -rate-auto"),
    ("lane-redial", "0|1", "client: a lane whose retransmitted share stays far above the others' is closed and dialled again"),
    ("lane-rest", "0|1", "rest TCP lanes across their BBR min-RTT timer"),
    ("lossless", "0|1", "keep written frames per lane until acknowledged; a dying lane re-sends them on the others"),
    ("test-kill-rst", "0|1", "test only: -kill-lane0-after closes with a reset"),
    ("epoch", "0|1", "always on (accepted for old command lines)"),
    ("test-seq-start", "N", "test only: first sequence number"),
    ("rate-total", "MBIT", "one token bucket at the intake for all lanes (0 = off)"),
    ("user-timeout", "MS", "TCP_USER_TIMEOUT on every lane (0 = off)"),
    ("session-idle", "S", "server: seconds before a session with no live lane and no traffic is removed"),
    ("kill-lane0-after", "N", "test only: lane 0 closes after writing this many frames"),
    ("batch", "N", "recvmmsg/sendmmsg batch size, 1-64 (1 = off)"),
];

/// the default of a flag as it is written on the command line, read from the parsed empty command line
fn default_of(c: &Cfg, name: &str) -> String {
    let b = |x: bool| if x { "1".to_string() } else { "0".to_string() };
    let ms = |d: Duration| {
        let m = d.as_millis();
        if m >= 1000 && m.is_multiple_of(1000) {
            format!("{}s", m / 1000)
        } else {
            m.to_string()
        }
    };
    let o = |x: &Option<String>| x.clone().unwrap_or_else(|| "(none)".to_string());
    let t = |x: &str| {
        if x.is_empty() {
            "(none)".to_string()
        } else {
            x.to_string()
        }
    };
    match name {
        "listen" => t(&c.listen),
        "connect" => t(&c.connect),
        "listen-ws" => t(&c.listen_ws),
        "transport" => "(from the addresses given)".to_string(),
        "probe-s" => c.probe_s.to_string(),
        "behind-proxy" => b(c.behind_proxy),
        "lane-gso" => b(c.lane_gso),
        "lane-pace" => b(c.lane_pace),
        "lane-tail-repair" => b(c.lane_tail_repair),
        "lane-slid-repair" => b(c.lane_slid_repair),
        "lane-probe-run" => c.lane_probe_run.to_string(),
        "lane-reorder-adapt" => b(c.lane_reorder_adapt),
        "cap-qfloor-ms" => c.cap_qfloor_ms.to_string(),
        "codel-interval-auto" => b(c.codel_interval_auto),
        "cap-rule" => c.cap_rule.to_string(),
        "lanes-udp" => {
            if c.lanes_udp == usize::MAX {
                "(all)".to_string()
            } else {
                c.lanes_udp.to_string()
            }
        }
        "lane-cap" => b(c.lane_cap),
        "lane-gather-us" => c.gather_us.to_string(),
        "lane-gro" => b(c.lane_gro),
        "listen-udp" => t(&c.listen_udp),
        "connect-udp" => t(&c.connect_udp),
        "listen-wss" => t(&c.listen_wss),
        "connect-wss" => t(&c.connect_wss),
        "tls-cert" => o(&c.tls_cert),
        "tls-key" => o(&c.tls_key),
        "tls-pin" => o(&c.tls_pin),
        "tls-ca" => o(&c.tls_ca),
        "connect-ws" => t(&c.connect_ws),
        "forward" => t(&c.forward),
        "lanes" => c.lanes.to_string(),
        "udp-gso" => b(c.udp_gso),
        "metrics" => o(&c.metrics),
        "threads" => "auto".to_string(),
        "device-forward" => o(&c.device_forward),
        "key-file" => o(&c.key_file),
        "server-key" => o(&c.server_key),
        "peers" => o(&c.peers),
        "listen-chan" => "(none)".to_string(),
        "cc" => t(&c.cc),
        "lowat" => c.lowat.to_string(),
        "sndbuf" => c.sndbuf.to_string(),
        "rcvbuf" => c.rcvbuf.to_string(),
        "udpbuf" => c.udpbuf.to_string(),
        "queue" => c.queue.to_string(),
        "wait" => ms(c.wait),
        "queue-ms" => ms(c.queue_ms),
        "lowat-ms" => ms(c.lowat_ms),
        "udpbuf-ms" => ms(c.udpbuf_ms),
        "lane-weight" => c.weight.to_string(),
        "hold" => c.hold.to_string(),
        "rtt-auto" => b(c.rtt_auto),
        "udp-wait-auto" => b(c.udp_wait_auto),
        "stats" => ms(c.stats),
        "fast" => c.fast.to_string(),
        "hedge" => b(c.hedge),
        "test-drop-every" => c.testdrop.to_string(),
        "pacing-total" => c.pacing.to_string(),
        "intake-delay" => "2 for TCP and WebSocket lanes, 5 with UDP lanes".to_string(),
        "lane-redial-wait" => b(c.lane_redial_wait),
        "lane-redial-floor" => b(c.lane_redial_floor),
        "rate-auto" => "(off)".to_string(),
        "loss-target" => c.loss_target.to_string(),
        "lane-redial" => b(c.redial),
        "lane-rest" => b(c.lane_rest),
        "lossless" => b(c.lossless),
        "test-kill-rst" => b(c.kill_rst),
        "epoch" => "1".to_string(),
        "test-seq-start" => c.seq_start.to_string(),
        "rate-total" => c.rate.to_string(),
        "user-timeout" => c.user_timeout.to_string(),
        "session-idle" => c.session_idle.as_secs().to_string(),
        "kill-lane0-after" => c.kill0.to_string(),
        "batch" => c.batch.to_string(),
        _ => "?".to_string(),
    }
}

/// the option list printed by `-h`, `--help` and `help`: each flag with its value, default and meaning
fn help_text() -> String {
    let c = parse(&[]);
    let mut s = String::from("usage: udp2nlane genkey | pubkey < private\n       udp2nlane server -listen A -forward A -key-file PRIV -peers FILE [options]\n       udp2nlane client -listen A -connect A -key-file PRIV -server-key PUBLIC [-lanes N] [options]\n\nEvery flag takes a value (0 or 1 for the on/off ones; -x 1 and -x true mean the same); a bad value stops the program with exit code 2.\nOptions (default in brackets):\n");
    for (name, val, desc) in FLAGS {
        s.push_str(&format!(
            "  -{name} {val}  [{}]\n      {desc}\n",
            default_of(&c, name)
        ));
    }
    s
}

/// `-threads N` or `--threads N` before the mode's own parser runs (the runtime needs it first)
fn thread_arg(args: &[String]) -> Option<usize> {
    let i = args
        .iter()
        .position(|a| a.starts_with('-') && a.trim_start_matches('-') == "threads")?;
    args.get(i + 1).and_then(|v| v.parse::<usize>().ok())
}

/// a number flag: a value that does not parse is an error naming the flag, not a silent fallback
fn num<T: std::str::FromStr>(k: &str, v: &str) -> Result<T, String> {
    v.parse().map_err(|_| format!("bad value for -{k}: {v:?}"))
}

/// a duration flag: `500` or `500ms` (milliseconds), `2s` (seconds)
fn dur(k: &str, s: &str) -> Result<Duration, String> {
    if let Some(v) = s.strip_suffix("ms") {
        Ok(Duration::from_millis(num(k, v)?))
    } else if let Some(v) = s.strip_suffix('s') {
        Ok(Duration::from_secs(num(k, v)?))
    } else {
        Ok(Duration::from_millis(num(k, s)?))
    }
}

/// a 0/1 flag: `1`, `true`, `on` / `0`, `false`, `off`; anything else is an error (before 0.0.60 some flags read every value but `0` as on and some every value but `1` as off)
fn flag_bool(k: &str, v: &str) -> Result<bool, String> {
    match v {
        "1" | "true" | "on" => Ok(true),
        "0" | "false" | "off" => Ok(false),
        _ => Err(format!("bad value for -{k}: {v:?} (use 1 or 0)")),
    }
}

/// the command line, or the message and exit code 2
fn parse(args: &[String]) -> Cfg {
    match try_parse(args) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    }
}

fn try_parse(args: &[String]) -> Result<Cfg, String> {
    let mut c = Cfg {
        listen: String::new(),
        connect: String::new(),
        listen_ws: String::new(),
        connect_ws: String::new(),
        transport: String::new(),
        probe_s: 60,
        behind_proxy: false,
        cap_rule: 4,
        lanes_udp: usize::MAX,
        lane_cap: true,
        codel_interval_auto: true, // 0.1.2-qtarget2: default on (guard 329/330)
        cap_qfloor_ms: 5.0,
        gather_us: 1000,
        lane_gro: true,
        lane_reorder_adapt: false,
        lane_tail_repair: true,
        lane_slid_repair: true,
        lane_probe_run: 512,
        lane_gso: true,
        lane_pace: false,
        listen_udp: String::new(),
        connect_udp: String::new(),
        listen_wss: String::new(),
        connect_wss: String::new(),
        tls_cert: None,
        tls_key: None,
        tls_pin: None,
        tls_ca: None,
        tls_client: None,
        forward: String::new(),
        lanes: 4,
        udp_gso: true,
        metrics: None,
        key_file: None,
        server_key: None,
        peers: None,
        ident: None,
        server_pub: None,
        device_forward: None,
        listen_chans: Vec::new(),
        cc: "bbr".into(),
        lowat: 65536,
        sndbuf: 0,
        rcvbuf: 0,
        udpbuf: 1 << 20,
        queue: 256,
        wait: Duration::from_millis(500),
        stats: Duration::from_secs(10),
        fast: 150,
        hedge: true,
        batch: 32,
        kill0: 0,
        testdrop: 0,
        intake: Duration::from_millis(5),
        queue_ms: Duration::from_millis(25),
        lowat_ms: Duration::from_millis(4),
        udpbuf_ms: Duration::ZERO,
        udp_wait_auto: false,
        rtt_auto: true,
        wait_set: false,
        intake_set: false,
        lane_redial_wait: true,
        lane_redial_floor: true,
        weight: 16,
        hold: 0,
        redial: true,
        lane_rest: true,
        lossless: true,
        kill_rst: false,
        epoch: true,
        seq_start: 0,
        rate_auto: None,
        loss_target: 0.5,
        rate: 0,
        pacing: 0,
        user_timeout: 5000,
        session_idle: Duration::from_secs(86_400),
    };
    let mut i = 0;
    let mut udp_set = false;
    while i < args.len() {
        let k = args[i].trim_start_matches('-').to_string();
        if !FLAGS.iter().any(|f| f.0 == k) {
            return Err(format!(
                "unknown flag -{k} (udp2nlane client --help lists the flags)"
            ));
        }
        let Some(v) = args.get(i + 1).cloned() else {
            return Err(format!("-{k} needs a value"));
        };
        if v.starts_with('-') {
            return Err(format!(
                "-{k} needs a value (got {v:?}: every flag takes a value)"
            ));
        }
        match k.as_str() {
            "listen" => c.listen = v,
            "connect" => c.connect = v,
            "listen-ws" => c.listen_ws = v,
            "transport" => c.transport = v,
            "probe-s" => c.probe_s = num::<u64>(&k, &v)?.max(1),
            "behind-proxy" => c.behind_proxy = flag_bool(&k, &v)?,
            "lane-gso" => c.lane_gso = flag_bool(&k, &v)?,
            "lane-pace" => c.lane_pace = flag_bool(&k, &v)?,
            "lane-tail-repair" => c.lane_tail_repair = flag_bool(&k, &v)?,
            "lane-slid-repair" => c.lane_slid_repair = flag_bool(&k, &v)?,
            "lane-probe-run" => {
                c.lane_probe_run = num(&k, &v)?;
                if c.lane_probe_run < 2 {
                    return Err(format!(
                        "-lane-probe-run: at least 2 (got {})",
                        c.lane_probe_run
                    ));
                }
            }
            "lane-reorder-adapt" => c.lane_reorder_adapt = flag_bool(&k, &v)?,
            "cap-qfloor-ms" => c.cap_qfloor_ms = num(&k, &v)?,
            "codel-interval-auto" => c.codel_interval_auto = flag_bool(&k, &v)?,
            "cap-rule" => c.cap_rule = num(&k, &v)?,
            "lanes-udp" => c.lanes_udp = num(&k, &v)?,
            "lane-cap" => c.lane_cap = flag_bool(&k, &v)?,
            "lane-gather-us" => c.gather_us = num(&k, &v)?,
            "lane-gro" => c.lane_gro = flag_bool(&k, &v)?,
            "listen-udp" => c.listen_udp = v,
            "connect-udp" => c.connect_udp = v,
            "listen-wss" => c.listen_wss = v,
            "connect-wss" => c.connect_wss = v,
            "tls-cert" => c.tls_cert = Some(v),
            "tls-key" => c.tls_key = Some(v),
            "tls-pin" => c.tls_pin = Some(v),
            "tls-ca" => c.tls_ca = Some(v),
            "connect-ws" => c.connect_ws = v,
            "forward" => c.forward = v,
            "lanes" => c.lanes = num(&k, &v)?,
            "udp-gso" => c.udp_gso = flag_bool(&k, &v)?,
            "metrics" => c.metrics = Some(v),
            "threads" => {
                // read before the runtime starts (main, thread_arg); checked here
                if num::<usize>(&k, &v)? == 0 {
                    return Err("bad value for -threads: \"0\" (N >= 1)".into());
                }
            }
            "device-forward" => c.device_forward = Some(v),
            "key-file" => c.key_file = Some(v),
            "server-key" => c.server_key = Some(v),
            "peers" => c.peers = Some(v),
            "listen-chan" => {
                let p: Vec<&str> = v.split(':').collect();
                let parsed = match p.as_slice() {
                    [k, port] => k
                        .parse::<u8>()
                        .ok()
                        .zip(port.parse::<u16>().ok())
                        .map(|(k, port)| (k, port, None)),
                    [k, port, host, wg] => k
                        .parse::<u8>()
                        .ok()
                        .zip(port.parse::<u16>().ok())
                        .zip(format!("{host}:{wg}").parse::<SocketAddr>().ok())
                        .map(|((k, port), a)| (k, port, Some(a))),
                    _ => None,
                };
                match parsed {
                    Some((k, port, a)) if k != 0 => c.listen_chans.push((k, port, a)),
                    _ => {
                        return Err(
                            "-listen-chan K:PORT[:HOST:WGPORT] (K = 1..255, HOST an IP address)"
                                .into(),
                        );
                    }
                }
            }
            "cc" => c.cc = v,
            "lowat" => c.lowat = num(&k, &v)?,
            "sndbuf" => c.sndbuf = num(&k, &v)?,
            "rcvbuf" => c.rcvbuf = num(&k, &v)?,
            "udpbuf" => {
                c.udpbuf = num(&k, &v)?;
                udp_set = true;
            }
            "queue" => c.queue = num(&k, &v)?,
            "wait" => {
                c.wait = dur(&k, &v)?;
                c.wait_set = true;
            }
            "queue-ms" => c.queue_ms = dur(&k, &v)?,
            "lowat-ms" => c.lowat_ms = dur(&k, &v)?,
            "udpbuf-ms" => c.udpbuf_ms = dur(&k, &v)?,
            "lane-weight" => c.weight = num(&k, &v)?,
            "hold" => c.hold = num(&k, &v)?,
            "rtt-auto" => c.rtt_auto = flag_bool(&k, &v)?,
            "udp-wait-auto" => c.udp_wait_auto = flag_bool(&k, &v)?,
            "stats" => c.stats = dur(&k, &v)?,
            "fast" => c.fast = num(&k, &v)?,
            "hedge" => c.hedge = flag_bool(&k, &v)?,
            "test-drop-every" => c.testdrop = num(&k, &v)?,
            "pacing-total" => c.pacing = num(&k, &v)?,
            "intake-delay" => {
                c.intake = dur(&k, &v)?;
                c.intake_set = true;
            }
            "lane-redial-wait" => c.lane_redial_wait = flag_bool(&k, &v)?,
            "lane-redial-floor" => c.lane_redial_floor = flag_bool(&k, &v)?,
            "rate-auto" => {
                let p: Vec<u64> = v.split(':').filter_map(|x| x.parse().ok()).collect();
                if p.len() == 2 && p[0] > 0 && p[1] >= p[0] {
                    c.rate_auto = Some((p[0], p[1]));
                    c.rate = p[1];
                } else {
                    return Err("-rate-auto MIN:MAX in Mbit".into());
                }
            }
            "loss-target" => c.loss_target = num(&k, &v)?,
            "lane-redial" => c.redial = flag_bool(&k, &v)?,
            "lane-rest" => c.lane_rest = flag_bool(&k, &v)?,
            "lossless" => c.lossless = flag_bool(&k, &v)?,
            "test-kill-rst" => c.kill_rst = flag_bool(&k, &v)?,
            "epoch" => {
                flag_bool(&k, &v)?; // always on since U2N4; the value is checked and ignored
            }
            "test-seq-start" => c.seq_start = num(&k, &v)?,
            "rate-total" => c.rate = num(&k, &v)?,
            "user-timeout" => c.user_timeout = num(&k, &v)?,
            "session-idle" => c.session_idle = Duration::from_secs(num(&k, &v)?),
            "kill-lane0-after" => c.kill0 = num(&k, &v)?,
            "batch" => c.batch = num::<usize>(&k, &v)?.clamp(1, 64),
            _ => return Err(format!("unknown flag -{k}")),
        }
        i += 2;
    }
    if !c.intake.is_zero() && !udp_set {
        c.udpbuf = 4 << 20; // the kernel buffer no longer holds a standing queue
    }
    if std::env::var_os("U2N_TEST_UDP").is_some()
        && c.connect_udp.is_empty()
        && !c.connect.is_empty()
    {
        c.connect_udp = std::mem::take(&mut c.connect); // test hook (tests/netns/faults.sh over UDP lanes): -connect HOST:PORT is a UDP lane address
    }
    if std::env::var_os("U2N_TEST_WS").is_some() && c.connect_ws.is_empty() && !c.connect.is_empty()
    {
        c.connect_ws = std::mem::take(&mut c.connect); // test hook, see run_server
    }
    if !c.intake_set && c.connect_udp.is_empty() && c.listen_udp.is_empty() {
        c.intake = Duration::from_millis(2); // TCP / WebSocket lanes: 2 ms (real-line 12-round read, 0.0.58: p50 -2.7 ms, goodput -0.7 %); UDP lanes keep 5 ms (stall seconds at 2 ms)
    }
    if c.behind_proxy {
        // the lane socket ends at a reverse proxy: everything that reads or steers the path through it is off; the bucket (-rate-total) and the intake queue act before the proxy.
        // Re-dial on the loss of a lane, epoch, lossless replay and the reorder buffer stay.
        c.redial = false;
        c.lane_rest = false;
        c.weight = 0;
        c.rtt_auto = false;
        c.lowat_ms = Duration::ZERO;
        c.queue_ms = Duration::ZERO;
        c.rate_auto = None;
        c.pacing = 0;
    }
    Ok(c)
}

/// base64 seed of an Ed25519 private key, one line (`udp2nlane genkey`)
fn load_signing(path: &str) -> Result<SigningKey, String> {
    let t = std::fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    let b = B64
        .decode(t.trim())
        .map_err(|e| format!("{path}: not base64: {e}"))?;
    let seed: [u8; 32] = b
        .try_into()
        .map_err(|_| format!("{path}: a private key is 32 bytes"))?;
    Ok(SigningKey::from_bytes(&seed))
}

fn parse_pub(s: &str) -> Result<PubKey, String> {
    let b = B64
        .decode(s.trim())
        .map_err(|e| format!("public key {s}: not base64: {e}"))?;
    let k: PubKey = b
        .try_into()
        .map_err(|_| format!("public key {s}: 32 bytes expected"))?;
    VerifyingKey::from_bytes(&k).map_err(|e| format!("public key {s}: {e}"))?;
    Ok(k)
}

fn pub_b64(k: &PubKey) -> String {
    B64.encode(k)
}

/// what the client signs: it binds the server's fresh challenge, who the client is, which lane of which session, and its own nonce
fn hs_msg_client(
    challenge: &[u8; 32],
    pk: &PubKey,
    sid: &[u8; 8],
    idx: u8,
    n: u8,
    cnonce: &[u8; 16],
    ext: &[u8],
) -> Vec<u8> {
    let mut m = Vec::with_capacity(5 + 32 + 32 + 8 + 2 + 16 + ext.len());
    m.extend_from_slice(b"U2N4c");
    m.extend_from_slice(challenge);
    m.extend_from_slice(pk);
    m.extend_from_slice(sid);
    m.extend_from_slice(&[idx, n]);
    m.extend_from_slice(cnonce);
    m.extend_from_slice(ext); // the UDP lane binds its ephemeral X25519 public key here; the TCP lanes pass nothing
    m
}

/// what the server signs: the whole transcript plus its epoch, so the client knows it is talking to the holder of the server key it was given
fn hs_msg_server(
    challenge: &[u8; 32],
    cnonce: &[u8; 16],
    pk: &PubKey,
    sid: &[u8; 8],
    idx: u8,
    n: u8,
    epoch: u64,
    ext: &[u8],
) -> Vec<u8> {
    let mut m = Vec::with_capacity(5 + 32 + 16 + 32 + 8 + 2 + 8 + ext.len());
    m.extend_from_slice(b"U2N4s");
    m.extend_from_slice(challenge);
    m.extend_from_slice(cnonce);
    m.extend_from_slice(pk);
    m.extend_from_slice(sid);
    m.extend_from_slice(&[idx, n]);
    m.extend_from_slice(&epoch.to_le_bytes());
    m.extend_from_slice(ext); // UDP lane: both ephemeral public keys
    m
}

fn setsockopt_int(fd: i32, level: i32, name: i32, val: i32) {
    unsafe {
        libc::setsockopt(
            fd,
            level,
            name,
            &val as *const i32 as *const libc::c_void,
            4,
        );
    }
}

/// cap the pacing rate of one lane socket: total Mbit/s divided by the number of lanes (BBR honours SO_MAX_PACING_RATE)
fn set_pacing(cfg: &Cfg, fd: i32, lanes: usize) {
    if cfg.pacing > 0 && lanes > 0 && !cfg.behind_proxy {
        let per = (cfg.pacing * 125_000 / lanes as u64).min(u32::MAX as u64) as u32; // bytes per second
        unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                47,
                &per as *const u32 as *const libc::c_void,
                4,
            ); // SO_MAX_PACING_RATE
        }
    }
}

fn tune_fd(cfg: &Cfg, fd: i32) {
    if cfg.lowat > 0 && !cfg.behind_proxy {
        setsockopt_int(fd, libc::IPPROTO_TCP, 25, cfg.lowat); // TCP_NOTSENT_LOWAT
    }
    if !cfg.cc.is_empty() && !cfg.behind_proxy {
        let r = unsafe {
            libc::setsockopt(
                fd,
                libc::IPPROTO_TCP,
                13,
                cfg.cc.as_ptr() as *const libc::c_void,
                cfg.cc.len() as u32,
            )
        }; // TCP_CONGESTION
        if r != 0 && !CC_WARNED.swap(true, Relaxed) {
            // not silent, and not a stop: an unprivileged process on a stock kernel may only choose reno or cubic; the lanes run on the system default (-cc "" says so on purpose)
            eprintln!("warning: cannot set congestion control {:?}: {}; the TCP lanes use the system default (-cc \"\" silences this)", cfg.cc, std::io::Error::last_os_error());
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
    room: Arc<Notify>, // notified when queue space was freed or a lane came up
    killed: AtomicBool,
    alive: AtomicBool,
    ntx: mpsc::UnboundedSender<Vec<u8>>, // normal frames
    ftx: mpsc::UnboundedSender<Vec<u8>>, // fast-path frames (served first)
    rxs: TMutex<(
        mpsc::UnboundedReceiver<Vec<u8>>,
        mpsc::UnboundedReceiver<Vec<u8>>,
    )>, // held by the lane's current writer
    qlen: AtomicUsize, // frames queued or being written (counted until the kernel has accepted them)
    pending: Mutex<Vec<Vec<u8>>>, // the batch the writer is putting into the socket (re-queued if the lane dies)
    kick: Notify,
    gen: AtomicU64,
    fd: AtomicI32,
    cw4_since: AtomicI64, // start of the current episode with snd_cwnd <= 4 and data outstanding (0 = none): BBR ProbeRTT looks like this
    cw4_episodes: AtomicU64,
    cw4_longest_ns: AtomicU64,
    loss_entries: AtomicU64,  // entries into TCP Loss state (RTO)
    recov_entries: AtomicU64, // entries into TCP Recovery state (fast recovery)
    ca_prev: AtomicU8,
    cap: AtomicUsize, // queue limit in frames (dynamic with -queue-ms)
    last_retrans: AtomicU32,
    rtt_us: AtomicU32,
    tx_pk: AtomicU64,
    wr: AtomicU64, // diagnostics: write calls and bytes written to this lane's socket
    wb: AtomicU64,
    ring: Mutex<VecDeque<(u64, Vec<u8>)>>, // lossless: (cumulative end offset on this connection, frame) for written data frames not yet acknowledged
    woff: AtomicU64,
    cc_min: AtomicU32, // last bbr_min_rtt seen (us); a change = the lane's 10 s timer restarted
    stamp: AtomicI64,  // time of that restart (0 = unknown)
    resting: AtomicBool,
    rest_due: AtomicI64, // the min-RTT stamp when the rest began (the live stamp moves while the lane drains)
    rest_t0: AtomicI64,
    rest_rel: AtomicI64, // time of the last release, 0 = already judged
    rest_ep: AtomicU64,  // collapse episodes at release
    lport: AtomicU64,    // local TCP port of the current connection
    d_ua: AtomicU64,
    d_ca: AtomicU64,
    d_ns: AtomicU64, // tcp_info snapshots: unacked packets, congestion-avoidance state, unsent bytes
    d_bspur: AtomicU64, // UDP lane: bytes of retransmits whose original was acked afterwards (spurious): the re-dial share counts d_bretx - d_bspur
    d_bsent: AtomicU64,
    d_bretx: AtomicU64, // tcp_info bytes_sent / bytes_retrans (cumulative per socket)
    d_back: AtomicU64,  // tcp_info bytes_acked (law 4 goodput)
    d_busy: AtomicU64,
    d_rwnd: AtomicU64,
    d_sndl: AtomicU64,
    d_dr: AtomicU64,
    d_pr: AtomicU64,
    d_cw: AtomicU64, // tcp_info snapshots: busy / rwnd-limited / sndbuf-limited ms, delivery and pacing rate (B/s), cwnd
    rx_pk: AtomicU64,
    reconnects: AtomicU64,
    ustate: Mutex<Option<Arc<ulane::UState>>>, // UDP lane: the state of the current connection (metrics)
    wsx: AtomicU64, // bytes the ws/wss framing added to what the writer wrote (message headers, masks, pings, pongs), this connection
    transport: AtomicU8, // 0 tcp, 1 ws, 2 wss: the transport of the lane's current connection
    dr_ewma: AtomicU64, // smoothed tcpi_delivery_rate (bytes/s): the lane's real share, which -queue-ms / -lowat-ms size against
    fdrop: AtomicU64,   // fast-path frames dropped because the lane's queue was far over its limit
    parked_until: AtomicI64, // re-dial rule: after 3 re-dials within 5 min without cure the lane is parked (no more re-dials) until this mono_ns() (10 min)
    rtt_min_slot: AtomicU32, // minimum raw ack rtt (us) in the current 5 s slot (the cap rule's floor)
    cap_kbit: AtomicU64,     // UDP lane send-rate cap (kbit/s), moved by lane_cap_loop
    probe_min: AtomicU32, // min raw ack rtt (us) since the last reset by the drain probe (cap rule 4 floor)
    probe_max: AtomicU32, // capfix2: max raw ack rtt (us) since the same reset (the drain's measuring window)
    cap_drain_spread_us: AtomicU64, // capfix2: max - min raw rtt in the last drain's measuring window
    cap_drains_settled: AtomicU64, // capfix2: drains whose spread stayed within 2 x jitter + 1 ms (the path held still)
    cap_floor_us: AtomicU64,
    cap_cand_us: AtomicU64, // cap rule 4: the floor in use and the last drain-probe candidate
    cap_slot_us: [AtomicU64; 12], // cap rule 4: the minimum raw ack rtt of each of the twelve 5 s slots, in us (0 = no sample yet); exported to read the floor's inputs
    cap_slot_i: AtomicU64,        // the slot being filled
    rtt_raw: AtomicU32,           // latest raw ack rtt (us), for the cap rule's jitter estimate
    cap_q_us: AtomicU64,
    cap_jit_us: AtomicU64,
    cap_thr_us: AtomicU64,
    cap_bw_kbit: AtomicU64,    // cap rule 4 signals, for metrics and the trace
    cap_loss_milli: AtomicU64, // the loss share (% x 1000) the cap's growth test reads: the last 1 MB judgement, however old (metrics only)
    rcvbuf: AtomicU64, // SO_RCVBUF of the lane's own UDP socket as the kernel reports it (client UDP lanes; 0 = none; metrics only)
    cap_grow_lim: AtomicBool, // the lane counted as limited (its own signal, the growth gate) in its last window (metrics only)
    cap_lane_cuts: [AtomicU64; 3], // 0.1.2-obs A1: this lane's cap cuts by kind (0 delay, 1 loss, 2 shared), metrics only
    cap_lane_restores: AtomicU64,  // A1: effect checks that gave this lane its pre-cut cap back
    cap_wander_us: AtomicU64, // 0.1.3 lab bit 262144 (c1'): the path's slow RTT swing A in use (after decay)
    cap_wander_n: AtomicU64, // c1': path samples taken (windows not queue-limited by us, or right after an ineffective cut)
    cap_muted: AtomicBool, // A1: delay cuts are muted for this lane (copied from the cap loop each tick)
    cap_floor_hits: AtomicU64, // A1: cuts that the floor clamped
    cap_at_floor: AtomicBool, // A1: the cap is within 1 % of its floor
    remote: Mutex<Option<SocketAddr>>, // A1: the far end of the lane's current connection (set on connect)
    dialing: AtomicBool, // A2: the client's dial loop is between a dial and its result
    ufd: AtomicI32, // A2: the lane's own UDP socket (client UDP lanes; -1 = none or shared): socket_drops_total
    cap_w: AtomicUsize, // pick() weight x256 from the caps (0 = rule off, neutral)
    cap_allow: AtomicU64, // bytes the lane may take per 10 ms tick (0 = no cap)
    cap_base: AtomicU64, // d_bsent at the start of the tick
    penalty: AtomicUsize, // -lane-weight: extra queue-depth score for a degrading lane
    lowat_cur: AtomicU64, // last TCP_NOTSENT_LOWAT applied by -lowat-ms
}

impl Lane {
    fn new(idx: usize, fpool: FramePool, room: Arc<Notify>) -> Lane {
        let (ntx, nrx) = mpsc::unbounded_channel();
        let (ftx, frx) = mpsc::unbounded_channel();
        Lane {
            idx,
            fpool,
            room,
            killed: AtomicBool::new(false),
            alive: AtomicBool::new(false),
            ntx,
            ftx,
            rxs: TMutex::new((nrx, frx)),
            qlen: AtomicUsize::new(0),
            pending: Mutex::new(Vec::new()),
            kick: Notify::new(),
            gen: AtomicU64::new(0),
            fd: AtomicI32::new(-1),
            cw4_since: AtomicI64::new(0),
            cw4_episodes: AtomicU64::new(0),
            cw4_longest_ns: AtomicU64::new(0),
            loss_entries: AtomicU64::new(0),
            recov_entries: AtomicU64::new(0),
            ca_prev: AtomicU8::new(0),
            cap: AtomicUsize::new(16),
            last_retrans: AtomicU32::new(0),
            rtt_us: AtomicU32::new(0),
            tx_pk: AtomicU64::new(0),
            wr: AtomicU64::new(0),
            wb: AtomicU64::new(0),
            ring: Mutex::new(VecDeque::new()),
            woff: AtomicU64::new(0),
            cc_min: AtomicU32::new(0),
            stamp: AtomicI64::new(0),
            resting: AtomicBool::new(false),
            rest_due: AtomicI64::new(0),
            rest_t0: AtomicI64::new(0),
            rest_rel: AtomicI64::new(0),
            rest_ep: AtomicU64::new(0),
            lport: AtomicU64::new(0),
            d_ua: AtomicU64::new(0),
            d_ca: AtomicU64::new(0),
            d_ns: AtomicU64::new(0),
            d_bsent: AtomicU64::new(0),
            d_bretx: AtomicU64::new(0),
            d_bspur: AtomicU64::new(0),
            d_back: AtomicU64::new(0),
            d_busy: AtomicU64::new(0),
            d_rwnd: AtomicU64::new(0),
            d_sndl: AtomicU64::new(0),
            d_dr: AtomicU64::new(0),
            d_pr: AtomicU64::new(0),
            d_cw: AtomicU64::new(0),
            rx_pk: AtomicU64::new(0),
            reconnects: AtomicU64::new(0),
            transport: AtomicU8::new(0),
            wsx: AtomicU64::new(0),
            ustate: Mutex::new(None),
            dr_ewma: AtomicU64::new(0),
            fdrop: AtomicU64::new(0),
            parked_until: AtomicI64::new(0),
            rtt_min_slot: AtomicU32::new(u32::MAX),
            cap_kbit: AtomicU64::new(0),
            rtt_raw: AtomicU32::new(0),
            probe_min: AtomicU32::new(u32::MAX),
            probe_max: AtomicU32::new(0),
            cap_drain_spread_us: AtomicU64::new(0),
            cap_drains_settled: AtomicU64::new(0),
            cap_floor_us: AtomicU64::new(0),
            cap_cand_us: AtomicU64::new(0),
            cap_slot_us: std::array::from_fn(|_| AtomicU64::new(0)),
            cap_slot_i: AtomicU64::new(0),
            cap_q_us: AtomicU64::new(0),
            cap_jit_us: AtomicU64::new(0),
            cap_thr_us: AtomicU64::new(0),
            cap_bw_kbit: AtomicU64::new(0),
            cap_loss_milli: AtomicU64::new(0),
            cap_grow_lim: AtomicBool::new(false),
            cap_lane_cuts: Default::default(),
            cap_lane_restores: AtomicU64::new(0),
            cap_wander_us: AtomicU64::new(0),
            cap_wander_n: AtomicU64::new(0),
            cap_muted: AtomicBool::new(false),
            cap_floor_hits: AtomicU64::new(0),
            cap_at_floor: AtomicBool::new(false),
            remote: Mutex::new(None),
            dialing: AtomicBool::new(false),
            ufd: AtomicI32::new(-1),
            rcvbuf: AtomicU64::new(0),
            cap_w: AtomicUsize::new(0),
            cap_allow: AtomicU64::new(0),
            cap_base: AtomicU64::new(0),
            penalty: AtomicUsize::new(0),
            lowat_cur: AtomicU64::new(0),
        }
    }
}

/// the -rate-auto law (kbit/s in, kbit/s out): share = retransmitted bytes in % of sent bytes over the last second
/// `clean_run` = consecutive clean steps so far: up to 9 the climb is 2% of MAX per step, from 10 it is 5%
fn auto_next(
    cur: u64,
    share: f64,
    target: f64,
    binding: f64,
    min: u64,
    max: u64,
    clean_run: u32,
) -> u64 {
    let next = if share > 2.0 * target {
        (cur as f64 * 0.85) as u64
    } else if share > target {
        (cur as f64 * 0.97) as u64
    } else if share < target / 2.0 && binding > 0.2 {
        cur + max * if clean_run >= 10 { 50 } else { 20 }
    } else {
        cur
    };
    next.clamp(min * 1000, max * 1000)
}

/// lab bit mask of the lane cap switches (U2N_CAPX), default 464 = 16+64+128+256; bits and results: .agent/kb/CAPX.md
fn capx() -> u32 {
    std::env::var("U2N_CAPX")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(464)
}

/// -lane-weight, 0.1.1-weightfix: a UDP lane gets no penalty while the session's lane cap is on (every live lane UDP, the cap rule running). The cap already reacts to
/// that lane's loss and delay and the repair resends its loss; the penalty on top starved such lanes for up to 18 s after a retransmit burst (lab job 276:
/// starved lane-seconds 35-59 % with it, 0-0.3 % without, ping p95 185-194 against 120-155 ms). TCP and WebSocket lanes, and UDP lanes in a session without
/// the cap (mixed transports, -lane-cap 0), keep the rule. `keep_udp` is lab bit 32768 (the 0.1.1 behaviour).
fn weight_exempt(udp: bool, cap_on: bool, keep_udp: bool) -> bool {
    udp && cap_on && !keep_udp
}

/// -lane-weight K: the penalty (in queued frames) for a lane whose retransmitted share `share` (%) is above 0.3 % with at least MIN_RETX_BYTES retransmitted:
/// K x (share - median of the others) / max(median, 0.1), the ratio capped at 20
fn weight_penalty(share: Option<f64>, retxb: u64, others: &[f64], k: usize) -> usize {
    match share {
        Some(sh) if sh > 0.3 && retxb >= MIN_RETX_BYTES => {
            let mut o = others.to_vec();
            o.sort_by(|a, b| a.partial_cmp(b).unwrap());
            let med = if o.is_empty() { 0.0 } else { o[o.len() / 2] };
            (((sh - med).max(0.0) / med.max(0.1)).min(20.0) * k as f64) as usize
        }
        _ => 0,
    }
}

/// one estimator for -lane-redial and -lane-weight: a lane's retransmitted share (%) and retransmitted bytes over a window of 1-second samples of
/// (bytes_retrans, bytes_sent). The window is 3 s, stretched (up to 15 s) until at least 2 MB were sent, so a low rate still gives a meaningful share;
/// None while that is not reached; a restarted connection clears the history. Callers also require MIN_RETX_BYTES retransmitted (30 segments) before they
/// call a lane weak.
const MIN_RETX_BYTES: u64 = 43_400;
fn window_share(hist: &mut VecDeque<(u64, u64)>, cur: (u64, u64)) -> Option<(f64, u64)> {
    if let Some(&(_, sb)) = hist.back() {
        if cur.1 < sb {
            hist.clear();
        }
    }
    hist.push_back(cur);
    while hist.len() > 16 {
        hist.pop_front();
    }
    for span in 3..hist.len() {
        let (r0, s0) = hist[hist.len() - 1 - span];
        let (ds, dr) = (cur.1.saturating_sub(s0), cur.0.saturating_sub(r0));
        if ds >= 2_000_000 {
            return Some((dr as f64 / ds as f64 * 100.0, dr));
        }
    }
    None
}

// ------------------------------------------------------------------ CoDel (RFC 8289), one decision per dequeued packet
/// 0.1.2-obs A3: a peak over the last 5-10 s, in two slots. Writers `note` a value (one Relaxed fetch_max); every 5 s one task `roll`s
/// (the current slot becomes the previous one); readers `get` the larger of the two, so a peak is shown for at least 5 s and at most 10 s.
#[derive(Default)]
pub(crate) struct PeakWin {
    cur: AtomicU64,
    prev: AtomicU64,
}

impl PeakWin {
    #[inline]
    pub(crate) fn note(&self, v: u64) {
        self.cur.fetch_max(v, Relaxed);
    }
    /// start a new slot; returns the peak of the slot that ended
    pub(crate) fn roll(&self) -> u64 {
        let p = self.cur.swap(0, Relaxed);
        self.prev.store(p, Relaxed);
        p
    }
    pub(crate) fn get(&self) -> u64 {
        self.cur.load(Relaxed).max(self.prev.load(Relaxed))
    }
}

struct Codel {
    target: i64,
    interval: i64,
    first_above: i64, // 0 = sojourn below target
    drop_next: i64,
    count: u32,
    lastcount: u32,
    dropping: bool,
}

impl Codel {
    fn new(target_ns: i64) -> Codel {
        Codel {
            target: target_ns,
            interval: 100_000_000,
            first_above: 0,
            drop_next: 0,
            count: 0,
            lastcount: 0,
            dropping: false,
        }
    }
    fn law(&self, t: i64, count: u32) -> i64 {
        t + (self.interval as f64 / (count.max(1) as f64).sqrt()) as i64
    }
    /// true = drop the packet just dequeued
    fn drop_head(&mut self, now: i64, sojourn: i64, queue_empty: bool) -> bool {
        let ok = if sojourn < self.target || queue_empty {
            self.first_above = 0;
            false
        } else if self.first_above == 0 {
            self.first_above = now + self.interval;
            false
        } else {
            now >= self.first_above
        };
        if self.dropping {
            if !ok {
                self.dropping = false;
                false
            } else if now >= self.drop_next {
                self.count += 1;
                self.drop_next = self.law(self.drop_next, self.count);
                true
            } else {
                false
            }
        } else if ok
            && (now - self.drop_next < self.interval || now - self.first_above >= self.interval)
        {
            self.dropping = true;
            let delta = self.count.saturating_sub(self.lastcount);
            self.count = if delta > 1 && now - self.drop_next < 16 * self.interval {
                delta
            } else {
                1
            };
            self.lastcount = self.count;
            self.drop_next = self.law(now, self.count);
            true
        } else {
            false
        }
    }
}

// ------------------------------------------------------------------ session
enum Msg {
    Data(u32, Vec<u8>),
    Skip(u32), // the sender gave up on this sequence number (aged, attempts used): do not wait for it
    Reset, // the peer's session is a new one (epoch changed): restart at the first sequence number with empty slots
}

struct Reorder {
    skipped_ranges: VecDeque<(u32, u32, Instant)>, // recent skipped sequence ranges with the time of the skip (to tell a late arrival from a frame that never came)
    dead: std::collections::HashSet<u32>, // sequence numbers the sender announced as given up, ahead of `next`
    next: u32,
    started: bool,
    slots: Vec<Option<Vec<u8>>>,
    held: usize,
    oldest: Instant,
    at: Vec<Instant>,           // arrival time per slot
    ext_until: Option<Instant>, // -lane-redial-wait: a gap whose oldest held frame arrived before this instant waits twice as long
    pool: Vec<Vec<u8>>, // recycled payload buffers (no allocation per received packet in steady state)
}

type FramePool = Arc<Mutex<Vec<Vec<u8>>>>; // recycled send frames, shared by the sender and the lane writers

struct Session {
    cfg: Cfg,
    lanes: Vec<Arc<Lane>>,
    fpool: FramePool,
    parked_total: AtomicU64, // lanes parked by the re-dial rule (3 re-dials within 5 min without cure)
    cap_on: AtomicBool,      // the UDP lane caps are in force (the bucket is the sum of the caps)
    cap_cuts_loss: AtomicU64, // ... of which because the loss share exceeded 2 %
    cap_cuts_delay: AtomicU64, // ... of which because of the queueing delay
    cap_cuts: AtomicU64,     // lane cap cuts (loss > 2 % or queueing delay)
    cap_grows: AtomicU64,
    cap_shared: AtomicU64, // cap rule 4: session cuts because every lane showed the same queue (a shared bottleneck)
    cap_restores: AtomicU64, // cap rule 4 (bit 128): effect checks that gave the pre-cut caps back (the cut did not lower the delay)
    cap_drains: AtomicU64, // cap rule 4: drain probes run (bucket at half the delivered rate for 2 x queue + 2 x srtt)
    cap_drain_us: AtomicU64, // capfix2: total planned drain-probe time (us)
    cap_drains_budget_skip: AtomicU64, // capfix2 (bit 2097152): drains held back by the 5 % time budget
    cap_lossonly: AtomicBool, // 0.1.2-obs A1: the cap is in loss-only mode (delay cuts and floor probes off), copied from the cap loop
    cap_lossonly_entries: AtomicU64, // capfix2: loss-only entries (a spell between two scrapes shows here, not in the gauge)
    cap_lossonly_us: AtomicU64,      // capfix2: time spent in loss-only mode (us)
    fb: std::sync::OnceLock<Arc<Fb>>, // A2: a client session's transport fallback state (none on a server)
    late_skip: [AtomicU64; 5], // frames that arrived after their gap was skipped, by delay since the skip: < 100 ms, < 250 ms, < 500 ms, >= 500 ms, not found in the recent ranges
    skip_applied: AtomicU64, // sequence numbers skipped at once because the sender announced them as given up
    lane_end_n: AtomicU64, // lanes that ended (bumped in requeue when -lane-redial-wait is on): the reorder task extends the wait once per change
    lane_end_wake: Notify, // wakes the reorder task when a lane ended while it has no tick running (nothing held)
    skip_sent: AtomicU64,  // sequence numbers announced to the peer
    retx_meta: Mutex<HashMap<u32, (i64, u8)>>, // UDP lane repair: session seq -> (first send time ns, attempts) of frames that were retransmitted
    room: Arc<Notify>,
    hold_hist: Vec<AtomicU64>, // delivered packets that waited in the reorder buffer, by wait: <1,<2,<5,<10,<20,<50,<100,<200,<500 ms, >=500 ms
    hold_max_ns: AtomicU64,
    overflow_skips: AtomicU64,
    bucket: Mutex<(f64, Instant)>, // token bucket: bytes available (negative = reserved by waiting senders), last refill
    bucket_blocked_ns: AtomicU64,
    first_tx: AtomicI64, // time of the first datagram (origin of the cwnd4 trace times)
    epoch_mine: u64,     // server: random per session object (0 = epoch mode off)
    epoch_seen: AtomicU64, // client: the epoch of the server session we are talking to (0 = none yet)
    reset_gen: AtomicU64,  // bumped on every reset: writers drop what they hold
    resets: AtomicU64,
    rate_kbit: AtomicU64, // current bucket rate (-rate-auto moves it), kbit/s
    ra_min: AtomicU64,
    ra_max: AtomicU64,
    ra_changes: AtomicU64,
    redials: AtomicU64,
    rests: AtomicU64,
    rest_ok: AtomicU64,
    rest_bad: AtomicU64,
    rest_ms: AtomicU64,
    iq: Mutex<VecDeque<(i64, Vec<u8>, u8)>>, // intake queue: (arrival ns, datagram, channel)
    iq_bytes: AtomicUsize,
    iq_wake: Notify,
    iq_codel: AtomicU64,
    iq_cap: AtomicU64,
    iq_peak: PeakWin, // 0.1.2-obs A3: peak intake bytes over the last 5-10 s (rolled every 5 s by poll_lanes)
    iq_peak_all: AtomicUsize, // the all-time peak (the meaning iq_peak had up to 0.1.2)
    iq_sojourn_max: PeakWin, // A3: longest intake sojourn (ns) over the last 5-10 s
    iq_hist: Vec<AtomicU64>,
    oversize: AtomicU64,
    tasks: Mutex<Vec<tokio::task::AbortHandle>>, // background tasks of the session, aborted when the server removes it
    wg_in: AtomicU64, // datagrams taken from the local WireGuard socket (with delivered: per-packet CPU from the tool's own metrics)
    late_dropped: AtomicU64,
    dup_dropped: AtomicU64,
    udp: Arc<UdpSocket>,
    connected: bool,
    peer: Mutex<Option<SocketAddr>>,
    seq: AtomicU32,
    rr: AtomicUsize,
    wait_ns: AtomicU64,
    relay: std::sync::OnceLock<Arc<Relay>>, // server in relay mode
    chan_socks: Mutex<HashMap<u8, Arc<ChanSock>>>, // client: the local ports of -listen-chan
    dyn_socks: Mutex<HashMap<u8, Arc<DynSock>>>, // client: one socket per dynamic channel (-device-forward)
    me: std::sync::OnceLock<std::sync::Weak<Session>>,
    src: Mutex<String>, // server: the TCP source address of the first lane (for the takeover log)
    site: std::sync::OnceLock<PubKey>, // server: the public key this session's first lane authenticated with
    chan_drop: AtomicU64, // frames for a channel this build does not serve (channel != 0)
    udp_out_drop: AtomicU64, // datagrams the local UDP socket refused on delivery
    gso_off: AtomicBool, // -udp-gso: set when the kernel refused a GSO send (the plain sendmmsg path takes over)
    max_rtt_us: AtomicU64, // largest live lane RTT (-rtt-auto)
    ub_cur: AtomicUsize, // kernel UDP buffer applied by -udpbuf-ms
    rcvbuf_local: AtomicU64, // SO_RCVBUF of the local UDP socket as the kernel reports it (double the effective size; metrics only)
    fast_tx: AtomicU64,
    fast_rx: AtomicU64,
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
        let rcvbuf0 = rcvbuf_of(udp.as_raw_fd());
        let fpool: FramePool = Arc::new(Mutex::new(Vec::new()));
        let room = Arc::new(Notify::new());
        let (rtx, rrx) = mpsc::channel::<Msg>(8192);
        let s = Arc::new(Session {
            cfg: cfg.clone(),
            lanes: (0..n)
                .map(|i| {
                    let l = Lane::new(i, fpool.clone(), room.clone());
                    l.cap.store(cfg.queue, Relaxed);
                    Arc::new(l)
                })
                .collect(),
            fpool: fpool.clone(),
            parked_total: AtomicU64::new(0),
            cap_on: AtomicBool::new(false),
            cap_cuts_loss: AtomicU64::new(0),
            cap_cuts_delay: AtomicU64::new(0),
            cap_cuts: AtomicU64::new(0),
            cap_grows: AtomicU64::new(0),
            cap_drains: AtomicU64::new(0),
            cap_drain_us: AtomicU64::new(0),
            cap_drains_budget_skip: AtomicU64::new(0),
            cap_lossonly: AtomicBool::new(false),
            cap_lossonly_entries: AtomicU64::new(0),
            cap_lossonly_us: AtomicU64::new(0),
            fb: std::sync::OnceLock::new(),
            cap_shared: AtomicU64::new(0),
            cap_restores: AtomicU64::new(0),
            late_skip: [
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
            ],
            skip_applied: AtomicU64::new(0),
            lane_end_n: AtomicU64::new(0),
            lane_end_wake: Notify::new(),
            skip_sent: AtomicU64::new(0),
            retx_meta: Mutex::new(HashMap::new()),
            room: room.clone(),
            hold_hist: (0..10).map(|_| AtomicU64::new(0)).collect(),
            hold_max_ns: AtomicU64::new(0),
            overflow_skips: AtomicU64::new(0),
            bucket: Mutex::new((cfg.rate as f64 * 125_000.0 * 0.005, Instant::now())),
            bucket_blocked_ns: AtomicU64::new(0),
            first_tx: AtomicI64::new(0),
            epoch_mine: if cfg.epoch {
                let mut b = [0u8; 8];
                getrandom::getrandom(&mut b).unwrap();
                u64::from_le_bytes(b) | 1
            } else {
                0
            },
            epoch_seen: AtomicU64::new(0),
            reset_gen: AtomicU64::new(0),
            resets: AtomicU64::new(0),
            rate_kbit: AtomicU64::new(cfg.rate * 1000),
            ra_min: AtomicU64::new(cfg.rate * 1000),
            ra_max: AtomicU64::new(cfg.rate * 1000),
            ra_changes: AtomicU64::new(0),
            redials: AtomicU64::new(0),
            rests: AtomicU64::new(0),
            rest_ok: AtomicU64::new(0),
            rest_bad: AtomicU64::new(0),
            rest_ms: AtomicU64::new(0),
            iq: Mutex::new(VecDeque::new()),
            iq_bytes: AtomicUsize::new(0),
            iq_wake: Notify::new(),
            iq_codel: AtomicU64::new(0),
            iq_cap: AtomicU64::new(0),
            iq_peak: PeakWin::default(),
            iq_peak_all: AtomicUsize::new(0),
            iq_sojourn_max: PeakWin::default(),
            iq_hist: (0..10).map(|_| AtomicU64::new(0)).collect(),
            oversize: AtomicU64::new(0),
            tasks: Mutex::new(Vec::new()),
            late_dropped: AtomicU64::new(0),
            wg_in: AtomicU64::new(0),
            dup_dropped: AtomicU64::new(0),
            udp,
            connected,
            peer: Mutex::new(None),
            seq: AtomicU32::new(cfg.seq_start),
            rr: AtomicUsize::new(0),
            wait_ns: AtomicU64::new(if cfg.rtt_auto && !cfg.wait_set {
                500_000_000
            } else {
                cfg.wait.as_nanos() as u64
            }),
            relay: std::sync::OnceLock::new(),
            chan_socks: Mutex::new(HashMap::new()),
            dyn_socks: Mutex::new(HashMap::new()),
            me: std::sync::OnceLock::new(),
            src: Mutex::new(String::new()),
            site: std::sync::OnceLock::new(),
            chan_drop: AtomicU64::new(0),
            udp_out_drop: AtomicU64::new(0),
            gso_off: AtomicBool::new(false),
            max_rtt_us: AtomicU64::new(0),
            ub_cur: AtomicUsize::new(0),
            rcvbuf_local: AtomicU64::new(rcvbuf0),
            fast_tx: AtomicU64::new(0),
            fast_rx: AtomicU64::new(0),
            rtx,
            held: AtomicUsize::new(0),
            delivered: AtomicU64::new(0),
            late: AtomicU64::new(0),
            skipped: AtomicU64::new(0),
            reordered: AtomicU64::new(0),
            drops: AtomicU64::new(0),
            last_rx: AtomicI64::new(mono_ns()),
        });
        let h = tokio::spawn(s.clone().reorder_task(rrx));
        s.tasks.lock().unwrap().push(h.abort_handle());
        {
            // the poll task always runs now: it also keeps the lane-state counters
            let t = s.clone();
            let h = tokio::spawn(async move { t.poll_lanes().await });
            s.tasks.lock().unwrap().push(h.abort_handle());
        }
        if s.cfg.redial && !connected {
            let t = s.clone();
            let h = tokio::spawn(async move { t.redial_loop().await });
            s.tasks.lock().unwrap().push(h.abort_handle());
        }
        if s.cfg.weight > 0 {
            let t = s.clone();
            let h = tokio::spawn(async move { t.weight_loop().await });
            s.tasks.lock().unwrap().push(h.abort_handle());
        }
        if s.cfg.lane_cap && s.cfg.rate_auto.is_none() {
            let t = s.clone();
            let h = tokio::spawn(async move { t.lane_cap_loop().await });
            s.tasks.lock().unwrap().push(h.abort_handle());
        }
        if s.cfg.rate_auto.is_some() {
            let t = s.clone();
            let h = tokio::spawn(async move { t.rate_auto_loop().await });
            s.tasks.lock().unwrap().push(h.abort_handle());
        }
        if !s.cfg.intake.is_zero() {
            let t = s.clone();
            let h = tokio::spawn(async move { t.dispatcher().await });
            s.tasks.lock().unwrap().push(h.abort_handle());
        }
        s
    }

    /// -lane-redial (client only): once per second per lane, the retransmitted share over the last 3 s (tcp_info bytes_retrans / bytes_sent deltas; a lane
    /// that sent under 2 MB in the window (stretched up to 15 s) is ignored). Weak = share > 1% and > 3 x the median of the other lanes, twice in a row. Action: close that lane
    /// with a reset (the connect loop dials it again from a new source port; -lossless re-queues what it held). One lane at a time, 5 s cooldown per
    /// lane, at most 10 re-dials per minute.
    /// -lane-weight: once per second, each lane's retransmitted share over the last 3 s against the median of the others;
    /// a lane that is worse than its peers gets a penalty (in queued frames) in pick(), so traffic leaves it before a re-dial fires
    ///
    /// 0.1.1-weightfix: a UDP lane is exempt while the session's lane cap is on (see `weight_exempt`); lab bit 32768 of U2N_CAPX keeps the rule for them.
    async fn weight_loop(self: Arc<Self>) {
        let n = self.lanes.len();
        let mut hist: Vec<VecDeque<(u64, u64)>> = vec![VecDeque::new(); n];
        let keep_udp = capx() & 32768 != 0;
        loop {
            sleep(Duration::from_secs(1)).await;
            let mut share: Vec<Option<f64>> = vec![None; n];
            let mut retxb = vec![0u64; n];
            for (i, l) in self.lanes.iter().enumerate() {
                if !l.alive.load(Relaxed) {
                    hist[i].clear();
                    l.penalty.store(0, Relaxed);
                    continue;
                }
                if let Some((sh, rb)) = window_share(
                    &mut hist[i],
                    (
                        l.d_bretx
                            .load(Relaxed)
                            .saturating_sub(l.d_bspur.load(Relaxed)),
                        l.d_bsent.load(Relaxed),
                    ),
                ) {
                    share[i] = Some(sh);
                    retxb[i] = rb;
                }
            }
            let capped = self.cap_on.load(Relaxed);
            for i in 0..n {
                let l = &self.lanes[i];
                let pen = if weight_exempt(l.transport.load(Relaxed) == 3, capped, keep_udp) {
                    0
                } else {
                    let others: Vec<f64> = (0..n)
                        .filter(|&j| j != i)
                        .filter_map(|j| share[j])
                        .collect();
                    weight_penalty(share[i], retxb[i], &others, self.cfg.weight)
                };
                l.penalty.store(pen, Relaxed);
            }
        }
    }

    /// is the session bucket in force: -rate-total, or the UDP lane caps (which make the bucket the sum of the lanes' caps)
    fn rated(&self) -> bool {
        self.cfg.rate > 0 || self.cap_on.load(Relaxed)
    }

    /// per-lane send-rate caps for UDP lanes (UDP2NLANE-STEP4-DESIGN.md section 2). Every 10 ms each lane's allowance for the tick is refreshed; every max(srtt, 50 ms) the cap is judged:
    /// loss > 2 % of the bytes sent in the window OR queueing delay (srtt - the lane's 60 s floor of RAW ack rtt samples, 12 slots of 5 s) > max(10 ms, floor / 2): cap x 0.8 (one cut per window);
    /// loss < 0.5 % AND delay < 5 ms AND the lane used 80 % of its cap: cap += max(2 %, 1 Mbit), and after 10 consecutive such windows cap x 1.2 per window until the next cut.
    /// With -rate-total: start rate-total / N, ceiling rate-total; without: start 100 Mbit per lane, ceiling 2 Gbit. Floor 5 Mbit. The session bucket becomes min(ceiling, sum of the caps),
    /// pick() weights lanes by their caps and a lane's queue is bounded to queue-ms at its cap. Only while every live lane is a UDP lane (mixed sessions: step 4b iii).
    async fn lane_cap_loop(self: Arc<Self>) {
        let n = self.lanes.len();
        let (ceiling, start): (f64, f64) = if self.cfg.rate > 0 {
            (
                self.cfg.rate as f64 * 1000.0,
                self.cfg.rate as f64 * 1000.0 / n as f64,
            )
        } else {
            (2_000_000.0, 100_000.0)
        };
        let floor_kbit = 5_000.0f64;
        let mut cap = vec![start; n];
        let mut clean = vec![0u32; n];
        let mut peak = vec![0.0f64; n]; // -cap-rule 1: the cap before the last cut (the level to climb back to), forgotten after 60 s
        let mut peak_t = vec![Instant::now(); n];
        struct Win {
            t0: Instant,
            sent0: u64,
            lost0: u64,
            blocked0: u64,
            acc_sent: u64,
            acc_lost: u64,
            last_loss: f64,
            loss_run: u32,
            cong_run: u32,
            pol_run: u32,
            delay_hi: bool,
            back0: u64,   // d_back at the start of the window (acked frame bytes)
            bw: [f64; 8], // the lane's delivery rate (kbit/s) of the last 8 windows: its own bottleneck-bandwidth estimate
            bw_i: usize,
            qh: [f64; 4], // -cap-rule 4: queue estimate (srtt - base) of the last 4 windows
            qi: usize,
            fkeep_t: Instant, // when the floor last saw a sample at or near it (its youngest evidence)
            fkeep: f64, // -cap-rule 4: the floor (path RTT without our queue): falls at any time, rises only through an unlimited slot or a drain probe
            slot_unlim: bool, // no window of the current slot was cap-limited
            fm_cur: f64,
            fm_prev: f64,
            fm_t: Instant, // 0.0.56 lab bit 1024: floor = min of the raw samples of the last 1-2 s (follows a wandering path delay)
            cap_pre: f64, // 0.0.56: the cap before this lane's last delay cut (restored if the cut proves ineffective)
            eff_left: u32, // -cap-rule 4: windows until a delay cut is checked for effect
            eff_q: f64,
            mute: Instant, // delay cuts are off until then: the last cut did not lower the delay, so the delay is the path's, not our queue
            q_run: u32,    // consecutive windows with the 4-window minimum above the threshold
            jit: [f64; 20], // |raw rtt - previous raw rtt| per window (ms)
            ji: usize,
            prev_raw: f64,
            hold: u8, // -cap-rule 3: windows left in which the cap may not grow after a delay cut
            slots: [f64; 12],
            slot_t0: Instant,
            slot_i: usize,
            // 0.1.3 lab bit 16384 (a1): the lane's cap has "opened" (8 limited windows with the 8-window best grown < 10 %); only then does its loss arm loss-only
            open_run: u32,
            open_ref: f64,
            opened: bool,
            last_deliv: Instant,
            loss_open: f64, // last_loss as judged while the lane was opened (a start-up overshoot never counts)
            // 0.1.3 lab bit 65536 (c1): the queue estimate of the last 3 s, and the path's own swing seen when a cut proved ineffective
            qring: std::collections::VecDeque<(Instant, f64)>,
            wander: f64,
            wander_t: Instant,
            // c1' (lab bit 262144): the window's minimum raw RTT, path samples of the last 10 s, and the "window right after an ineffective cut" flag
            wmin: f64,
            pring: std::collections::VecDeque<(Instant, f64)>,
            after_inef: bool,
            cring: std::collections::VecDeque<f64>, // c3 (lab bit 524288): the last 8 drain-probe candidates (min raw RTT after our queue was drained), ms
        }
        let now0 = Instant::now();
        let mut w: Vec<Win> = (0..n)
            .map(|_| Win {
                t0: now0,
                sent0: 0,
                lost0: 0,
                blocked0: 0,
                acc_sent: 0,
                acc_lost: 0,
                last_loss: 0.0,
                loss_run: 0,
                cong_run: 0,
                pol_run: 0,
                delay_hi: false,
                back0: 0,
                bw: [0.0; 8],
                bw_i: 0,
                qh: [0.0; 4],
                qi: 0,
                fkeep: f64::INFINITY,
                fkeep_t: now0,
                slot_unlim: true,
                eff_left: 0,
                eff_q: 0.0,
                mute: now0,
                q_run: 0,
                jit: [0.0; 20],
                ji: 0,
                prev_raw: 0.0,
                hold: 0,
                slots: [f64::INFINITY; 12],
                slot_t0: now0,
                slot_i: 0,
                cap_pre: 0.0,
                fm_cur: f64::INFINITY,
                fm_prev: f64::INFINITY,
                fm_t: now0,
                open_run: 0,
                open_ref: 0.0,
                opened: false,
                last_deliv: now0,
                loss_open: 0.0,
                qring: std::collections::VecDeque::new(),
                wander: 0.0,
                wander_t: now0,
                wmin: f64::INFINITY,
                pring: std::collections::VecDeque::new(),
                after_inef: false,
                cring: std::collections::VecDeque::new(),
            })
            .collect();
        for (i, l) in self.lanes.iter().enumerate() {
            l.cap_kbit.store(cap[i] as u64, Relaxed);
        }
        let mut last_trace = Instant::now();
        let xmask: u32 = capx();
        let mut probe: Option<(Instant, Instant, Instant, bool)> = None; // drain probe (start, sample from, end, probe_min reset done)
        let mut lossonly_q0: f64 = 0.0; // shared queue (ms) when loss-only mode was entered
        let mut lossonly_qmin: f64 = f64::INFINITY; // 0.1.3 lab bit 32768 (b1): the lowest shared queue since loss-only was entered
        let mut lossonly_grow: u32 = 0; // b1: consecutive checks with the shared queue above 2 x max(qmin, 5 ms)
        let mut mute_lvl: u32 = 0; // 0.1.3 lab bit 131072 (c2): the mute x 2^lvl (at most 60 s) for further ineffective cuts within 30 s
        let mut last_inef_t = Instant::now() - Duration::from_secs(60);
        let mut inef_times: std::collections::VecDeque<Instant> = std::collections::VecDeque::new(); // c3: ineffective cuts of the last 30 s
        let mut moved_until = Instant::now() - Duration::from_secs(60); // c3' (lab bit 1048576): until then the probe may run every 2 s (a candidate moved > 3 ms)
        let mut lo_tick = Instant::now(); // capfix2: the previous tick, for the loss-only time counter
        let mut drain_log: VecDeque<(Instant, Duration)> = VecDeque::new(); // capfix2: (start, planned length) of the drains of the last 30 s
        let mut probe_quiet_until = Instant::now() - Duration::from_secs(60); // c3': no cut-effect judging during a drain probe and one srtt after its end
        let mut inef: u32 = 0; // 0.0.56: consecutive ineffective cuts
        let mut lossonly_until = Instant::now() - Duration::from_secs(1); // 0.0.56: until then delay cuts and floor probes are off (the queue is the line's, not ours)
        let mut last_probe = Instant::now() - Duration::from_secs(60);
        let mut last_shared = Instant::now() - Duration::from_secs(60); // the last session-wide cut: the next one waits for the effect (2 x the largest srtt, at least 400 ms)
        loop {
            sleep(Duration::from_millis(10)).await;
            let up = self.lanes.iter().filter(|l| l.alive.load(Relaxed)).count();
            let all_udp = up > 0
                && self
                    .lanes
                    .iter()
                    .filter(|l| l.alive.load(Relaxed))
                    .all(|l| l.transport.load(Relaxed) == 3);
            if !all_udp {
                self.cap_on.store(false, Relaxed);
                self.cap_lossonly.store(false, Relaxed);
                for l in &self.lanes {
                    l.cap_w.store(0, Relaxed);
                    l.cap_allow.store(0, Relaxed);
                    l.cap_muted.store(false, Relaxed);
                    l.cap_at_floor.store(false, Relaxed);
                }
                continue;
            }
            self.cap_on.store(true, Relaxed);
            let now = Instant::now();
            for (i, l) in self.lanes.iter().enumerate() {
                if !l.alive.load(Relaxed) {
                    cap[i] = start; // a lane that comes back is a fresh path
                    clean[i] = 0;
                    l.cap_grow_lim.store(false, Relaxed);
                    w[i].slots = [f64::INFINITY; 12];
                    w[i].opened = false;
                    w[i].open_run = 0;
                    w[i].loss_open = 0.0;
                    w[i].qring.clear();
                    w[i].pring.clear();
                    w[i].wmin = f64::INFINITY;
                    w[i].after_inef = false;
                    w[i].wander = 0.0;
                    w[i].cring.clear();
                    w[i].t0 = now;
                    w[i].sent0 = l.d_bsent.load(Relaxed);
                    w[i].lost0 = l.d_bretx.load(Relaxed);
                    l.cap_kbit.store(cap[i] as u64, Relaxed);
                    l.rtt_min_slot.store(u32::MAX, Relaxed);
                    l.cap_at_floor.store(false, Relaxed);
                    l.cap_muted.store(false, Relaxed);
                    continue;
                }
                let sent = l.d_bsent.load(Relaxed);
                l.cap_base.store(sent, Relaxed);
                l.cap_allow
                    .store(((cap[i] * 125.0 * 0.02) as u64).max(3000), Relaxed); // two ticks of burst
                                                                                 // the lane's queue holds at most queue-ms of data at its cap, so a cut never becomes head-of-line delay
                let frames = (cap[i] * 125.0 * self.cfg.queue_ms.as_secs_f64() / 1400.0) as usize;
                l.cap
                    .store(frames.clamp(16, self.cfg.queue.max(16)), Relaxed);
                let srtt = l.rtt_us.load(Relaxed) as f64 / 1000.0; // ms
                let win = if xmask & 64 != 0 && w[i].fkeep.is_finite() {
                    Duration::from_millis(50)
                        .max(Duration::from_micros((w[i].fkeep * 1000.0) as u64))
                } else {
                    Duration::from_millis(50)
                        .max(Duration::from_micros(l.rtt_us.load(Relaxed) as u64))
                }; // mask 64: every timing in the floor RTT (base), not in the srtt the queue inflates
                   // floor: minimum of the raw ack rtt samples over 60 s
                let si = w[i].slot_i;
                let raw = l.rtt_min_slot.load(Relaxed);
                if raw != u32::MAX {
                    w[i].slots[si] = w[i].slots[si].min(raw as f64 / 1000.0);
                    l.cap_slot_us[si].store((w[i].slots[si] * 1000.0) as u64, Relaxed);
                    if (raw as f64 / 1000.0) <= w[i].fkeep + 1.0 {
                        w[i].fkeep_t = now; // a sample at or near the floor: fresh evidence
                    }
                    if xmask & 1024 != 0 {
                        // lab: the floor is the minimum of the last 1-2 s of raw samples (a wandering delay moves it, a queue of ours older than 2 s becomes the floor: the drain probe corrects)
                        if now.duration_since(w[i].fm_t) >= Duration::from_secs(1) {
                            w[i].fm_prev = w[i].fm_cur;
                            w[i].fm_cur = f64::INFINITY;
                            w[i].fm_t = now;
                        }
                        w[i].fm_cur = w[i].fm_cur.min(raw as f64 / 1000.0);
                        w[i].fkeep = w[i].fm_cur.min(w[i].fm_prev);
                    } else if xmask & 512 == 0 || w[i].slot_unlim {
                        w[i].fkeep = w[i].fkeep.min(raw as f64 / 1000.0); // the floor may fall at any time (lab bit 512: only while the lane is unlimited)
                    }
                }
                if now.duration_since(w[i].slot_t0) >= Duration::from_secs(5) {
                    if self.cfg.cap_rule == 4 && w[i].slot_unlim && w[i].slots[si].is_finite() {
                        w[i].fkeep = w[i].slots[si]; // a slot in which the lane was not limited has no queue of ours: its minimum is the path RTT (may rise)
                    }
                    w[i].slot_unlim = true;
                    w[i].slot_i = (si + 1) % 12;
                    let ni = w[i].slot_i;
                    w[i].slots[ni] = f64::INFINITY;
                    l.cap_slot_us[ni].store(0, Relaxed);
                    l.cap_slot_i.store(ni as u64, Relaxed);
                    w[i].slot_t0 = now;
                    l.rtt_min_slot.store(u32::MAX, Relaxed);
                }
                l.cap_muted.store(now < w[i].mute, Relaxed); // A1 (metrics only)
                if xmask & 262144 != 0 {
                    let r = l.rtt_raw.load(Relaxed) as f64 / 1000.0;
                    if r > 0.0 {
                        w[i].wmin = w[i].wmin.min(r); // c1': the window's minimum raw RTT, sampled every tick
                    }
                }
                let el = now.duration_since(w[i].t0);
                if el < win {
                    continue;
                }
                let lost = if xmask & 128 != 0 {
                    l.d_bretx
                        .load(Relaxed)
                        .saturating_sub(l.d_bspur.load(Relaxed))
                } else {
                    l.d_bretx.load(Relaxed)
                }; // 0.0.56: retransmits whose original arrived after all are no loss
                let (ds, dl) = (
                    sent.saturating_sub(w[i].sent0),
                    lost.saturating_sub(w[i].lost0),
                );
                let secs = el.as_secs_f64();
                w[i].t0 = now;
                w[i].sent0 = sent;
                w[i].lost0 = lost;
                let floor = if self.cfg.cap_rule == 4 {
                    w[i].fkeep
                } else {
                    w[i].slots.iter().cloned().fold(f64::INFINITY, f64::min)
                };
                if floor.is_finite() {
                    l.cap_floor_us.store((floor * 1000.0) as u64, Relaxed);
                }
                let delay = if srtt > 0.0 && floor.is_finite() {
                    (srtt - floor).max(0.0)
                } else {
                    0.0
                };
                // loss is judged over at least 300 kB of sent data (about 200 datagrams): a 50 ms window of a slow lane holds a handful of datagrams and a random 2 % of noise would cut the cap
                w[i].acc_sent += ds;
                w[i].acc_lost += dl;
                let mut loss_eval = false;
                if w[i].acc_sent >= 1_000_000 {
                    w[i].last_loss = w[i].acc_lost as f64 / w[i].acc_sent as f64 * 100.0;
                    w[i].loss_open = if w[i].opened { w[i].last_loss } else { 0.0 };
                    w[i].acc_sent = 0;
                    w[i].acc_lost = 0;
                    loss_eval = true;
                    w[i].loss_run = if w[i].last_loss > 2.0 {
                        w[i].loss_run + 1
                    } else {
                        0
                    };
                    // congestion signature: loss above 2 % together with a delay rise (> floor + 5 ms in some window since the last judgement); policer: loss above 10 %
                    w[i].cong_run = if w[i].last_loss > 2.0 && w[i].delay_hi {
                        w[i].cong_run + 1
                    } else {
                        0
                    };
                    w[i].pol_run = if w[i].last_loss > 10.0 {
                        w[i].pol_run + 1
                    } else {
                        0
                    };
                    w[i].delay_hi = false;
                }
                let loss = w[i].last_loss;
                if delay > 5.0 {
                    w[i].delay_hi = true;
                }
                let used_kbit = ds as f64 * 8.0 / 1000.0 / secs;
                let acked_now = l.d_back.load(Relaxed);
                let bw_now = acked_now.saturating_sub(w[i].back0) as f64 * 8.0 / 1000.0 / secs;
                w[i].back0 = acked_now;
                let bi = w[i].bw_i;
                w[i].bw[bi] = bw_now;
                w[i].bw_i = (bi + 1) % 8;
                let bwmax = w[i].bw.iter().cloned().fold(0.0f64, f64::max);
                // cap-limited: the lane used 80 % of its cap, or frames waited in its queue, or the bucket blocked senders during the window (a flow held down by its cap does not fill the cap)
                let blocked = self.bucket_blocked_ns.load(Relaxed);
                let binding = blocked.saturating_sub(w[i].blocked0) >= 2_000_000;
                w[i].blocked0 = blocked;
                let limited = used_kbit >= 0.8 * cap[i] || l.qlen.load(Relaxed) > 0 || binding;
                if limited {
                    w[i].slot_unlim = false;
                }
                l.cap_grow_lim.store(limited, Relaxed);
                // a1: the cap has opened once the lane was limited for 8 windows in a row while its best rate grew < 10 %; idle for 1 s closes it again
                if bw_now > 0.0 {
                    w[i].last_deliv = now;
                } else if now.duration_since(w[i].last_deliv) >= Duration::from_secs(1) {
                    w[i].opened = false;
                    w[i].open_run = 0;
                }
                if limited {
                    if w[i].open_run == 0 || bwmax > 1.1 * w[i].open_ref {
                        w[i].open_ref = bwmax;
                        w[i].open_run = 1;
                    } else {
                        w[i].open_run += 1;
                    }
                    if w[i].open_run >= 8 {
                        w[i].opened = true;
                    }
                } else {
                    w[i].open_run = 0;
                }
                if xmask & 262144 != 0 {
                    // c1': a window's minimum raw RTT is the PATH's when we did not queue it: the lane used < 70 % of its best rate, or it is the
                    // window right after an ineffective cut (the cut did not move the delay). A = p90 - p10 of those samples over 10 s (>= 5 of them),
                    // else the last A decays with a 10 s half-life. The threshold becomes max(qfloor, 2 x jitter, A).
                    if w[i].wmin.is_finite() && (bw_now < 0.7 * bwmax || w[i].after_inef) {
                        let s = w[i].wmin;
                        w[i].pring.push_back((now, s));
                        l.cap_wander_n.fetch_add(1, Relaxed);
                    }
                    w[i].after_inef = false;
                    w[i].wmin = f64::INFINITY;
                    while w[i]
                        .pring
                        .front()
                        .is_some_and(|x| now.duration_since(x.0) > Duration::from_secs(10))
                    {
                        w[i].pring.pop_front();
                    }
                    if w[i].pring.len() >= 5 {
                        let mut v: Vec<f64> = w[i].pring.iter().map(|e| e.1).collect();
                        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
                        let k = v.len() - 1;
                        w[i].wander = v[k * 9 / 10] - v[k / 10];
                        w[i].wander_t = now;
                    }
                }
                // c1: keep the queue estimate of the last 3 s
                w[i].qring.push_back((now, delay));
                while w[i]
                    .qring
                    .front()
                    .is_some_and(|x| now.duration_since(x.0) > Duration::from_secs(3))
                {
                    w[i].qring.pop_front();
                }
                l.cap_loss_milli
                    .store((w[i].last_loss * 1000.0) as u64, Relaxed);
                let prev_cap = cap[i];
                let by_loss = loss_eval
                    && if self.cfg.cap_rule == 0 {
                        w[i].loss_run >= 2
                    } else {
                        w[i].cong_run >= 2 || w[i].pol_run >= 2
                    }; // 0.0.50: two judgements of 1 MB above 2 %; rule 1: the same with a delay rise, or above 10 % (random burst loss with flat delay is left to repair and the weight rule)
                       // rule 4: jitter-robust queue signal. q = srtt - base per window; threshold = max(5 ms, 2 x median jitter); a cut needs the minimum of the last 4 q above the threshold for 3 consecutive windows AND the lane cap-limited; the floor is half of the best delivery rate of the last 8 windows
                #[allow(unused_assignments)] // the defaults apply when cap_rule != 4
                let (mut thr4, mut jitter4, mut trend_ok) = (5.0f64, 0.0f64, true);
                let floor_eff = if self.cfg.cap_rule == 4 {
                    floor_kbit.max(0.5 * bwmax)
                } else {
                    floor_kbit
                };
                if self.cfg.cap_rule == 4 {
                    let raw = l.rtt_raw.load(Relaxed) as f64 / 1000.0;
                    if w[i].prev_raw > 0.0 && raw > 0.0 {
                        let ji = w[i].ji;
                        w[i].jit[ji] = (raw - w[i].prev_raw).abs();
                        w[i].ji = (ji + 1) % 20;
                    }
                    w[i].prev_raw = raw;
                    let mut js: Vec<f64> = w[i].jit.to_vec();
                    js.sort_by(|a, b| a.partial_cmp(b).unwrap());
                    jitter4 = js[10];
                    thr4 = self.cfg.cap_qfloor_ms.max(2.0 * jitter4);
                    if xmask & (65536 | 262144) != 0 {
                        // c1 / c1': the path's own slow swing, decaying with a 10 s half-life
                        let age = now.duration_since(w[i].wander_t).as_secs_f64();
                        let a = w[i].wander * 0.5f64.powf(age / 10.0);
                        l.cap_wander_us.store((a * 1000.0) as u64, Relaxed);
                        thr4 = thr4.max(a);
                    }
                    if xmask & 524288 != 0 {
                        // c3: the path's swing from drain-probe candidates only (each one taken with our queue drained): p90 - p10 of the last
                        // 3-8 candidates; fewer than 3 = 0 (today's threshold)
                        let a = if w[i].cring.len() >= 3 {
                            let mut v: Vec<f64> = w[i].cring.iter().cloned().collect();
                            v.sort_by(|a, b| a.partial_cmp(b).unwrap());
                            let k = v.len() - 1;
                            v[k * 9 / 10] - v[k / 10]
                        } else {
                            0.0
                        };
                        l.cap_wander_us.store((a * 1000.0) as u64, Relaxed);
                        thr4 = thr4.max(a);
                    }
                    let qi = w[i].qi;
                    let q3_ago = w[i].qh[(qi + 1) % 4]; // oldest of the 4 stored (3 windows before the one being added)
                    w[i].qh[qi] = delay;
                    w[i].qi = (qi + 1) % 4;
                    let qmin = w[i].qh.iter().cloned().fold(f64::INFINITY, f64::min);
                    w[i].q_run = if qmin > thr4 { w[i].q_run + 1 } else { 0 };
                    trend_ok = delay <= q3_ago + 0.5;
                    l.cap_q_us.store((delay * 1000.0) as u64, Relaxed);
                    l.cap_jit_us.store((jitter4 * 1000.0) as u64, Relaxed);
                    l.cap_thr_us.store((thr4 * 1000.0) as u64, Relaxed);
                    l.cap_bw_kbit.store(bwmax as u64, Relaxed);
                }
                // lab bit 2048: the effect of a cut is judged on the queue of ALL live lanes (one shared bottleneck), not on this lane alone
                let qsum_ms: f64 = self
                    .lanes
                    .iter()
                    .filter(|l| l.alive.load(Relaxed))
                    .map(|l| l.cap_q_us.load(Relaxed) as f64 / 1000.0)
                    .sum();
                if xmask & 128 != 0 && now < lossonly_until {
                    if xmask & 32768 != 0 {
                        // b1: growth is judged against the lowest shared queue since entry (the queue at entry may be a start-up overshoot), 3 checks in a row
                        lossonly_qmin = lossonly_qmin.min(qsum_ms);
                        lossonly_grow = if qsum_ms > 2.0 * lossonly_qmin.max(5.0) {
                            lossonly_grow + 1
                        } else {
                            0
                        };
                        if lossonly_grow >= 3 {
                            lossonly_until = now;
                            lossonly_grow = 0;
                        }
                    } else if qsum_ms > 2.0 * lossonly_q0.max(5.0) {
                        lossonly_until = now;
                    }
                } // the queue grew while we stopped cutting: it is ours, leave loss-only mode
                let qcur = if xmask & 2048 != 0 {
                    self.lanes
                        .iter()
                        .filter(|l| l.alive.load(Relaxed))
                        .map(|l| l.cap_q_us.load(Relaxed) as f64 / 1000.0)
                        .sum::<f64>()
                } else {
                    w[i].qh.iter().sum::<f64>() / 4.0
                };
                // bit 2048: judge the cut after the time its own 20 % needs to drain the shared queue (queue bytes / rate removed, 10..40 windows = at most 2 s) and call it effective only if the shared delay fell by half of what a full drain would remove
                let (eff_n, eff_f) = if xmask & 2048 != 0 {
                    let sbw: f64 = (0..n)
                        .filter(|&j| self.lanes[j].alive.load(Relaxed))
                        .map(|j| w[j].bw.iter().cloned().fold(0.0f64, f64::max))
                        .sum();
                    let bwi = w[i].bw.iter().cloned().fold(0.0f64, f64::max);
                    let drain_ms = if bwi > 1000.0 {
                        qcur * sbw / (0.2 * bwi)
                    } else {
                        0.0
                    };
                    (
                        (drain_ms / (win.as_secs_f64() * 1000.0))
                            .ceil()
                            .clamp(10.0, 40.0) as u32,
                        0.5,
                    )
                } else {
                    (10u32, 0.9)
                };
                if self.cfg.cap_rule == 4
                    && w[i].eff_left > 0
                    && !(xmask & 1048576 != 0 && (probe.is_some() || now < probe_quiet_until))
                {
                    w[i].eff_left -= 1;
                    if w[i].eff_left == 0 && xmask & 128 != 0 && qcur <= eff_f * w[i].eff_q {
                        inef = 0;
                        mute_lvl = 0; // c2: an effective cut resets the escalation
                    }
                    if w[i].eff_left == 0 && qcur > eff_f * w[i].eff_q {
                        if xmask & 128 != 0 {
                            // the cut did not lower the delay: give the share back (every lane that was cut), and after two such cuts stop cutting by delay for 30 s
                            let mut restored = false;
                            for j in 0..n {
                                if xmask & 8192 == 0 && w[j].cap_pre > cap[j] {
                                    cap[j] = w[j].cap_pre;
                                    self.lanes[j].cap_kbit.store(cap[j] as u64, Relaxed);
                                    self.lanes[j].cap_lane_restores.fetch_add(1, Relaxed);
                                    restored = true;
                                }
                                w[j].cap_pre = 0.0;
                                w[j].q_run = 0;
                            }
                            if restored {
                                self.cap_restores.fetch_add(1, Relaxed);
                            }
                            inef += 1;
                            if xmask & 524288 != 0 {
                                inef_times.push_back(now); // c3: evidence that raises the probe rate
                            }
                            if xmask & 262144 != 0 {
                                for x in w.iter_mut() {
                                    x.after_inef = true; // c1': the next window of every lane samples the path
                                }
                            }
                            if xmask & 65536 != 0 {
                                // c1: the cut did not move the queue, so the swing of the last 3 s is the path's: p90 - p10 of each lane's queue estimate
                                for x in w.iter_mut() {
                                    if x.qring.len() >= 5 {
                                        let mut v: Vec<f64> = x.qring.iter().map(|e| e.1).collect();
                                        v.sort_by(|a, b| a.partial_cmp(b).unwrap());
                                        let k = v.len() - 1;
                                        let spread = v[k * 9 / 10] - v[k / 10];
                                        let age = now.duration_since(x.wander_t).as_secs_f64();
                                        x.wander = (x.wander * 0.5f64.powf(age / 10.0)).max(spread);
                                        x.wander_t = now;
                                    }
                                }
                            }
                            let lossy = if xmask & 16384 != 0 {
                                w.iter().any(|x| x.loss_open > 0.0) // a1: only loss judged after the lane's cap opened
                            } else {
                                w.iter().any(|x| x.last_loss > 0.0)
                            };
                            if inef >= 2 && xmask & 4096 == 0 && lossy {
                                lossonly_until = now + Duration::from_secs(30);
                                self.cap_lossonly_entries.fetch_add(1, Relaxed);
                                lossonly_q0 = qsum_ms;
                                lossonly_qmin = qsum_ms;
                                lossonly_grow = 0;
                                inef = 0;
                            } // entry needs real loss (retransmits minus spurious ones) on some lane: a shared buffer under cross traffic drops, our own standing queue does not
                        }
                        let mut mute_for = if xmask & 64 != 0 && floor.is_finite() {
                            Duration::from_millis(((20.0 * floor) as u64).max(1000))
                        } else {
                            Duration::from_secs(5)
                        };
                        if xmask & 131072 != 0 {
                            // c2 (comparison arm): each further ineffective cut within 30 s doubles the mute (from the default above), at most 60 s
                            mute_lvl = if now.duration_since(last_inef_t) < Duration::from_secs(30)
                            {
                                (mute_lvl + 1).min(4)
                            } else {
                                0
                            };
                            last_inef_t = now;
                            mute_for = (mute_for * (1u32 << mute_lvl)).min(Duration::from_secs(60));
                        }
                        for j in 0..n {
                            if xmask & 1 != 0 && j != i {
                                continue;
                            }
                            w[j].mute = now + mute_for;
                        } // the cut did not lower the delay: the queue is not ours, for EVERY lane of the shared bottleneck (a per-lane mute lets the next lane's cut through)
                    }
                }
                let by_delay = if self.cfg.cap_rule == 4 {
                    w[i].q_run >= 3 && limited && now >= w[i].mute && now >= lossonly_until
                } else if self.cfg.cap_rule == 3 {
                    delay > 5.0
                } else {
                    delay > 10.0f64.max(0.5 * if floor.is_finite() { floor } else { 0.0 })
                };
                // rule 4, correlated queue: when EVERY live lane shows the queue (q above its threshold), the bottleneck is shared and cutting the lane that happens to qualify (then the next, then the next) starves the lane that is cut again while the lanes causing the queue barely notice; cut the session total by 20 % instead, distributed in proportion to each lane's delivered rate. A lone lane with a queue (its own path) is cut alone as before.
                let smax_ms = self
                    .lanes
                    .iter()
                    .map(|l| l.rtt_us.load(Relaxed) as u64)
                    .max()
                    .unwrap_or(0);
                let fmin_ms = w.iter().map(|x| x.fkeep).fold(f64::INFINITY, f64::min);
                let hold_us = if xmask & 64 != 0 && fmin_ms.is_finite() {
                    ((2.0 * fmin_ms * 1000.0) as u64).max(100_000)
                } else {
                    (2 * smax_ms).max(400_000)
                };
                let hold_ok = xmask & 4 != 0
                    || now.duration_since(last_shared) >= Duration::from_micros(hold_us);
                let shared_cond = self.cfg.cap_rule == 4 && by_delay && !by_loss && {
                    let alive: Vec<usize> = (0..n)
                        .filter(|&j| self.lanes[j].alive.load(Relaxed))
                        .collect();
                    alive.len() >= 2
                        && alive.iter().all(|&j| {
                            let (q, t) = (
                                self.lanes[j].cap_q_us.load(Relaxed),
                                self.lanes[j].cap_thr_us.load(Relaxed),
                            );
                            t > 0 && q > t
                        })
                        && alive
                            .iter()
                            .map(|&j| w[j].bw.iter().cloned().fold(0.0f64, f64::max))
                            .sum::<f64>()
                            > 1000.0
                };
                let sync_cut = xmask & 128 != 0 && xmask & 256 == 0; // bit 256 = restore + loss-only without the synchronised cut
                let shared = shared_cond && hold_ok && (xmask & 16 == 0 || sync_cut);
                if shared_cond && !hold_ok && (xmask & 16 == 0 || sync_cut) {
                    // a session-wide cut was made less than 2 srtt ago: wait for its effect, and do not cut one lane alone either
                } else if shared {
                    let alive: Vec<usize> = (0..n)
                        .filter(|&j| self.lanes[j].alive.load(Relaxed))
                        .collect();
                    let newsum = 0.8 * alive.iter().map(|&j| cap[j]).sum::<f64>();
                    let sbw: f64 = alive
                        .iter()
                        .map(|&j| w[j].bw.iter().cloned().fold(0.0f64, f64::max))
                        .sum();
                    for &j in &alive {
                        let bwj = w[j].bw.iter().cloned().fold(0.0f64, f64::max);
                        w[j].cap_pre = cap[j];
                        let fl = floor_kbit.max(0.5 * bwj);
                        let want = if sync_cut {
                            cap[j] * 0.8
                        } else {
                            newsum * (0.5 / alive.len() as f64 + 0.5 * bwj / sbw)
                        };
                        if want < fl {
                            self.lanes[j].cap_floor_hits.fetch_add(1, Relaxed);
                        }
                        self.lanes[j].cap_lane_cuts[2].fetch_add(1, Relaxed);
                        cap[j] = want.max(fl).min(cap[j]); // half equal, half in proportion to the delivered rate (sync_cut: every lane its own 20 %): a pure proportional split starves the lane that was cut first (its delivered rate shrinks with its cap and it never recovers: lanes 10-20 M against 200-400 M in the 180 s run)
                        self.lanes[j].cap_kbit.store(cap[j] as u64, Relaxed);
                        w[j].q_run = 0;
                        peak[j] = 0.0;
                    }
                    clean[i] = 0;
                    last_shared = now;
                    self.cap_shared.fetch_add(1, Relaxed);
                    self.cap_cuts_delay.fetch_add(1, Relaxed);
                    self.cap_cuts.fetch_add(1, Relaxed);
                    if w[i].eff_left == 0 {
                        w[i].eff_left = eff_n;
                        w[i].eff_q = qcur;
                    }
                } else if self.cfg.cap_rule == 3 && by_delay && !by_loss && bwmax > 1000.0 {
                    // rule 3: a queue is building (delay above the floor + 5 ms): anchor the cap on what the lane actually delivers (0.95 x the best of the last 8 windows), so the queue drains, and hold the growth for 2 windows
                    self.cap_cuts_delay.fetch_add(1, Relaxed);
                    self.cap_cuts.fetch_add(1, Relaxed);
                    l.cap_lane_cuts[0].fetch_add(1, Relaxed);
                    if cap[i].min(0.95 * bwmax) < floor_kbit {
                        l.cap_floor_hits.fetch_add(1, Relaxed);
                    }
                    cap[i] = cap[i].min(0.95 * bwmax).max(floor_kbit);
                    peak[i] = 0.0;
                    w[i].hold = 2;
                    clean[i] = 0;
                } else if by_loss || by_delay {
                    if by_loss {
                        self.cap_cuts_loss.fetch_add(1, Relaxed);
                        l.cap_lane_cuts[1].fetch_add(1, Relaxed);
                    }
                    if by_delay {
                        self.cap_cuts_delay.fetch_add(1, Relaxed);
                        l.cap_lane_cuts[0].fetch_add(1, Relaxed);
                    }
                    if cap[i] * 0.8 < floor_eff {
                        l.cap_floor_hits.fetch_add(1, Relaxed);
                    }
                    if self.cfg.cap_rule == 1 || (self.cfg.cap_rule == 2 && by_loss) {
                        // remember the level to climb back to (any cut; rule 2: loss cuts only); a cut while still recovering lets the remembered level fade
                        if now.duration_since(peak_t[i]) > Duration::from_secs(60) {
                            peak[i] = 0.0;
                        }
                        if cap[i] > 0.95 * peak[i] {
                            peak[i] = cap[i];
                        } else {
                            peak[i] *= 0.98;
                        }
                        peak_t[i] = now;
                    } else {
                        peak[i] = 0.0;
                    }
                    if by_delay && !by_loss {
                        w[i].cap_pre = cap[i];
                    }
                    cap[i] = (cap[i] * 0.8).max(floor_eff);
                    if self.cfg.cap_rule == 4 && by_delay && !by_loss && w[i].eff_left == 0 {
                        w[i].eff_left = eff_n;
                        w[i].eff_q = qcur;
                    }
                    clean[i] = 0;
                    w[i].q_run = 0;
                    self.cap_cuts.fetch_add(1, Relaxed);
                } else if w[i].hold > 0 {
                    w[i].hold -= 1;
                } else if loss < 0.5
                    && (if self.cfg.cap_rule == 4 {
                        trend_ok
                    } else {
                        delay < (if self.cfg.cap_rule == 3 { 3.0 } else { 5.0 })
                    })
                    && limited
                {
                    clean[i] += 1;
                    cap[i] = if self.cfg.cap_rule != 0
                        && peak[i] > 0.0
                        && now.duration_since(peak_t[i]) <= Duration::from_secs(60)
                        && cap[i] < 0.95 * peak[i]
                    {
                        (cap[i] * 1.1).min(peak[i])
                    } else if clean[i] > 10 {
                        cap[i] * 1.2
                    } else {
                        cap[i] + (0.02 * cap[i]).max(1000.0)
                    }
                    .min(ceiling);
                    if self.cfg.cap_rule == 4 && bwmax > 1000.0 {
                        let alive_n = (0..n)
                            .filter(|&j| self.lanes[j].alive.load(Relaxed))
                            .count()
                            .max(1) as f64;
                        let mean = (0..n)
                            .filter(|&j| self.lanes[j].alive.load(Relaxed))
                            .map(|j| cap[j])
                            .sum::<f64>()
                            / alive_n;
                        // the cap stays within 10 % of what the lane has delivered (no overshoot into a queue); a lane BELOW the session mean may rise to the mean: lanes of one bottleneck can level up without adding queue (the total is what the shared cut controls), otherwise a lane cut small delivers little, its ceiling stays small and it never recovers
                        cap[i] = cap[i].min((1.1 * bwmax).max(prev_cap).max(
                            if prev_cap < mean && self.cfg.cap_rule == 4 && xmask & 2 == 0 {
                                mean
                            } else {
                                0.0
                            },
                        ));
                    }
                    self.cap_grows.fetch_add(1, Relaxed);
                }
                l.cap_kbit.store(cap[i] as u64, Relaxed);
                l.cap_at_floor.store(cap[i] <= 1.01 * floor_eff, Relaxed); // A1 (metrics only)
            }
            self.cap_lossonly.store(now < lossonly_until, Relaxed); // A1 (metrics only)
            if now < lossonly_until {
                self.cap_lossonly_us.fetch_add(now.duration_since(lo_tick).as_micros() as u64, Relaxed);
            }
            lo_tick = now;
            if self.cfg.cap_rule == 4 {
                // drain probe (BBR's min_rtt idea scaled to our window): a standing queue that outlives the 60 s slots must not become the floor. While some lane has had its queue estimate above the threshold for 3 windows, at most every 10 s the bucket is paced at half the delivered rate for 2 x queue + 2 x srtt (half rate drains a queue of q in 2 q); the minimum ack rtt of the last srtt of the probe is the candidate: near the floor = the queue was ours (the cuts go on), well above = the path rtt moved and the candidate becomes the floor
                match probe {
                    None => {
                        let by_q =
                            (0..n).any(|i| self.lanes[i].alive.load(Relaxed) && w[i].q_run >= 3);
                        // BBR's PROBE_RTT: also unconditionally while a lane is limited and its floor has had no sample at or near it for 10 s (an inflated floor hides the queue, so q stays near 0 and the first trigger never fires)
                        let by_age = xmask & 8 == 0
                            && (0..n).any(|i| {
                                self.lanes[i].alive.load(Relaxed)
                                    && !w[i].slot_unlim
                                    && now.duration_since(w[i].fkeep_t) >= Duration::from_secs(10)
                            });
                        // c3: while the cap shows ineffective cuts (2 in 30 s), probe up to every 2 s to collect path samples; otherwise every 10 s as before
                        while inef_times
                            .front()
                            .is_some_and(|t| now.duration_since(*t) > Duration::from_secs(30))
                        {
                            inef_times.pop_front();
                        }
                        let probe_gap = if xmask & 1048576 != 0 {
                            // c3': only the probe's own evidence raises the rate (guard candidates never move)
                            if now < moved_until {
                                Duration::from_secs(2)
                            } else {
                                Duration::from_secs(10)
                            }
                        } else if xmask & 524288 != 0 && inef_times.len() >= 2 {
                            Duration::from_secs(2)
                        } else {
                            Duration::from_secs(10)
                        };
                        if now.duration_since(last_probe) >= probe_gap
                            && (by_q || by_age)
                            && now >= lossonly_until
                        {
                            let (mut qmax, mut smax) = (0.0f64, 0.0f64);
                            for i in 0..n {
                                if self.lanes[i].alive.load(Relaxed) {
                                    let s = self.lanes[i].rtt_us.load(Relaxed) as f64 / 1000.0;
                                    smax = smax.max(s);
                                    if w[i].fkeep.is_finite() {
                                        qmax = qmax.max((s - w[i].fkeep).max(0.0));
                                    }
                                }
                            }
                            let mut qd = qmax.max(if by_q { 0.0 } else { 200.0 }); // by age the queue is unknown: drain for 400 ms at half rate (a queue of up to 200 ms)
                            if xmask & 4194304 != 0 {
                                // capfix2 length: drain only what can be ours: the cap holds our queue near the threshold, so a queue far above it
                                // (a shared buffer's cross queue, or path wander) is not removed by draining longer
                                let tmax = (0..n)
                                    .filter(|&j| self.lanes[j].alive.load(Relaxed))
                                    .map(|j| self.lanes[j].cap_thr_us.load(Relaxed) as f64 / 1000.0)
                                    .fold(0.0, f64::max);
                                qd = qd.min(tmax.max(10.0));
                            }
                            let d_drain = Duration::from_micros((2.0 * qd * 1000.0) as u64);
                            let sm = Duration::from_micros((smax.max(20.0) * 1000.0) as u64);
                            let plan = d_drain + sm + sm;
                            while drain_log.front().is_some_and(|(t, _)| {
                                now.duration_since(*t) > Duration::from_secs(30)
                            }) {
                                drain_log.pop_front();
                            }
                            let spent: Duration = drain_log.iter().map(|(_, d)| *d).sum();
                            // capfix2 budget: all drains together at most 5 % of the last 30 s (1.5 s), whatever c3' asks
                            if xmask & 2097152 != 0 && spent + plan > Duration::from_millis(1500) {
                                self.cap_drains_budget_skip.fetch_add(1, Relaxed); // one per check (every 0.5 s while held back)
                                if let Some(t) = now.checked_sub(probe_gap) {
                                    last_probe = t + Duration::from_millis(500);
                                    // look again in 0.5 s
                                }
                            } else {
                                drain_log.push_back((now, plan));
                                self.cap_drain_us
                                    .fetch_add(plan.as_micros() as u64, Relaxed);
                                probe = Some((now, now + d_drain + sm, now + plan, false));
                                last_probe = now;
                                self.cap_drains.fetch_add(1, Relaxed);
                            }
                        }
                    }
                    Some((st, from, end, reset)) => {
                        let _ = st;
                        if now >= from && !reset {
                            for l in &self.lanes {
                                l.probe_min.store(u32::MAX, Relaxed);
                                l.probe_max.store(0, Relaxed);
                            }
                            probe = Some((st, from, end, true));
                        }
                        if now >= end {
                            for i in 0..n {
                                let pm = self.lanes[i].probe_min.load(Relaxed);
                                if self.lanes[i].alive.load(Relaxed) && pm != u32::MAX {
                                    let cand = pm as f64 / 1000.0;
                                    self.lanes[i].cap_cand_us.store(pm as u64, Relaxed);
                                    // capfix2 observation: did the RTT hold still in the measuring window (a path that settled) or keep moving (a shared queue)?
                                    let px = self.lanes[i].probe_max.load(Relaxed);
                                    let spread = px.saturating_sub(pm) as u64;
                                    self.lanes[i].cap_drain_spread_us.store(spread, Relaxed);
                                    if spread <= 2 * self.lanes[i].cap_jit_us.load(Relaxed) + 1000 {
                                        self.lanes[i].cap_drains_settled.fetch_add(1, Relaxed);
                                    }
                                    if xmask & 1048576 != 0 {
                                        // c3': the path moved if this candidate differs by > 3 ms from the previous one (or, for the first, from the floor)
                                        let refv = w[i].cring.back().cloned().unwrap_or(w[i].fkeep);
                                        if refv.is_finite() && (cand - refv).abs() > 3.0 {
                                            moved_until = now + Duration::from_secs(30);
                                        }
                                    }
                                    if xmask & 524288 != 0 {
                                        w[i].cring.push_back(cand); // c3
                                        if w[i].cring.len() > 8 {
                                            w[i].cring.pop_front();
                                        }
                                    }
                                    if cand > w[i].fkeep + 5.0 {
                                        w[i].fkeep = cand; // it did not come back down: the path moved, not a queue of ours
                                    }
                                    w[i].q_run = 0;
                                }
                                w[i].fkeep_t = now;
                            }
                            let smax_now = (0..n)
                                .filter(|&j| self.lanes[j].alive.load(Relaxed))
                                .map(|j| self.lanes[j].rtt_us.load(Relaxed) as u64)
                                .max()
                                .unwrap_or(0);
                            probe_quiet_until = now + Duration::from_micros(smax_now.max(20_000));
                            probe = None;
                        }
                    }
                }
            }
            let sum: f64 = cap.iter().sum();
            for (i, l) in self.lanes.iter().enumerate() {
                l.cap_w.store(
                    ((sum * 256.0 / (n as f64 * cap[i])) as usize).clamp(64, 4096),
                    Relaxed,
                );
            }
            let mut want = (sum.min(ceiling) as u64).max(floor_kbit as u64);
            if probe.is_some() {
                let dsum: f64 = (0..n)
                    .map(|i| w[i].bw.iter().cloned().fold(0.0f64, f64::max))
                    .sum();
                if dsum > 1000.0 {
                    want = ((0.5 * dsum) as u64).max(floor_kbit as u64).min(want);
                    // the drain: half of what was delivered
                }
            }
            if want != self.rate_kbit.load(Relaxed) {
                self.rate_kbit.store(want, Relaxed);
            }
            self.room.notify_waiters(); // the allowances were refreshed: a sender that found every lane at its cap for the last tick tries again
            if last_trace.elapsed() >= Duration::from_secs(1) {
                last_trace = Instant::now();
                if std::path::Path::new("/tmp/u2n-trace-cap").exists() {
                    eprintln!("lane_cap {} q/jit/thr/bw {} floor/cand {} drains={} shared={} bucket={}Mbit cuts={} grows={} codel={} icap={}", (0..n).map(|i| format!("L{}={:.0}M", i, cap[i] / 1000.0)).collect::<Vec<_>>().join(" "), self.lanes.iter().map(|l| format!("{:.1}/{:.1}/{:.1}/{}", l.cap_q_us.load(Relaxed) as f64 / 1000.0, l.cap_jit_us.load(Relaxed) as f64 / 1000.0, l.cap_thr_us.load(Relaxed) as f64 / 1000.0, l.cap_bw_kbit.load(Relaxed) / 1000)).collect::<Vec<_>>().join(" "), self.lanes.iter().map(|l| format!("{:.1}/{:.1}", l.cap_floor_us.load(Relaxed) as f64 / 1000.0, l.cap_cand_us.load(Relaxed) as f64 / 1000.0)).collect::<Vec<_>>().join(" "), self.cap_drains.load(Relaxed), self.cap_shared.load(Relaxed), want / 1000, self.cap_cuts.load(Relaxed), self.cap_grows.load(Relaxed), self.iq_codel.load(Relaxed), self.iq_cap.load(Relaxed));
                }
            }
        }
    }

    async fn redial_loop(self: Arc<Self>) {
        let n = self.lanes.len();
        let mut hist: Vec<VecDeque<(u64, u64)>> = vec![VecDeque::new(); n];
        let mut strikes = vec![0u32; n];
        let mut last_redial = vec![0i64; n];
        let mut minute: VecDeque<i64> = VecDeque::new();
        let mut floor_hist: VecDeque<f64> = VecDeque::new(); // -lane-redial-floor: the mean share of the lanes, one value per second, 60 s
        let mut hist5: Vec<VecDeque<i64>> = vec![VecDeque::new(); n]; // per lane: the times of its re-dials in the last 5 minutes
        loop {
            sleep(Duration::from_secs(1)).await;
            let now = mono_ns();
            let mut share: Vec<Option<f64>> = vec![None; n];
            let mut retxb = vec![0u64; n];
            for (i, l) in self.lanes.iter().enumerate() {
                if !l.alive.load(Relaxed) {
                    hist[i].clear();
                    continue;
                }
                if let Some((sh, rb)) = window_share(
                    &mut hist[i],
                    (l.d_bretx.load(Relaxed), l.d_bsent.load(Relaxed)),
                ) {
                    share[i] = Some(sh);
                    retxb[i] = rb;
                }
            }
            let floor = if self.cfg.lane_redial_floor {
                let v: Vec<f64> = share.iter().flatten().copied().collect();
                if !v.is_empty() {
                    floor_hist.push_back(v.iter().sum::<f64>() / v.len() as f64);
                    if floor_hist.len() > 60 {
                        floor_hist.pop_front();
                    }
                }
                let m = if floor_hist.is_empty() {
                    0.0
                } else {
                    floor_hist.iter().sum::<f64>() / floor_hist.len() as f64
                };
                m.max(0.5)
            } else {
                0.0
            };
            let mut weak: Option<(usize, f64, f64)> = None;
            for i in 0..n {
                let Some(sh) = share[i] else {
                    strikes[i] = 0;
                    continue;
                };
                let mut others: Vec<f64> = (0..n)
                    .filter(|&j| j != i)
                    .filter_map(|j| share[j])
                    .collect();
                others.sort_by(|a, b| a.partial_cmp(b).unwrap());
                let med = if others.is_empty() {
                    0.0
                } else {
                    others[others.len() / 2]
                };
                // a standing queue (the cap rule's queue estimate above its threshold) is the cap's to cure, not a reason to throw the lane away; spurious retransmits are already out of the share
                let queued = {
                    let l = &self.lanes[i];
                    let (q, t) = (l.cap_q_us.load(Relaxed), l.cap_thr_us.load(Relaxed));
                    t > 0 && q > t
                };
                let med = med.max(floor); // -lane-redial-floor: a lane must be clearly worse than the line, not only than a median of zero
                if sh > 1.0 && sh > 3.0 * med && retxb[i] >= MIN_RETX_BYTES && !queued {
                    strikes[i] += 1;
                    if strikes[i] >= 2 && weak.map(|w| sh > w.1).unwrap_or(true) {
                        weak = Some((i, sh, med));
                    }
                } else {
                    strikes[i] = 0;
                }
            }
            eprintln!(
                "lane_share {}",
                (0..n)
                    .map(|i| format!(
                        "L{}={}",
                        i,
                        share[i]
                            .map(|x| format!("{x:.2}%"))
                            .unwrap_or_else(|| "-".into())
                    ))
                    .collect::<Vec<_>>()
                    .join(" ")
            );
            while minute
                .front()
                .map(|&t| now - t > 60_000_000_000)
                .unwrap_or(false)
            {
                minute.pop_front();
            }
            if let Some((i, sh, med)) = weak {
                if now - last_redial[i] > 5_000_000_000
                    && minute.len() < 10
                    && self.lanes[i].parked_until.load(Relaxed) <= now
                {
                    let l = &self.lanes[i];
                    eprintln!(
                        "redial lane={} port={} share={:.2}% others_median={:.2}%",
                        i,
                        l.lport.load(Relaxed),
                        sh,
                        med
                    );
                    let lg = libc::linger {
                        l_onoff: 1,
                        l_linger: 0,
                    };
                    let fd = l.fd.load(Relaxed);
                    if fd >= 0 {
                        unsafe {
                            libc::setsockopt(
                                fd,
                                libc::SOL_SOCKET,
                                libc::SO_LINGER,
                                &lg as *const libc::linger as *const libc::c_void,
                                std::mem::size_of::<libc::linger>() as u32,
                            );
                        }
                    }
                    l.kick.notify_waiters();
                    self.redials.fetch_add(1, Relaxed);
                    last_redial[i] = now;
                    minute.push_back(now);
                    strikes[i] = 0;
                    hist[i].clear();
                    // a lane that is re-dialed 3 times within 5 minutes and still qualifies as weak is the path, not the slot: park it for 10 minutes (the weight rule keeps working)
                    hist5[i].push_back(now);
                    // -lane-redial-floor: re-dials more than 120 s apart had a healthy stretch between them (a bad lane is re-dialed again within seconds), so they do not add up to a park
                    let strike_window: i64 = if self.cfg.lane_redial_floor {
                        120_000_000_000
                    } else {
                        300_000_000_000
                    };
                    while hist5[i]
                        .front()
                        .map(|&t| now - t > strike_window)
                        .unwrap_or(false)
                    {
                        hist5[i].pop_front();
                    }
                    if hist5[i].len() >= 3 {
                        l.parked_until.store(now + 600_000_000_000, Relaxed);
                        self.parked_total.fetch_add(1, Relaxed);
                        hist5[i].clear();
                        eprintln!("redial lane={} parked for 10 minutes: 3 re-dials in 5 minutes without cure", i);
                    }
                }
            }
        }
    }

    /// -rate-auto: once per second, from the share of retransmitted bytes over all lanes (tcp_info bytes_retrans / bytes_sent):
    /// share > 2 x target: rate x 0.85; share > target: x 0.97; share < target / 2 and the bucket blocked senders for more than 20% of the
    /// second: + 1% of MAX; otherwise hold. Clamped to MIN..MAX. With -pacing-total the per-socket caps follow at 1.2 x rate / lanes.
    async fn rate_auto_loop(self: Arc<Self>) {
        let (min, max) = self.cfg.rate_auto.unwrap();
        let n = self.lanes.len();
        let mut prev = vec![(0u64, 0u64); n];
        let mut prev_blocked = 0u64;
        let mut clean_run = 0u32;
        let t0 = Instant::now();
        loop {
            sleep(Duration::from_millis(500)).await;
            let (mut ds, mut dr, mut up) = (0u64, 0u64, 0);
            for (i, l) in self.lanes.iter().enumerate() {
                if !l.alive.load(Relaxed) {
                    continue;
                }
                up += 1;
                let (s_now, r_now) = (l.d_bsent.load(Relaxed), l.d_bretx.load(Relaxed));
                if s_now >= prev[i].0 && r_now >= prev[i].1 {
                    ds += s_now - prev[i].0;
                    dr += r_now - prev[i].1;
                }
                prev[i] = (s_now, r_now);
            }
            let blocked = self.bucket_blocked_ns.load(Relaxed);
            let binding = (blocked - prev_blocked) as f64 / 1e9;
            prev_blocked = blocked;
            let cur = self.rate_kbit.load(Relaxed);
            let share = if ds > 50_000 {
                dr as f64 / ds as f64 * 100.0
            } else {
                f64::NAN
            };
            let next = if up > 0 && share.is_finite() {
                auto_next(
                    cur,
                    share,
                    self.cfg.loss_target,
                    binding * 2.0,
                    min,
                    max,
                    clean_run,
                )
            } else {
                cur
            };
            if share.is_finite() {
                clean_run = if share <= self.cfg.loss_target {
                    clean_run + 1
                } else {
                    0
                };
            }
            if next != cur {
                self.rate_kbit.store(next, Relaxed);
                self.ra_changes.fetch_add(1, Relaxed);
                self.ra_min.fetch_min(next, Relaxed);
                self.ra_max.fetch_max(next, Relaxed);
                if self.cfg.pacing > 0 {
                    let per = (next as f64 * 125.0 * 1.2 / n as f64).min(u32::MAX as f64) as u32;
                    for l in &self.lanes {
                        let fd = l.fd.load(Relaxed);
                        if fd >= 0 {
                            unsafe {
                                libc::setsockopt(
                                    fd,
                                    libc::SOL_SOCKET,
                                    47,
                                    &per as *const u32 as *const libc::c_void,
                                    4,
                                );
                            }
                        }
                    }
                }
            }
            eprintln!("rate_trace t={:.0}s rate={}Mbit share={:.2}% sent_MB={:.1} binding={:.2} lanes_up={}", t0.elapsed().as_secs_f64(), next / 1000, if share.is_finite() { share } else { -1.0 }, ds as f64 / 1e6, binding, up);
        }
    }

    /// client: the server answered with its session epoch. A different one means a new server session (restart, expiry): reset once.
    async fn on_epoch(&self, e: u64) {
        loop {
            let old = self.epoch_seen.load(Relaxed);
            if old == e {
                return;
            }
            if self
                .epoch_seen
                .compare_exchange(old, e, Relaxed, Relaxed)
                .is_err()
            {
                continue;
            }
            if old != 0 {
                self.resets.fetch_add(1, Relaxed);
                // frames kept for replay (-lossless ring, frames parked for a missing lane) belong to the old server session: their sequence
                // numbers mean nothing to the new one, so they must not be replayed into it
                for l in &self.lanes {
                    l.ring.lock().unwrap().clear();
                    l.pending.lock().unwrap().clear();
                    // frames waiting in the channel of a lane that is not connected (its writer is not running, so it cannot see the reset)
                    if let Ok(mut g) = l.rxs.try_lock() {
                        while g.0.try_recv().is_ok() {}
                        while g.1.try_recv().is_ok() {}
                        l.qlen.store(0, Relaxed);
                    }
                }
                self.seq.store(self.cfg.seq_start, Relaxed);
                self.reset_gen.fetch_add(1, Relaxed);
                let _ = self.rtx.send(Msg::Reset).await;
            }
            return;
        }
    }

    /// -lane-rest: BBR drops a lane to 4 packets for ~200 ms when its min-RTT is 10 s old, unless the connection is idle at that moment.
    /// The timer is observable: tcp_bbr_info.bbr_min_rtt (TCP_CC_INFO, optname 26) changes whenever it restarts. A lane rests from
    /// stamp + 10 s - 80 ms until it is drained (nothing unacked or unsent) and past stamp + 10 s + 10 ms; at most 400 ms; one lane at a time.
    fn lane_rest_step(&self, l: &Lane, fd: i32, now: i64, unacked: u32, notsent: u32) {
        let mut cc = [0u8; 20];
        let mut cl = cc.len() as u32;
        let r = unsafe {
            libc::getsockopt(
                fd,
                libc::IPPROTO_TCP,
                26,
                cc.as_mut_ptr() as *mut libc::c_void,
                &mut cl,
            )
        };
        if r == 0 && cl >= 12 {
            let min_rtt = u32::from_ne_bytes([cc[8], cc[9], cc[10], cc[11]]);
            if min_rtt != l.cc_min.swap(min_rtt, Relaxed) || l.stamp.load(Relaxed) == 0 {
                l.stamp.store(now, Relaxed);
            }
        }
        let stamp = l.stamp.load(Relaxed);
        const T: i64 = 10_000_000_000;
        // judge the last rest 2 s after its release
        let rel = l.rest_rel.load(Relaxed);
        if rel != 0 && now - rel > 2_000_000_000 {
            if l.cw4_episodes.load(Relaxed) > l.rest_ep.load(Relaxed) {
                self.rest_bad.fetch_add(1, Relaxed);
            } else {
                self.rest_ok.fetch_add(1, Relaxed);
            }
            l.rest_rel.store(0, Relaxed);
        }
        if l.resting.load(Relaxed) {
            let t0 = l.rest_t0.load(Relaxed);
            let drained = unacked == 0 && notsent == 0;
            if (drained && now >= l.rest_due.load(Relaxed) + T + 10_000_000)
                || now - t0 > 400_000_000
            {
                l.resting.store(false, Relaxed);
                self.rest_ms
                    .fetch_add(((now - t0) / 1_000_000) as u64, Relaxed);
                l.rest_rel.store(now, Relaxed);
                l.rest_ep.store(l.cw4_episodes.load(Relaxed), Relaxed);
            }
        } else if stamp != 0
            && now >= stamp + T - 80_000_000
            && now < stamp + T + 300_000_000
            && !self.lanes.iter().any(|o| o.resting.load(Relaxed))
        {
            l.resting.store(true, Relaxed);
            l.rest_due.store(stamp, Relaxed);
            l.rest_t0.store(now, Relaxed);
            self.rests.fetch_add(1, Relaxed);
        }
    }

    /// reader side of the intake: fast-path datagrams go straight out; the rest wait in the queue (never blocks the reader)
    async fn intake(&self, p: &[u8], chan: u8) {
        self.intake_clk(p, chan, &mut Clk::default()).await
    }

    /// `intake` for a receive batch: the datagrams of one batch share one clock read (`clk`, made stale by any wait)
    async fn intake_clk(&self, p: &[u8], chan: u8, clk: &mut Clk) {
        self.wg_in.fetch_add(1, Relaxed);
        if self.cfg.intake.is_zero()
            || p.len() > MAX_DATAGRAM
            || (self.cfg.fast > 0 && p.len() <= self.cfg.fast)
        {
            self.send_wait_clk(p, chan, clk).await;
            return;
        }
        let cap = (16usize << 20).min(if self.rated() {
            self.rate_kbit.load(Relaxed) as usize * 125 / 4
        } else {
            16 << 20
        }); // 250 ms of the current rate, or 16 MB
        if !self.iq_reserve(p.len(), cap) {
            return;
        }
        let mut v = self.frame();
        v.extend_from_slice(p);
        self.iq.lock().unwrap().push_back((clk.ns(), v, chan));
        self.iq_wake.notify_one();
    }

    /// the same as `intake`, for callers that cannot await (the relay's re-framer runs inside another session's reorder task): fast and
    /// unqueued datagrams are sent without waiting (dropped when every lane is full), the rest join the intake queue
    fn intake_nowait(&self, p: &[u8], chan: u8) {
        if self.cfg.intake.is_zero()
            || p.len() > MAX_DATAGRAM
            || (self.cfg.fast > 0 && p.len() <= self.cfg.fast)
        {
            if self.rated() {
                self.bucket_take(p.len() + HDR, true); // counted against the destination's bucket, never waits here
            }
            if p.len() <= MAX_DATAGRAM {
                if self.cfg.fast > 0 && p.len() <= self.cfg.fast {
                    self.send(p, chan);
                } else if !self.try_send_normal(p, chan) {
                    self.drops.fetch_add(1, Relaxed);
                }
            } else {
                self.oversize.fetch_add(1, Relaxed);
            }
            return;
        }
        let cap = (16usize << 20).min(if self.rated() {
            self.rate_kbit.load(Relaxed) as usize * 125 / 4
        } else {
            16 << 20
        });
        if !self.iq_reserve(p.len(), cap) {
            return;
        }
        let mut v = self.frame();
        v.extend_from_slice(p);
        self.iq.lock().unwrap().push_back((mono_ns(), v, chan));
        self.iq_wake.notify_one();
    }

    /// reserve `len` bytes of the intake queue (cap: its byte limit): one atomic step, so concurrent callers can never take the queue past the cap
    /// (0.1.2-obs A3; before it a load-then-add let the peak overshoot by a few datagrams); counts the refusal and notes the window peak
    fn iq_reserve(&self, len: usize, cap: usize) -> bool {
        match self
            .iq_bytes
            .try_update(Relaxed, Relaxed, |b| (b + len <= cap).then_some(b + len))
        {
            Ok(prev) => {
                self.iq_peak.note((prev + len) as u64);
                true
            }
            Err(_) => {
                self.iq_cap.fetch_add(1, Relaxed);
                false
            }
        }
    }

    /// every 5 s (poll_lanes): roll the A3 window peaks; the all-time intake peak takes the window that ends
    fn roll_windows(&self) {
        let p = self.iq_peak.roll();
        self.iq_peak_all.fetch_max(p as usize, Relaxed);
        self.iq_sojourn_max.roll();
    }

    /// the all-time intake peak in bytes (the slots not yet rolled included)
    fn iq_peak_all_now(&self) -> u64 {
        (self.iq_peak_all.load(Relaxed) as u64).max(self.iq_peak.get())
    }

    /// dispatcher: takes the head of the intake queue, CoDel decides whether to drop it (RFC 8289: target = -intake-delay, interval 100 ms), then bucket + send_wait
    async fn dispatcher(self: Arc<Self>) {
        let target = self.cfg.intake.as_nanos() as i64;
        let mut cd = Codel::new(target);
        let mut clk = Clk::default(); // read once per wake; again after a wait, and every 16 datagrams of a long run
        let mut run = 0u32;
        loop {
            let head = self.iq.lock().unwrap().pop_front();
            let Some((arr, v, chan)) = head else {
                self.iq_wake.notified().await;
                clk.stale();
                continue;
            };
            self.iq_bytes.fetch_sub(v.len(), Relaxed);
            run += 1;
            if run.is_multiple_of(16) {
                clk.stale();
            }
            let now = clk.ns().max(arr); // a reading shared by a run can predate a stamp the reader made since: never a negative sojourn
            if self.cfg.rtt_auto {
                let rtt_ns = 1000 * self.max_rtt_us.load(Relaxed) as i64;
                cd.interval = if self.cfg.codel_interval_auto
                    && !(self.cfg.connect_udp.is_empty() && self.cfg.listen_udp.is_empty())
                {
                    (2 * rtt_ns).max(20_000_000) // D13b: answer a burst within about one round trip
                } else {
                    (100_000_000i64).max(5 * rtt_ns)
                };
            }
            let sojourn = now - arr;
            self.iq_sojourn_max.note(sojourn as u64); // A3: the only per-packet addition of 0.1.2-obs (one Relaxed fetch_max)
            let empty = self.iq.lock().unwrap().is_empty();
            const B: [i64; 9] = [
                1_000_000,
                2_000_000,
                5_000_000,
                10_000_000,
                20_000_000,
                50_000_000,
                100_000_000,
                200_000_000,
                500_000_000,
            ];
            self.iq_hist[B.iter().position(|&b| sojourn < b).unwrap_or(9)].fetch_add(1, Relaxed);
            if cd.drop_head(now, sojourn, empty) {
                self.iq_codel.fetch_add(1, Relaxed);
            } else {
                self.send_wait_clk(&v, chan, &mut clk).await;
            }
            self.fpool.lock().unwrap().push(v);
        }
    }

    /// every 25 ms: read TCP_INFO of each live lane (lane-state counters, RTT, queue limit from the pacing rate)
    async fn poll_lanes(self: Arc<Self>) {
        let mut last_roll = Instant::now();
        loop {
            sleep(LANE_POLL).await;
            if last_roll.elapsed() >= Duration::from_secs(5) {
                last_roll = Instant::now();
                self.roll_windows();
            }
            for l in &self.lanes {
                let fd = l.fd.load(Relaxed);
                if fd < 0 || !l.alive.load(Relaxed) {
                    continue;
                }
                let mut buf = [0u8; 256];
                let mut len = buf.len() as u32;
                let r = unsafe {
                    libc::getsockopt(
                        fd,
                        libc::IPPROTO_TCP,
                        11,
                        buf.as_mut_ptr() as *mut libc::c_void,
                        &mut len,
                    )
                }; // TCP_INFO
                if r != 0 || len < 104 {
                    continue;
                }
                let u32at =
                    |o: usize| u32::from_ne_bytes([buf[o], buf[o + 1], buf[o + 2], buf[o + 3]]);
                let (ca, rtt, total) = (buf[1], u32at(68), u32at(100)); // tcpi_ca_state: 0 open, 1 disorder, 2 cwr, 3 recovery, 4 loss
                let unacked = u32at(24); // offsets from linux/tcp.h on this kernel
                {
                    // lane-state counters: episodes with a congestion window of 4 packets or less while data is outstanding, and entries into Recovery / Loss
                    let (cwnd, now) = (u32at(80), mono_ns());
                    let low = cwnd <= 4 && unacked > 0;
                    let since = l.cw4_since.load(Relaxed);
                    if low && since == 0 {
                        l.cw4_since.store(now, Relaxed);
                    } else if !low && since != 0 {
                        l.cw4_episodes.fetch_add(1, Relaxed);
                        l.cw4_longest_ns.fetch_max((now - since) as u64, Relaxed);
                        let t0 = self.first_tx.load(Relaxed);
                        eprintln!(
                            "cwnd4 lane={} start={:.2}s dur={}ms",
                            l.idx,
                            (since - t0) as f64 / 1e9,
                            (now - since) / 1_000_000
                        );
                        l.cw4_since.store(0, Relaxed);
                        l.stamp.store(now, Relaxed);
                    }
                    let pc = l.ca_prev.load(Relaxed);
                    if ca == 4 && pc != 4 {
                        l.loss_entries.fetch_add(1, Relaxed);
                    }
                    if ca == 3 && pc < 3 {
                        l.recov_entries.fetch_add(1, Relaxed);
                    }
                    l.ca_prev.store(ca, Relaxed);
                    if self.cfg.lane_rest && self.cfg.cc == "bbr" {
                        let notsent = if len >= 148 { u32at(144) } else { 0 };
                        self.lane_rest_step(l, fd, now, unacked, notsent);
                    }
                }
                l.last_retrans.store(total, Relaxed);
                l.rtt_us.store(rtt, Relaxed);
                if len >= 192 {
                    let u64at = |o: usize| {
                        u64::from_ne_bytes([
                            buf[o],
                            buf[o + 1],
                            buf[o + 2],
                            buf[o + 3],
                            buf[o + 4],
                            buf[o + 5],
                            buf[o + 6],
                            buf[o + 7],
                        ])
                    };
                    l.d_back.store(u64at(120), Relaxed);
                    l.d_busy.store(u64at(168) / 1000, Relaxed);
                    l.d_rwnd.store(u64at(176) / 1000, Relaxed);
                    l.d_sndl.store(u64at(184) / 1000, Relaxed);
                    l.d_dr.store(u64at(160), Relaxed);
                    l.d_pr.store(u64at(104), Relaxed);
                    l.d_cw.store(u32at(80) as u64, Relaxed);
                    l.d_ua.store(unacked as u64, Relaxed);
                    l.d_ca.store(ca as u64, Relaxed);
                    l.d_ns
                        .store(if len >= 148 { u32at(144) as u64 } else { 0 }, Relaxed);
                }
                if self.cfg.lossless && len >= 128 {
                    let acked = u64::from_ne_bytes([
                        buf[120], buf[121], buf[122], buf[123], buf[124], buf[125], buf[126],
                        buf[127],
                    ]);
                    let mut ring = l.ring.lock().unwrap();
                    let mut pool = l.fpool.lock().unwrap();
                    while ring.front().map(|f| f.0 <= acked).unwrap_or(false) {
                        let (_, fr) = ring.pop_front().unwrap();
                        if pool.len() < 8192 {
                            pool.push(fr);
                        }
                    }
                }
                if len >= 216 {
                    let u64at = |o: usize| {
                        u64::from_ne_bytes([
                            buf[o],
                            buf[o + 1],
                            buf[o + 2],
                            buf[o + 3],
                            buf[o + 4],
                            buf[o + 5],
                            buf[o + 6],
                            buf[o + 7],
                        ])
                    };
                    l.d_bsent.store(u64at(200), Relaxed);
                    l.d_bretx.store(u64at(208), Relaxed);
                }
                if len >= 112 && (!self.cfg.queue_ms.is_zero() || !self.cfg.lowat_ms.is_zero()) {
                    let pr = u64::from_ne_bytes([
                        buf[104], buf[105], buf[106], buf[107], buf[108], buf[109], buf[110],
                        buf[111],
                    ]);
                    let dr = if len >= 168 {
                        u64::from_ne_bytes([
                            buf[160], buf[161], buf[162], buf[163], buf[164], buf[165], buf[166],
                            buf[167],
                        ])
                    } else {
                        0
                    };
                    let old = l.dr_ewma.load(Relaxed);
                    let ew = if dr == 0 {
                        old
                    } else if old == 0 {
                        dr
                    } else {
                        (old * 7 + dr * 3) / 10
                    }; // EWMA 0.3
                    l.dr_ewma.store(ew, Relaxed);
                    // BBR's pacing rate sits far above a lane's real share when the bucket limits the total: use the delivery rate, never more than the pacing rate
                    let rate = (if ew > 0 && pr > 0 {
                        ew.min(pr)
                    } else if ew > 0 {
                        ew
                    } else {
                        pr
                    }) as f64; // bytes per second
                    if rate > 0.0 {
                        if !self.cfg.queue_ms.is_zero() {
                            let frames = (rate * self.cfg.queue_ms.as_secs_f64() / 1400.0) as usize;
                            l.cap.store(frames.clamp(4, 1024), Relaxed);
                        }
                        if !self.cfg.lowat_ms.is_zero() {
                            let want = ((rate * self.cfg.lowat_ms.as_secs_f64()) as i64)
                                .clamp(4 << 10, 256 << 10)
                                as u64;
                            let cur = l.lowat_cur.load(Relaxed);
                            if cur == 0 || (want as f64 - cur as f64).abs() > 0.25 * cur as f64 {
                                setsockopt_int(fd, libc::IPPROTO_TCP, 25, want as i32);
                                l.lowat_cur.store(want, Relaxed);
                            }
                        }
                    }
                }
            }
            if self.cfg.rtt_auto || (!self.cfg.udpbuf_ms.is_zero() && self.cfg.intake.is_zero()) {
                let mut mx = 0u64;
                let mut sum = 0u64;
                for l in &self.lanes {
                    if l.alive.load(Relaxed) {
                        mx = mx.max(l.rtt_us.load(Relaxed) as u64);
                        sum += l.d_pr.load(Relaxed);
                    }
                }
                if self.cfg.rtt_auto && mx > 0 {
                    self.max_rtt_us.store(mx, Relaxed);
                    if !self.cfg.wait_set {
                        let all_udp = self
                            .lanes
                            .iter()
                            .filter(|l| l.alive.load(Relaxed))
                            .all(|l| l.transport.load(Relaxed) == 3);
                        if self.cfg.udp_wait_auto && all_udp {
                            self.wait_ns
                                .store((6 * mx * 1000).clamp(120_000_000, 500_000_000), Relaxed);
                        } else {
                            self.wait_ns
                                .store((8 * mx * 1000).clamp(500_000_000, 1_000_000_000), Relaxed);
                            // floor above the 200-290 ms ProbeRTT stalls
                        }
                    }
                }
                if !self.cfg.udpbuf_ms.is_zero() && self.cfg.intake.is_zero() && sum > 0 {
                    // the kernel doubles SO_RCVBUF and charges ~2300 B for a 1400 B packet: value = budget x 0.82 (2 x value x 1400/2300 = budget), so the queue holds the time asked for
                    let want = ((sum as f64 * self.cfg.udpbuf_ms.as_secs_f64() * 0.82) as usize)
                        .clamp(64 << 10, 16 << 20);
                    let cur = self.ub_cur.load(Relaxed);
                    if cur == 0 || (want as f64 - cur as f64).abs() > 0.25 * cur as f64 {
                        let got = set_udp_bufs(&self.udp, want);
                        self.rcvbuf_local.store(got, Relaxed);
                        self.ub_cur.store(want, Relaxed);
                    }
                }
            }
        }
    }

    /// least loaded live lane (queued frames); `fast` ignores the queue limit
    fn pick(&self, not: Option<usize>, fast: bool) -> Option<&Arc<Lane>> {
        let n = self.lanes.len();
        let start = self.rr.fetch_add(1, Relaxed) % n;
        let mut best: Option<&Arc<Lane>> = None;
        let mut bs = usize::MAX;
        for k in 0..n {
            let l = &self.lanes[(start + k) % n];
            if !l.alive.load(Relaxed) || Some(l.idx) == not || l.resting.load(Relaxed) {
                continue;
            }
            let q = l.qlen.load(Relaxed);
            if !fast && q >= l.cap.load(Relaxed) {
                continue;
            }
            let allow = l.cap_allow.load(Relaxed);
            if !fast
                && allow > 0
                && l.d_bsent
                    .load(Relaxed)
                    .saturating_sub(l.cap_base.load(Relaxed))
                    + q as u64 * 1400
                    > allow
            {
                continue; // the lane's cap for this tick is used up (UDP lane cap rule)
            }
            let w = l.cap_w.load(Relaxed);
            let score = if w == 0 {
                q + l.penalty.load(Relaxed)
            } else {
                (q + l.penalty.load(Relaxed)) * w / 256
            };
            if score < bs {
                best = Some(l);
                bs = score;
                if score == 0 {
                    break;
                }
            }
        }
        best
    }

    /// frames that never reached the kernel of a lane that ended go to the other live lanes (their sequence numbers are taken,
    /// so the receiver would otherwise wait for them until the reorder timeout)
    async fn requeue(&self, l: &Lane) {
        l.alive.store(false, Relaxed); // first: nothing new is queued here from now on (run_lane sets it again for a new connection)
        if self.cfg.lane_redial_wait {
            self.lane_end_n.fetch_add(1, Relaxed);
            self.lane_end_wake.notify_one();
        }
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
        // lossless: frames written to the dead connection that were never acknowledged go first (the kernel may have lost them)
        let unacked: Vec<Vec<u8>> = l.ring.lock().unwrap().drain(..).map(|(_, f)| f).collect();
        if !unacked.is_empty() || !frames.is_empty() {
            let qd: Vec<String> = self
                .lanes
                .iter()
                .filter(|o| o.idx != l.idx && o.alive.load(Relaxed))
                .map(|o| format!("{}:{}", o.idx, o.qlen.load(Relaxed)))
                .collect();
            eprintln!("[lane] lane {}: ended, moving {} queued and {} unacked (lossless ring) frames to the other lanes (their queue depths {})", l.idx, frames.len(), unacked.len(), qd.join(" "));
        }
        for fr in unacked {
            match self.pick(Some(l.idx), true) {
                Some(o) => Self::enqueue(o, fr, true),
                None => Self::enqueue(l, fr, true),
            }
        }
        // subtract what was taken out; a frame another thread queued meanwhile stays counted
        let n = frames.len();
        let _ = l
            .qlen
            .try_update(Relaxed, Relaxed, |v| Some(v.saturating_sub(n)));
        for fr in frames {
            match self.pick(Some(l.idx), true) {
                Some(o) => Self::enqueue(o, fr, false),
                None => Self::enqueue(l, fr, false), // no other lane is up: the lane keeps its backlog for when it comes back (not a drop)
            }
        }
    }

    fn frame(&self) -> Vec<u8> {
        let mut v = self
            .fpool
            .lock()
            .unwrap()
            .pop()
            .unwrap_or_else(|| Vec::with_capacity(2048));
        v.clear();
        v
    }

    /// tell the peer that these sequence numbers will never arrive (the repair gave up on them), so its reorder buffer stops waiting for them
    fn send_skip(&self, l: &Lane, seqs: &[u32]) {
        for chunk in seqs.chunks(256) {
            let mut payload = Vec::with_capacity(chunk.len() * 4);
            for q in chunk {
                payload.extend_from_slice(&q.to_be_bytes());
            }
            let mut fr = self.frame();
            build_frame(&mut fr, &payload, 0, true, CHAN_SKIP);
            let target = match self.pick(None, true) {
                Some(o) => o,
                None => l,
            };
            self.skip_sent.fetch_add(chunk.len() as u64, Relaxed);
            Self::enqueue(target, fr, true);
        }
    }

    fn enqueue(l: &Lane, fr: Vec<u8>, front: bool) {
        if front && l.qlen.load(Relaxed) >= 2048 {
            l.fdrop.fetch_add(1, Relaxed); // the fast path ignores the lane's limit, but not without bound (a stalled lane)
            return;
        }
        l.qlen.fetch_add(1, Relaxed);
        let _ = if front {
            l.ftx.send(fr)
        } else {
            l.ntx.send(fr)
        };
    }

    /// frame one datagram and queue it on the least loaded live lane; drop it when every lane is full
    fn send(&self, p: &[u8], chan: u8) {
        if p.len() > MAX_DATAGRAM {
            self.oversize.fetch_add(1, Relaxed);
            return;
        }
        if self.cfg.fast > 0 && p.len() <= self.cfg.fast {
            // small datagram (ping, ACK, keepalive): no sequence number, front of the least loaded lane, optionally on a second lane too
            let mut fr = self.frame();
            build_frame(&mut fr, p, 0, true, chan);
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
        if !self.try_send_normal(p, chan) {
            self.drops.fetch_add(1, Relaxed);
        }
    }

    /// queue a normal datagram on the least loaded lane; false when every lane is full (nothing is consumed: no sequence number)
    fn try_send_normal(&self, p: &[u8], chan: u8) -> bool {
        let Some(l) = self.pick(None, false) else {
            return false;
        };
        if self.first_tx.load(Relaxed) == 0 {
            let _ = self
                .first_tx
                .compare_exchange(0, mono_ns(), Relaxed, Relaxed);
        }
        let seq = self.seq.fetch_add(1, Relaxed);
        let mut fr = self.frame();
        build_frame(&mut fr, p, seq, false, chan);
        Self::enqueue(l, fr, false);
        true
    }

    /// like send(), but when every lane is full it WAITS for room instead of dropping: the pressure goes back into the kernel's
    /// UDP receive buffer, which is the only place packets are lost (and which is small, so the inner TCP sees it early)
    #[cfg(test)]
    async fn send_wait(&self, p: &[u8], chan: u8) {
        self.send_wait_clk(p, chan, &mut Clk::default()).await
    }

    /// `send_wait` with the caller's clock (`clk.stale()` after any wait here)
    async fn send_wait_clk(&self, p: &[u8], chan: u8, clk: &mut Clk) {
        if p.len() > MAX_DATAGRAM {
            self.oversize.fetch_add(1, Relaxed);
            return;
        }
        if self.cfg.fast > 0 && p.len() <= self.cfg.fast {
            if self.rated() {
                self.bucket_take_at(p.len() + HDR, true, clk.at());
            }
            self.send(p, chan);
            return;
        }
        if self.rated() {
            let w = self.bucket_take_at(p.len() + HDR, false, clk.at());
            if !w.is_zero() {
                self.bucket_blocked_ns
                    .fetch_add(w.as_nanos() as u64, Relaxed);
                sleep(w).await;
                clk.stale();
            }
        }
        loop {
            let notified = self.room.notified();
            tokio::pin!(notified);
            notified.as_mut().enable(); // register before checking, so a wake-up between the check and the wait is not lost
            if self.try_send_normal(p, chan) {
                return;
            }
            notified.await;
            clk.stale();
        }
    }

    /// token bucket at the intake: take `cost` frame bytes. Returns how long the caller must wait (zero when the budget allows it
    /// now); the tokens are reserved, so several senders queue up fairly. Depth = 5 ms of the rate; waits under 1 ms are skipped
    /// (the debt is repaid by the next refill) because timers resolve at 1 ms. `exempt` (fast path) never waits but is counted.
    fn bucket_take(&self, cost: usize, exempt: bool) -> Duration {
        self.bucket_take_at(cost, exempt, Instant::now())
    }

    /// `bucket_take` at a time the caller has read (`now` is never before the bucket's last refill: a later caller with an
    /// earlier reading refills nothing)
    fn bucket_take_at(&self, cost: usize, exempt: bool, now: Instant) -> Duration {
        let rate = self.rate_kbit.load(Relaxed) as f64 * 125.0; // bytes per second
        let depth = rate * 0.005;
        let mut g = self.bucket.lock().unwrap();
        let now = now.max(g.1);
        g.0 = (g.0 + now.duration_since(g.1).as_secs_f64() * rate).min(depth);
        g.1 = now;
        g.0 -= cost as f64;
        if exempt {
            g.0 = g.0.max(-depth);
            return Duration::ZERO;
        }
        if g.0 >= -(rate * 0.001) {
            return Duration::ZERO;
        }
        Duration::from_secs_f64(-g.0 / rate)
    }

    fn deliver(&self, p: &[u8]) {
        let ok = if self.connected {
            self.udp.try_send(p).is_ok()
        } else if let Some(a) = *self.peer.lock().unwrap() {
            self.udp.try_send_to(p, a).is_ok()
        } else {
            true
        };
        if !ok {
            self.udp_out_drop.fetch_add(1, Relaxed);
        }
        self.delivered.fetch_add(1, Relaxed);
    }

    /// with batching, in-order datagrams are collected and written to the UDP socket with one sendmmsg while the reorder lock is held
    /// a payload that went through the reorder buffer is stored as `datagram ++ [channel]`
    fn deliver_framed(&self, p: &[u8]) {
        let (body, chan) = (&p[..p.len() - 1], p[p.len() - 1]);
        if chan == 0 {
            self.deliver(body);
        } else {
            self.deliver_chan(chan, body);
        }
    }

    /// a datagram for channel != 0: on a client, out of the local port of that channel (to where the site's WireGuard last sent from);
    /// on the relay, through the route table into the destination site's session (its own bucket, intake queue, scheduler and sequence numbers)
    fn deliver_chan(&self, chan: u8, body: &[u8]) {
        if let Some(relay) = self.relay.get() {
            let Some(&me) = self.site.get() else {
                return;
            };
            if chan >= DYN_FIRST {
                // an away device of this site: out of the device port it came in on, to its address
                let ent = relay
                    .devs
                    .lock()
                    .unwrap()
                    .by_chan
                    .get(&(me, chan))
                    .map(|(a, dp)| (*a, dp.clone()));
                match ent {
                    Some((addr, dp)) => {
                        if dp.sock.try_send_to(body, addr).is_ok() {
                            dp.tx_pk.fetch_add(1, Relaxed);
                            dp.tx_bytes.fetch_add(body.len() as u64, Relaxed);
                        }
                    }
                    None => {
                        relay.no_route.fetch_add(1, Relaxed);
                    }
                }
                self.delivered.fetch_add(1, Relaxed);
                return;
            }
            let Some(&(to_site, to_chan)) = relay.snapshot().routes.get(&(me, chan)) else {
                relay.no_route.fetch_add(1, Relaxed);
                return;
            };
            let dest = relay.current.lock().unwrap().get(&to_site).cloned();
            match dest {
                // a destination session whose lanes are all down is a site that is not connected (its old session lingers until it idles out)
                Some(d) if d.lanes.iter().any(|l| l.alive.load(Relaxed)) => {
                    relay.fwd.fetch_add(1, Relaxed);
                    d.intake_nowait(body, to_chan);
                }
                _ => {
                    relay.route_down.fetch_add(1, Relaxed);
                }
            }
            self.delivered.fetch_add(1, Relaxed);
            return;
        }
        if chan >= DYN_FIRST {
            self.deliver_device(chan, body);
            return;
        }
        let cs = self.chan_socks.lock().unwrap().get(&chan).cloned();
        match cs {
            Some(cs) => {
                let to = *cs.last.lock().unwrap();
                match to {
                    Some(a) if cs.sock.try_send_to(body, a).is_ok() => {}
                    _ => {
                        self.udp_out_drop.fetch_add(1, Relaxed);
                    }
                }
                self.delivered.fetch_add(1, Relaxed);
            }
            None => {
                self.chan_drop.fetch_add(1, Relaxed);
            }
        }
    }

    /// client side, dynamic channel (an away device behind the relay): one local UDP socket per channel, created on first use, connected to
    /// `-device-forward` (the site's WireGuard); to WireGuard every device is a different source port, so its own roaming handles a device that moves
    fn deliver_device(&self, chan: u8, body: &[u8]) {
        let Some(fwd) = self.cfg.device_forward.clone() else {
            self.chan_drop.fetch_add(1, Relaxed);
            return;
        };
        let now = mono_ns();
        let existing = self.dyn_socks.lock().unwrap().get(&chan).cloned();
        let ds = match existing {
            Some(d) => d,
            None => {
                let Some(me) = self.me.get().and_then(|w| w.upgrade()) else {
                    return;
                };
                let std_sock = match std::net::UdpSocket::bind("127.0.0.1:0")
                    .and_then(|x| x.connect(fwd.as_str()).map(|_| x))
                    .and_then(|x| x.set_nonblocking(true).map(|_| x))
                {
                    Ok(x) => x,
                    Err(_) => {
                        self.chan_drop.fetch_add(1, Relaxed);
                        return;
                    }
                };
                let Ok(sock) = UdpSocket::from_std(std_sock) else {
                    return;
                };
                let sock = Arc::new(sock);
                let ds = Arc::new(DynSock {
                    sock: sock.clone(),
                    last: AtomicI64::new(now),
                });
                self.dyn_socks.lock().unwrap().insert(chan, ds.clone());
                let (ds2, me2) = (ds.clone(), me.clone());
                let h = tokio::spawn(async move {
                    let mut buf = vec![0u8; 65536];
                    while let Ok(n) = ds2.sock.recv(&mut buf).await {
                        ds2.last.store(mono_ns(), Relaxed);
                        me2.intake(&buf[..n], chan).await;
                    }
                });
                me.tasks.lock().unwrap().push(h.abort_handle());
                ds
            }
        };
        ds.last.store(now, Relaxed);
        // straight on the descriptor: a socket created a moment ago is not yet marked writable by the runtime, and try_send would refuse the first datagrams
        let r = unsafe {
            libc::send(
                ds.sock.as_raw_fd(),
                body.as_ptr() as *const libc::c_void,
                body.len(),
                libc::MSG_DONTWAIT,
            )
        };
        if r < 0 {
            self.udp_out_drop.fetch_add(1, Relaxed);
        }
        self.delivered.fetch_add(1, Relaxed);
    }

    fn emit(&self, pool: &mut Vec<Vec<u8>>, out: &mut Vec<Vec<u8>>, p: Vec<u8>) {
        if self.cfg.batch > 1 {
            out.push(p);
        } else {
            self.deliver_framed(&p);
            if pool.len() < 8192 {
                pool.push(p);
            }
            self.recycle(pool);
        }
    }

    fn drain_out(&self, out: &mut Vec<Vec<u8>>, pool: &mut Vec<Vec<u8>>) {
        if out.is_empty() {
            return;
        }
        if out.len() == 1 || out.iter().any(|p| p[p.len() - 1] != 0) {
            for p in out.iter() {
                self.deliver_framed(p); // a single datagram, or channels other than 0 among them: one by one, in order
            }
        } else {
            self.send_many(out);
        }
        for v in out.drain(..) {
            if pool.len() < 8192 {
                pool.push(v);
            }
        }
        self.recycle(pool);
    }

    /// hand the reorder task's spent payload buffers back to the shared pool the lane readers draw from (one lock per batch)
    fn recycle(&self, pool: &mut Vec<Vec<u8>>) {
        if pool.len() >= 32 {
            let mut f = self.fpool.lock().unwrap();
            let room = 8192usize.saturating_sub(f.len());
            let k = pool.len().min(room);
            let at = pool.len() - k;
            f.extend(pool.drain(at..));
            pool.clear();
        }
    }

    /// -udp-gso: runs of equal-sized datagrams (each stored as `datagram ++ [channel]`) go out as ONE message with a UDP_SEGMENT control message, the kernel
    /// splits them (on loopback and on NICs with UDP GSO this is one skb instead of one per datagram). Returns false if it could not be used.
    fn send_many_gso(&self, out: &[Vec<u8>]) -> bool {
        const SOL_UDP: i32 = 17;
        const UDP_SEGMENT: i32 = 103;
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
                _ => return false,
            }
        }
        // runs of equal length, at most 64 segments and 60,000 bytes
        let mut runs: Vec<(usize, usize)> = Vec::new(); // (first index, count)
        let mut i = 0;
        while i < out.len() {
            let len = out[i].len() - 1;
            let mut j = i + 1;
            while j < out.len()
                && out[j].len() - 1 == len
                && j - i < 64
                && (j - i + 1) * len <= 60_000
            {
                j += 1;
            }
            runs.push((i, j - i));
            i = j;
        }
        let mut iov: Vec<libc::iovec> = out
            .iter()
            .map(|p| libc::iovec {
                iov_base: p.as_ptr() as *mut libc::c_void,
                iov_len: p.len() - 1,
            })
            .collect();
        let space = unsafe { libc::CMSG_SPACE(2) } as usize;
        let mut ctrl: Vec<u64> = vec![0u64; (space / 8 + 1) * runs.len()];
        let words = space / 8 + 1;
        let mut msgs: Vec<libc::mmsghdr> = Vec::with_capacity(runs.len());
        for (k, &(first, count)) in runs.iter().enumerate() {
            let mut h: libc::msghdr = unsafe { std::mem::zeroed() };
            h.msg_iov = &mut iov[first] as *mut libc::iovec;
            h.msg_iovlen = count as _;
            if named {
                h.msg_name = &mut sa as *mut libc::sockaddr_in as *mut libc::c_void;
                h.msg_namelen = std::mem::size_of::<libc::sockaddr_in>() as u32;
            }
            if count > 1 {
                h.msg_control = ctrl[k * words..].as_mut_ptr() as *mut libc::c_void;
                h.msg_controllen = space as _;
                unsafe {
                    let cm = libc::CMSG_FIRSTHDR(&h);
                    (*cm).cmsg_level = SOL_UDP;
                    (*cm).cmsg_type = UDP_SEGMENT;
                    (*cm).cmsg_len = libc::CMSG_LEN(2) as _;
                    *(libc::CMSG_DATA(cm) as *mut u16) = (out[first].len() - 1) as u16;
                }
            }
            msgs.push(libc::mmsghdr {
                msg_hdr: h,
                msg_len: 0,
            });
        }
        let r = unsafe {
            libc::sendmmsg(
                fd,
                msgs.as_mut_ptr(),
                msgs.len() as _,
                libc::MSG_DONTWAIT as _,
            )
        };
        if r < 0 {
            let e = std::io::Error::last_os_error();
            if matches!(
                e.raw_os_error(),
                Some(libc::EIO)
                    | Some(libc::EOPNOTSUPP)
                    | Some(libc::EINVAL)
                    | Some(libc::ENOPROTOOPT)
            ) {
                self.gso_off.store(true, Relaxed); // this kernel/socket cannot do it
            }
            return false;
        }
        let sent: usize = runs.iter().take(r as usize).map(|&(_, c)| c).sum();
        self.delivered.fetch_add(sent as u64, Relaxed);
        true
    }

    fn send_many(&self, out: &[Vec<u8>]) {
        if self.cfg.udp_gso && !self.gso_off.load(Relaxed) && self.send_many_gso(out) {
            return;
        }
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
                        self.deliver_framed(p);
                    }
                    return;
                }
            }
        }
        for chunk in out.chunks(64) {
            let mut iov: Vec<libc::iovec> = chunk
                .iter()
                .map(|p| libc::iovec {
                    iov_base: p.as_ptr() as *mut libc::c_void,
                    iov_len: p.len() - 1,
                })
                .collect(); // the last byte is the channel
            let mut msgs: Vec<libc::mmsghdr> = Vec::with_capacity(chunk.len());
            for i in 0..chunk.len() {
                let mut h: libc::msghdr = unsafe { std::mem::zeroed() };
                h.msg_iov = &mut iov[i] as *mut libc::iovec;
                h.msg_iovlen = 1;
                if named {
                    h.msg_name = &mut sa as *mut libc::sockaddr_in as *mut libc::c_void;
                    h.msg_namelen = std::mem::size_of::<libc::sockaddr_in>() as u32;
                }
                msgs.push(libc::mmsghdr {
                    msg_hdr: h,
                    msg_len: 0,
                });
            }
            let r = unsafe {
                libc::sendmmsg(
                    fd,
                    msgs.as_mut_ptr(),
                    msgs.len() as _,
                    libc::MSG_DONTWAIT as _,
                )
            };
            let sent = if r > 0 { r as usize } else { 0 };
            self.delivered.fetch_add(sent as u64, Relaxed);
        }
    }

    /// the task that owns the reorder buffer: lane readers send (seq, payload) here; it restores the order and delivers
    async fn reorder_task(self: Arc<Self>, mut rx: mpsc::Receiver<Msg>) {
        let mut rb = new_reorder_n(if self.cfg.hold > 0 {
            self.cfg.hold.next_power_of_two().clamp(1024, 1 << 20)
        } else {
            HOLD_SLOTS
        });
        rb.next = self.cfg.seq_start;
        let (mut pk, mut pk_t) = (0u64, Instant::now());
        let mut out: Vec<Vec<u8>> = Vec::new();
        let mut seen_ends = 0u64;
        let mut tick = tokio::time::interval(Duration::from_millis(2));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // the 2 ms tick runs only while a gap can expire (something is held) or a lane-end window is open; with nothing held it would
        // only wake the task 500 times a second (each wake costs clock reads, which are system calls where the vDSO is not used).
        // Idle, the task waits for a message, a lane end (lane_end_wake) or the close of the 1 s rate window.
        let mut ticking = false;
        let win = tokio::time::sleep(Duration::ZERO);
        tokio::pin!(win);
        let mut win_at: Option<Instant> = None; // the deadline `win` is set to
        loop {
            let active = rb.held > 0 || rb.ext_until.is_some();
            if active && !ticking {
                tick.reset(); // the first tick 2 ms from now, as if the tick had been running
            }
            ticking = active;
            let window_due =
                (!active && self.cfg.hold == 0 && pk > 0).then(|| pk_t + Duration::from_secs(1));
            if let Some(d) = window_due.filter(|_| window_due != win_at) {
                win.as_mut().reset(tokio::time::Instant::from_std(d));
                win_at = window_due;
            }
            tokio::select! {
                m = rx.recv() => {
                    let Some(m) = m else { return };
                    let mut clk = Clk::default(); // one clock for the up to 64 messages of this wake
                    if pk == 0 && !ticking && self.cfg.hold == 0 {
                        pk_t = clk.at(); // the rate window starts with the first packet after an idle spell
                    }
                    pk += 1;
                    self.handle(&mut rb, &mut out, m, &mut clk);
                    for _ in 0..63 {
                        match rx.try_recv() {
                            Ok(m2) => self.handle(&mut rb, &mut out, m2, &mut clk),
                            Err(_) => break,
                        }
                    }
                    self.drain_out(&mut out, &mut rb.pool);
                }
                _ = tick.tick(), if ticking => {
                    let _ = self.rate_window(&mut rb, &mut pk, &mut pk_t);
                    self.lane_end_check(&mut rb, &mut seen_ends);
                    self.expire(&mut rb, &mut out);
                    self.drain_out(&mut out, &mut rb.pool);
                }
                _ = &mut win, if window_due.is_some() => {
                    if !self.rate_window(&mut rb, &mut pk, &mut pk_t) {
                        // cannot happen (a timer never fires early), but an elapsed `win` left at the same deadline would make select spin:
                        // look again in 1 ms (win_at stays equal to the due time, so the top of the loop does not re-arm it in the past)
                        win.as_mut().reset(tokio::time::Instant::now() + Duration::from_millis(1));
                    }
                }
                _ = self.lane_end_wake.notified(), if !ticking => {
                    self.lane_end_check(&mut rb, &mut seen_ends);
                }
            }
            self.held.store(rb.held, Relaxed);
        }
    }

    /// the reorder window = 0.5 s of packets at the measured rate (next power of two, 8192..65536), measured over 1 s; it only grows
    /// true when the window closed (or there is none: -hold set)
    fn rate_window(&self, rb: &mut Reorder, pk: &mut u64, pk_t: &mut Instant) -> bool {
        if self.cfg.hold != 0 {
            return true;
        }
        let now = Instant::now();
        let e = now.saturating_duration_since(*pk_t);
        if e >= Duration::from_secs(1) {
            let pps = *pk as f64 / e.as_secs_f64();
            grow_reorder(
                rb,
                ((0.5 * pps) as usize)
                    .next_power_of_two()
                    .clamp(HOLD_SLOTS, 65536),
            );
            *pk = 0;
            *pk_t = now;
            return true;
        }
        false
    }

    /// -lane-redial-wait: a lane ended since the last look: gaps that open within the next three waits wait twice as long
    fn lane_end_check(&self, rb: &mut Reorder, seen_ends: &mut u64) {
        let ends = self.lane_end_n.load(Relaxed);
        if ends != *seen_ends {
            *seen_ends = ends;
            rb.ext_until =
                Some(Instant::now() + Duration::from_nanos(self.wait_ns.load(Relaxed)) * 3);
        }
    }

    /// skip every gap whose wait has run out, in one pass (not one gap per tick)
    fn expire(&self, rb: &mut Reorder, out: &mut Vec<Vec<u8>>) {
        let base = Duration::from_nanos(self.wait_ns.load(Relaxed));
        let mut clk = Clk::default();
        loop {
            let mut wait = base;
            if let Some(u) = rb.ext_until {
                // -lane-redial-wait: a lane ended; the frames it carried are handed over to the other lanes and may arrive late, so a gap that
                // opened before the window closes (the lane end plus three waits; the gap often opens AFTER the lane end, when the frames
                // in flight on the dead connection are found missing) waits twice as long (once)
                if rb.oldest <= u {
                    wait = base * 2;
                }
                if clk.at() > u + base * 2 {
                    rb.ext_until = None;
                }
            }
            if !(rb.held > 0 && clk.at().saturating_duration_since(rb.oldest) > wait) {
                break;
            }
            let before = rb.next;
            self.skip(rb, out, &mut clk);
            if rb.next == before {
                break; // no progress: nothing more to skip
            }
        }
    }

    fn handle(&self, rb: &mut Reorder, out: &mut Vec<Vec<u8>>, m: Msg, clk: &mut Clk) {
        match m {
            Msg::Data(seq, p) => self.push_owned_clk(rb, out, seq, p, clk),
            Msg::Skip(seq) => {
                let d = seq.wrapping_sub(rb.next);
                if d == 0 {
                    self.skipped.fetch_add(1, Relaxed);
                    self.skip_applied.fetch_add(1, Relaxed);
                    note_skipped(rb, seq, 1, clk.at());
                    rb.next = rb.next.wrapping_add(1);
                    self.flush(rb, out, clk);
                } else if d < 0x8000_0000
                    && (d as usize) < rb.slots.len()
                    && rb.slots[(seq as usize) & (rb.slots.len() - 1)].is_none()
                {
                    if rb.dead.len() > 4096 {
                        rb.dead.clear();
                    }
                    rb.dead.insert(seq);
                } // already past (it arrived or was skipped), or beyond the window: nothing to do
            }
            Msg::Reset => {
                for sl in rb.slots.iter_mut() {
                    if let Some(p) = sl.take() {
                        rb.pool.push(p);
                    }
                }
                rb.held = 0;
                rb.dead.clear();
                rb.next = self.cfg.seq_start;
                rb.started = false;
                rb.oldest = clk.at();
            }
        }
    }

    #[cfg(test)]
    fn push_owned(&self, rb: &mut Reorder, out: &mut Vec<Vec<u8>>, seq: u32, p: Vec<u8>) {
        self.push_owned_clk(rb, out, seq, p, &mut Clk::default())
    }

    fn push_owned_clk(
        &self,
        rb: &mut Reorder,
        out: &mut Vec<Vec<u8>>,
        seq: u32,
        p: Vec<u8>,
        clk: &mut Clk,
    ) {
        self.last_rx.store(clk.ns(), Relaxed);
        rb.started = true; // a fresh session expects sequence 0; a session that resumes far ahead is resynchronised below
        loop {
            let d = seq.wrapping_sub(rb.next);
            if d == 0 {
                self.emit(&mut rb.pool, out, p);
                rb.next = rb.next.wrapping_add(1);
                self.flush(rb, out, clk);
                return;
            } else if d >= 0x8000_0000 {
                // arrived after its gap was skipped: still hand it over, WireGuard accepts reordering
                // arrived after its gap was skipped (or a duplicate of a replayed frame): not delivered, so the inner TCP never sees
                // an out-of-order or repeated packet; it counts as one loss, which is what it was
                self.late.fetch_add(1, Relaxed);
                self.late_dropped.fetch_add(1, Relaxed);
                let found = rb
                    .skipped_ranges
                    .iter()
                    .rev()
                    .find(|&&(st, n, _)| seq.wrapping_sub(st) < n)
                    .map(|&(_, _, t)| t.elapsed());
                let b = match found {
                    Some(e) if e < Duration::from_millis(100) => 0,
                    Some(e) if e < Duration::from_millis(250) => 1,
                    Some(e) if e < Duration::from_millis(500) => 2,
                    Some(_) => 3,
                    None => 4,
                };
                self.late_skip[b].fetch_add(1, Relaxed);
                if rb.pool.len() < 8192 {
                    rb.pool.push(p);
                }
                return;
            } else if (d as usize) < rb.slots.len() {
                let i = (seq as usize) & (rb.slots.len() - 1);
                if rb.slots[i].is_some() {
                    self.dup_dropped.fetch_add(1, Relaxed); // already waiting: a duplicate
                    return;
                }
                rb.held += 1;
                rb.at[i] = clk.at();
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
                self.skip(rb, out, clk);
            }
        }
    }

    fn note_hold(&self, d: Duration) {
        let us = d.as_micros() as u64;
        const B: [u64; 9] = [
            1000, 2000, 5000, 10_000, 20_000, 50_000, 100_000, 200_000, 500_000,
        ];
        let i = B.iter().position(|&b| us < b).unwrap_or(9);
        self.hold_hist[i].fetch_add(1, Relaxed);
        self.hold_max_ns.fetch_max(d.as_nanos() as u64, Relaxed);
    }

    fn flush(&self, rb: &mut Reorder, out: &mut Vec<Vec<u8>>, clk: &mut Clk) {
        let now = clk.at();
        loop {
            let i = (rb.next as usize) & (rb.slots.len() - 1);
            match rb.slots[i].take() {
                Some(p) => {
                    rb.held -= 1;
                    self.note_hold(now.saturating_duration_since(rb.at[i]));
                    self.emit(&mut rb.pool, out, p);
                    rb.next = rb.next.wrapping_add(1);
                }
                None => {
                    if !rb.dead.is_empty() && rb.dead.remove(&rb.next) {
                        self.skipped.fetch_add(1, Relaxed);
                        self.skip_applied.fetch_add(1, Relaxed);
                        note_skipped(rb, rb.next, 1, now);
                        rb.next = rb.next.wrapping_add(1);
                        continue;
                    }
                    break;
                }
            }
        }
        if rb.held > 0 {
            // the packets still waiting have been waiting since they arrived, not since now
            for d in 0..rb.slots.len() {
                let i = (rb.next.wrapping_add(d as u32) as usize) & (rb.slots.len() - 1);
                if rb.slots[i].is_some() {
                    rb.oldest = rb.at[i];
                    break;
                }
            }
        }
    }

    /// give up waiting for the missing datagram(s) in front of the oldest held one
    fn skip(&self, rb: &mut Reorder, out: &mut Vec<Vec<u8>>, clk: &mut Clk) {
        if rb.held == 0 {
            return;
        }
        for d in 1..rb.slots.len() {
            let i = (rb.next.wrapping_add(d as u32) as usize) & (rb.slots.len() - 1);
            if rb.slots[i].is_some() {
                self.skipped.fetch_add(d as u64, Relaxed);
                note_skipped(rb, rb.next, d as u32, clk.at());
                rb.next = rb.next.wrapping_add(d as u32);
                break;
            }
        }
        self.flush(rb, out, clk);
    }
}

#[allow(dead_code)]
fn new_reorder() -> Reorder {
    new_reorder_n(HOLD_SLOTS)
}

/// remember a skipped sequence range (bounded) so a late arrival can be matched to it
fn note_skipped(rb: &mut Reorder, start: u32, count: u32, at: Instant) {
    if rb.skipped_ranges.len() >= 1024 {
        rb.skipped_ranges.pop_front();
    }
    rb.skipped_ranges.push_back((start, count, at));
}

fn new_reorder_n(n: usize) -> Reorder {
    let now0 = Instant::now();
    Reorder {
        skipped_ranges: VecDeque::new(),
        dead: std::collections::HashSet::new(),
        next: 0,
        started: false,
        slots: (0..n).map(|_| None).collect(),
        held: 0,
        oldest: now0,
        at: vec![now0; n],
        ext_until: None,
        pool: Vec::new(),
    }
}

/// grow the reorder ring to `n` slots (a power of two), keeping every held packet at its place
fn grow_reorder(rb: &mut Reorder, n: usize) {
    let old = rb.slots.len();
    if n <= old {
        return;
    }
    let mut slots: Vec<Option<Vec<u8>>> = (0..n).map(|_| None).collect();
    let mut at = vec![rb.oldest; n];
    for i in 0..old {
        if let Some(p) = rb.slots[i].take() {
            let d = (i.wrapping_sub(rb.next as usize)) & (old - 1);
            let seq = rb.next.wrapping_add(d as u32) as usize;
            slots[seq & (n - 1)] = Some(p);
            at[seq & (n - 1)] = rb.at[i];
        }
    }
    rb.slots = slots;
    rb.at = at;
}

// ------------------------------------------------------------------ recvmmsg batch
pub static RX_CALLS: AtomicU64 = AtomicU64::new(0); // recvmmsg calls that returned something
pub static RX_MSGS: AtomicU64 = AtomicU64::new(0); // messages those calls returned (one per skb handed up)
pub static RX_SEGS: AtomicU64 = AtomicU64::new(0); // datagrams in them (with UDP_GRO one message holds several)
pub static TX_CALLS: AtomicU64 = AtomicU64::new(0); // sendmmsg calls of the UDP lanes
pub static TX_EAGAIN: AtomicU64 = AtomicU64::new(0); // sendmmsg answers WouldBlock: the writer waits for the socket and retries the tail
pub static TX_SHORT: AtomicU64 = AtomicU64::new(0); // sendmmsg took fewer messages than offered: the writer retries the tail
pub static TX_ERR: AtomicU64 = AtomicU64::new(0); // sendmmsg failed with another error (or took none): the rest of the batch is dropped
static CC_WARNED: AtomicBool = AtomicBool::new(false); // the congestion-control warning is printed once, not per lane
pub static REORDER_ADAPT: AtomicBool = AtomicBool::new(false); // -lane-reorder-adapt 1 (0.0.59)
pub static SLID_REPAIR: AtomicBool = AtomicBool::new(true); // -lane-slid-repair 0|1 (attribution switch)
pub static PROBE_RUN: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(512); // -lane-probe-run N (attribution switch)
pub static TAIL_REPAIR: AtomicBool = AtomicBool::new(false); // -lane-tail-repair 1 (0.0.58): a datagram that slid out of the ack window unjudged is judged lost and repaired
pub static TX_MSGS: AtomicU64 = AtomicU64::new(0); // messages in them (a UDP_SEGMENT run is one)
pub static TX_DGRAMS: AtomicU64 = AtomicU64::new(0); // datagrams in them

const SOL_UDP: i32 = 17;
const UDP_GRO: i32 = 104;
const CTRL_WORDS: usize = 8; // 64 bytes of control data per message: room for the UDP_GRO cmsg

/// ask the kernel to hand up coalesced bursts of equal-size datagrams as one message with a UDP_GRO cmsg (the segment size); false = refused (old kernel)
fn enable_gro(fd: i32) -> bool {
    let one: libc::c_int = 1;
    unsafe {
        libc::setsockopt(
            fd,
            SOL_UDP,
            UDP_GRO,
            &one as *const _ as *const libc::c_void,
            std::mem::size_of::<libc::c_int>() as u32,
        ) == 0
    }
}

struct RecvBatch {
    bufs: Vec<Vec<u8>>,
    iov: Vec<libc::iovec>,
    msgs: Vec<libc::mmsghdr>,
    addrs: Vec<libc::sockaddr_storage>,
    ctrl: Vec<u64>, // CTRL_WORDS per message, only with gro
    gsz: Vec<u16>,  // per message: segment size from the UDP_GRO cmsg, 0 = one datagram
    gro: bool,
}

// the raw pointers inside point into this struct's own heap buffers and the struct is used by one task at a time
unsafe impl Send for RecvBatch {}

/// the datagrams of one received message: the whole buffer, or its UDP_GRO segments
struct Segs<'a> {
    b: &'a [u8],
    sz: usize,
}

impl<'a> Iterator for Segs<'a> {
    type Item = &'a [u8];
    fn next(&mut self) -> Option<&'a [u8]> {
        if self.b.is_empty() {
            return None;
        }
        let n = if self.sz == 0 {
            self.b.len()
        } else {
            self.sz.min(self.b.len())
        };
        let (h, t) = self.b.split_at(n);
        self.b = t;
        Some(h)
    }
}

impl RecvBatch {
    fn new(n: usize) -> Box<RecvBatch> {
        RecvBatch::with_gro(n, None)
    }

    /// `gro_fd`: the socket these messages will be read from; with Some(fd) UDP_GRO is switched on for it (if the kernel accepts it) and the buffers are sized for coalesced messages
    fn with_gro(n: usize, gro_fd: Option<i32>) -> Box<RecvBatch> {
        let gro = gro_fd.map(enable_gro).unwrap_or(false);
        let size = if gro { 65535 } else { 16384 };
        let mut rb = Box::new(RecvBatch {
            bufs: (0..n).map(|_| vec![0u8; size]).collect(),
            iov: Vec::new(),
            msgs: Vec::new(),
            addrs: vec![unsafe { std::mem::zeroed() }; n],
            ctrl: if gro {
                vec![0u64; CTRL_WORDS * n]
            } else {
                Vec::new()
            },
            gsz: vec![0u16; n],
            gro,
        });
        for i in 0..n {
            rb.iov.push(libc::iovec {
                iov_base: rb.bufs[i].as_mut_ptr() as *mut libc::c_void,
                iov_len: size,
            });
        }
        for i in 0..n {
            let mut h: libc::msghdr = unsafe { std::mem::zeroed() };
            h.msg_iov = &mut rb.iov[i] as *mut libc::iovec;
            h.msg_iovlen = 1;
            h.msg_name = &mut rb.addrs[i] as *mut libc::sockaddr_storage as *mut libc::c_void;
            h.msg_namelen = std::mem::size_of::<libc::sockaddr_storage>() as u32;
            if gro {
                h.msg_control = rb.ctrl[i * CTRL_WORDS..].as_mut_ptr() as *mut libc::c_void;
                h.msg_controllen = (CTRL_WORDS * 8) as _;
            }
            rb.msgs.push(libc::mmsghdr {
                msg_hdr: h,
                msg_len: 0,
            });
        }
        rb
    }

    fn recv(&mut self, fd: i32) -> std::io::Result<usize> {
        for (i, m) in self.msgs.iter_mut().enumerate() {
            m.msg_hdr.msg_namelen = std::mem::size_of::<libc::sockaddr_storage>() as u32;
            if self.gro {
                m.msg_hdr.msg_controllen = (CTRL_WORDS * 8) as _;
                self.gsz[i] = 0;
            }
        }
        let r = unsafe {
            libc::recvmmsg(
                fd,
                self.msgs.as_mut_ptr(),
                self.msgs.len() as _,
                libc::MSG_DONTWAIT as _,
                std::ptr::null_mut(),
            )
        };
        if r < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let r = r as usize;
        let mut segs = 0u64;
        for i in 0..r {
            if self.gro {
                // the UDP_GRO cmsg carries the segment size (u16 in current kernels; read 2 or 4 bytes by its length)
                unsafe {
                    let h = &self.msgs[i].msg_hdr;
                    let mut cm = libc::CMSG_FIRSTHDR(h);
                    while !cm.is_null() {
                        if (*cm).cmsg_level == SOL_UDP && (*cm).cmsg_type == UDP_GRO {
                            let d = libc::CMSG_DATA(cm);
                            let len = (*cm).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                            self.gsz[i] = if len >= 4 {
                                std::ptr::read_unaligned(d as *const i32) as u16
                            } else {
                                std::ptr::read_unaligned(d as *const u16)
                            };
                            break;
                        }
                        cm = libc::CMSG_NXTHDR(h, cm);
                    }
                }
            }
            let len = self.msgs[i].msg_len as usize;
            segs += if self.gsz[i] > 0 {
                len.div_ceil(self.gsz[i] as usize) as u64
            } else {
                1
            };
        }
        RX_CALLS.fetch_add(1, Relaxed);
        RX_MSGS.fetch_add(r as u64, Relaxed);
        RX_SEGS.fetch_add(segs, Relaxed);
        Ok(r)
    }

    /// message i whole (the WireGuard-side sockets never coalesce)
    fn packet(&self, i: usize) -> &[u8] {
        &self.bufs[i][..self.msgs[i].msg_len as usize]
    }

    /// the datagrams of message i
    fn segs(&self, i: usize) -> Segs<'_> {
        Segs {
            b: self.packet(i),
            sz: self.gsz[i] as usize,
        }
    }

    fn addr(&self, i: usize) -> Option<SocketAddr> {
        let ss = &self.addrs[i];
        if ss.ss_family as i32 == libc::AF_INET {
            let sin =
                unsafe { &*(ss as *const libc::sockaddr_storage as *const libc::sockaddr_in) };
            Some(SocketAddr::from((
                std::net::Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr)),
                u16::from_be(sin.sin_port),
            )))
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

/// the base of the lane clock: a fixed constant (about 31.7 years in ns), so every "0 = never / long ago" rule keeps working
/// on a host that booted seconds ago, with no dependence on the real-time clock (a router can boot before NTP, near 1970)
const MONO_BASE: i64 = 1_000_000_000_000_000_000;
static MONO_T0: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

/// the lane clock, in ns: CLOCK_MONOTONIC (via Instant) on a fixed base. NOT wall time: it never steps when the wall clock is set
/// (NTP, a router's first sync after boot), so RTT samples, ack delays, death and probe timers, CoDel and every other local
/// interval stay right. It only means something compared with other mono_ns() values of the same process; it never goes on
/// the wire (the ack delay crosses as a difference).
fn mono_ns() -> i64 {
    mono_of(Instant::now())
}

/// the lane clock at an Instant already read
fn mono_of(t: Instant) -> i64 {
    let t0 = *MONO_T0.get_or_init(Instant::now);
    MONO_BASE + t.saturating_duration_since(t0).as_nanos() as i64
}

/// wall time in ns, for the test that steps it (the lane clock does not use it)
#[cfg(test)]
static WALL_SKEW_NS: AtomicI64 = AtomicI64::new(0);
#[cfg(test)]
fn wall_ns() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as i64)
        .unwrap_or(0)
        + WALL_SKEW_NS.load(Relaxed)
}

/// the clock for a run of datagrams handled without waiting (one receive batch, one dispatcher wake): read once, on first use,
/// instead of once per datagram (the lane clock and the Instant come from the same read). `stale()` after anything that waited,
/// so a stamp never carries a wait.
#[derive(Default)]
struct Clk {
    at: Option<Instant>,
}

impl Clk {
    fn ns(&mut self) -> i64 {
        mono_of(self.at())
    }
    fn at(&mut self) -> Instant {
        *self.at.get_or_insert_with(Instant::now)
    }
    fn stale(&mut self) {
        *self = Clk::default();
    }
}

// ------------------------------------------------------------------ lane I/O
/// lane reader: reads straight into one big buffer and parses the frames in place (no BufReader copy, no read_exact per header/payload).
/// parse and deliver every complete frame in buf[start..end] (the one in-place loop shared by the stream reader and the UDP lane); returns the new start, or None if the session is gone
async fn consume_frames(
    s: &Session,
    l: &Lane,
    buf: &[u8],
    mut start: usize,
    end: usize,
    clk: &mut Clk,
) -> Option<usize> {
    loop {
        if end - start < HDR {
            break;
        }
        let mut h = [0u8; HDR];
        h.copy_from_slice(&buf[start..start + HDR]);
        let (fast, has_chan, n, seq) = parse_header(&h);
        let hl = HDR + has_chan as usize;
        if end - start < hl + n {
            break;
        }
        let chan = if has_chan { buf[start + HDR] } else { 0 };
        let body = start + hl;
        l.rx_pk.fetch_add(1, Relaxed);
        if fast && chan == CHAN_SKIP {
            // control frame of the UDP lane repair: a list of sequence numbers (u32, big endian) the sender gave up on
            for c in buf[body..body + n].as_chunks::<4>().0 {
                if rtx_send(
                    s,
                    Msg::Skip(u32::from_be_bytes([c[0], c[1], c[2], c[3]])),
                    clk,
                )
                .await
                .is_err()
                {
                    return None;
                }
            }
            start += hl + n;
            continue;
        }
        if fast {
            s.fast_rx.fetch_add(1, Relaxed);
            s.last_rx.store(clk.ns(), Relaxed);
            if chan == 0 {
                s.deliver(&buf[body..body + n]); // no sequence number: bypasses the reorder buffer
            } else {
                s.deliver_chan(chan, &buf[body..body + n]);
            }
            start += hl + n;
        } else {
            let mut p = s
                .fpool
                .lock()
                .unwrap()
                .pop()
                .unwrap_or_else(|| Vec::with_capacity(2048)); // recycled by the reorder task (no malloc per received frame in steady state)
            p.clear();
            p.extend_from_slice(&buf[body..body + n]);
            p.push(chan); // the channel rides along as the last byte through the reorder buffer
            start += hl + n;
            if rtx_send(s, Msg::Data(seq, p), clk).await.is_err() {
                return None;
            }
        }
    }
    Some(start)
}

/// hand a frame to the reorder task; a full channel waits, and then the caller's clock is stale
async fn rtx_send(s: &Session, m: Msg, clk: &mut Clk) -> Result<(), ()> {
    match s.rtx.try_send(m) {
        Ok(()) => Ok(()),
        Err(mpsc::error::TrySendError::Closed(_)) => Err(()),
        Err(mpsc::error::TrySendError::Full(m)) => {
            let r = s.rtx.send(m).await.map_err(|_| ());
            clk.stale();
            r
        }
    }
}

async fn reader<R: AsyncRead + Unpin>(mut r: R, s: Arc<Session>, l: Arc<Lane>) {
    const BUF: usize = 256 << 10;
    const MAXFRAME: usize = HDR + 1 + 16383;
    let mut buf: Vec<u8> = vec![0u8; BUF];
    let (mut start, mut end) = (0usize, 0usize);
    loop {
        // every complete frame in the buffer
        match consume_frames(&s, &l, &buf, start, end, &mut Clk::default()).await {
            Some(x) => start = x,
            None => return,
        }
        if start == end {
            start = 0;
            end = 0;
        } else if BUF - end < MAXFRAME {
            buf.copy_within(start..end, 0);
            end -= start;
            start = 0;
        }
        let rd = r.read(&mut buf[end..]).await;
        match rd {
            Ok(0) | Err(_) => return,
            Ok(k) => {
                end += k;
            }
        }
    }
}

async fn writer<W: AsyncWrite + Unpin>(
    mut w: W,
    l: Arc<Lane>,
    s: Arc<Session>,
    kill0: u64,
    testdrop: u64,
    wsh: Option<WsHooks>,
) {
    let (lossless, kill_rst) = (s.cfg.lossless, s.cfg.kill_rst);
    let mut my_gen = s.reset_gen.load(Relaxed);
    let mut dcount: u64 = 0;
    let mut wire_prev: u64 = wsh.as_ref().map(|h| h.wire.load(Relaxed)).unwrap_or(0);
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
            loop {
                tokio::select! {
                    biased;
                    f = frx.recv() => match f { Some(f) => break f, None => return },
                    n = nrx.recv() => match n { Some(n) => break n, None => return },
                    _ = sleep(WS_KEEPALIVE), if wsh.is_some() => {
                        // a lane that carried nothing for 30 s: a WebSocket ping, so proxies do not close it as idle
                        if let Some(h) = &wsh {
                            h.ctl.lock().unwrap().push_back((0x9, Vec::new()));
                        }
                        if w.flush().await.is_err() {
                            return;
                        }
                    }
                }
            }
        };
        if s.reset_gen.load(Relaxed) != my_gen {
            // the session was reset (server epoch changed): everything queued belongs to the old sequence space
            my_gen = s.reset_gen.load(Relaxed);
            let mut n = 1usize; // `first`
            while frx.try_recv().is_ok() {
                n += 1;
            }
            while nrx.try_recv().is_ok() {
                n += 1;
            }
            let _ = l
                .qlen
                .try_update(Relaxed, Relaxed, |v| Some(v.saturating_sub(n)));
            l.room.notify_waiters();
            continue;
        }
        let mut batch = std::mem::take(&mut *l.pending.lock().unwrap());
        batch.clear();
        buf.clear();
        if testdrop > 0 && first.len() >= HDR && first[0] & 0xc0 == 0 {
            dcount += 1;
        }
        if !(testdrop > 0
            && first.len() >= HDR
            && first[0] & 0xc0 == 0
            && dcount.is_multiple_of(testdrop))
        {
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
                if dcount.is_multiple_of(testdrop) {
                    batch.push(f); // counted as sent, never written
                    continue;
                }
            }
            buf.extend_from_slice(&f);
            batch.push(f);
        }
        let count = batch.len();
        *l.pending.lock().unwrap() = batch; // kept here while the write is in progress, so a dying lane can hand them over
        if w.write_all(&buf).await.is_err() || (wsh.is_some() && w.flush().await.is_err()) {
            return;
        }
        if let Some(h) = &wsh {
            let now = h.wire.load(Relaxed);
            l.wsx
                .fetch_add(now.saturating_sub(wire_prev + buf.len() as u64), Relaxed);
            wire_prev = now;
        }
        // only now are they in the kernel socket
        l.qlen.fetch_sub(count, Relaxed);
        l.tx_pk.fetch_add(count as u64, Relaxed);
        l.wr.fetch_add(1, Relaxed);
        l.wb.fetch_add(buf.len() as u64, Relaxed);
        l.room.notify_waiters();
        let mut done = std::mem::take(&mut *l.pending.lock().unwrap());
        if lossless {
            let mut off = match &wsh {
                // ws: the offsets are wire bytes (message headers, pongs and pings count), so the end of this write is known exactly and the frames are placed backwards from it
                Some(h) => {
                    l.woff.load(Relaxed) + h.wire.load(Relaxed)
                        - done.iter().map(|f| f.len() as u64).sum::<u64>()
                }
                None => l.woff.load(Relaxed),
            };
            let mut ring = l.ring.lock().unwrap();
            let mut pool = l.fpool.lock().unwrap();
            for fr in done.drain(..) {
                off += fr.len() as u64;
                if fr.len() >= HDR && fr[0] & 0x80 == 0 {
                    ring.push_back((off, fr));
                    if ring.len() > 2048 {
                        let (_, old) = ring.pop_front().unwrap();
                        if pool.len() < 8192 {
                            pool.push(old);
                        }
                    }
                } else if pool.len() < 8192 {
                    pool.push(fr);
                }
            }
            if wsh.is_none() {
                l.woff.store(off, Relaxed);
            }
        } else {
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
            if kill_rst {
                let lg = libc::linger {
                    l_onoff: 1,
                    l_linger: 0,
                };
                unsafe {
                    libc::setsockopt(
                        l.fd.load(Relaxed),
                        libc::SOL_SOCKET,
                        libc::SO_LINGER,
                        &lg as *const libc::linger as *const libc::c_void,
                        std::mem::size_of::<libc::linger>() as u32,
                    );
                }
            } else {
                let _ = w.shutdown().await;
            }
            return;
        }
    }
}

const WS_ACCEPTS_PER_10S: u32 = 64; // handshakes per source address per 10 s on the ws listener (a lane set is at most 64)
const WS_KEEPALIVE: Duration = Duration::from_secs(30);

/// what a ws lane adds to the plain byte stream: the counter of bytes handed to the socket by the WebSocket writer and the queue of control frames to send
#[derive(Clone)]
struct WsHooks {
    wire: Arc<AtomicU64>,
    ctl: ws::Ctl,
}

/// the TCP socket under TLS, counting every byte written to it (TLS records, handshake and the HTTP upgrade included): the lossless offsets of a wss lane must be socket bytes, which is what bytes_acked counts
struct CountIo {
    s: TcpStream,
    n: Arc<AtomicU64>,
}

impl AsyncRead for CountIo {
    fn poll_read(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        b: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.s).poll_read(cx, b)
    }
}

impl AsyncWrite for CountIo {
    fn poll_write(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        b: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        let r = std::pin::Pin::new(&mut self.s).poll_write(cx, b);
        if let std::task::Poll::Ready(Ok(k)) = &r {
            self.n.fetch_add(*k as u64, Relaxed);
        }
        r
    }
    fn poll_flush(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.s).poll_flush(cx)
    }
    fn poll_shutdown(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        std::pin::Pin::new(&mut self.s).poll_shutdown(cx)
    }
}

/// handshakes per source address per 10 s on the public ws/wss listeners; false = drop the connection unanswered
fn accept_allowed(
    limit: &Mutex<HashMap<std::net::IpAddr, (Instant, u32)>>,
    ip: std::net::IpAddr,
) -> bool {
    let mut m = limit.lock().unwrap();
    if m.len() > 4096 {
        m.retain(|_, v| v.0.elapsed() < Duration::from_secs(10));
    }
    let e = m.entry(ip).or_insert((Instant::now(), 0));
    if e.0.elapsed() >= Duration::from_secs(10) {
        *e = (Instant::now(), 0);
    }
    e.1 += 1;
    e.1 <= WS_ACCEPTS_PER_10S
}

async fn run_lane<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    s: Arc<Session>,
    l: Arc<Lane>,
    r: R,
    w: W,
    fd: i32,
    lport: u64,
    hs_written: u64,
    wsh: Option<WsHooks>,
) {
    l.kick.notify_waiters(); // end a previous connection of this lane
    let my = l.gen.fetch_add(1, Relaxed) + 1;
    s.requeue(&l).await; // frames left by a previous connection of this lane go to the other lanes
    l.woff.store(hs_written, Relaxed); // bytes_acked also counts the handshake bytes this end wrote
    l.alive.store(true, Relaxed);
    l.room.notify_waiters();
    l.fd.store(fd, Relaxed);
    l.lport.store(lport, Relaxed);
    *l.remote.lock().unwrap() = peer_of_fd(fd);
    let rd = reader(r, s.clone(), l.clone());
    let wr = writer(w, l.clone(), s.clone(), s.cfg.kill0, s.cfg.testdrop, wsh);
    tokio::select! { _ = rd => {}, _ = wr => {}, _ = l.kick.notified() => {} }
    if l.gen.load(Relaxed) == my {
        l.alive.store(false, Relaxed);
        l.fd.store(-1, Relaxed);
        s.requeue(&l).await;
    }
}

// ------------------------------------------------------------------ client
/// per-step timeout of a client connection: short in auto mode, so that two failed connects fit the 10 s fallback window
fn step(cfg: &Cfg) -> Duration {
    Duration::from_secs(if cfg.transport == "auto" { 4 } else { 10 })
}

/// transport preference, best first: udp (3), then tcp (0), ws (1), wss (2). A lower rank is better.
fn rank(level: u8) -> u8 {
    if level == 3 {
        0
    } else {
        level + 1
    }
}

/// transports that have an address, best first (udp, tcp, ws, wss)
fn levels(cfg: &Cfg) -> Vec<u8> {
    let mut v = Vec::new();
    for (lvl, has) in [
        (3u8, !cfg.connect_udp.is_empty()),
        (0u8, !cfg.connect.is_empty()),
        (1, !cfg.connect_ws.is_empty()),
        (2, !cfg.connect_wss.is_empty()),
    ] {
        if has {
            v.push(lvl);
        }
    }
    v
}

/// where a client starts: auto = the best one with an address (udp first); -transport X = X; unset = udp when -connect-udp is given (as since 0.0.37), else the highest of tcp/ws/wss
/// given (the order of v0.0.33: an address for ws or wss wins over -connect)
fn start_level(cfg: &Cfg) -> u8 {
    let lv = levels(cfg);
    match cfg.transport.as_str() {
        "udp" => 3,
        "tcp" => 0,
        "ws" => 1,
        "wss" => 2,
        "auto" => lv.first().copied().unwrap_or(0),
        _ => {
            if !cfg.connect_udp.is_empty() {
                3
            } else {
                lv.last().copied().unwrap_or(0)
            }
        }
    }
}

async fn dial(cfg: &Cfg, target: &str) -> std::io::Result<TcpStream> {
    let addr = lookup_host(target)
        .await?
        .next()
        .ok_or_else(|| std::io::Error::other("cannot resolve"))?;
    let sock = if addr.is_ipv4() {
        TcpSocket::new_v4()?
    } else {
        TcpSocket::new_v6()?
    };
    tune_fd(cfg, sock.as_raw_fd());
    set_pacing(cfg, sock.as_raw_fd(), cfg.lanes);
    timeout(step(cfg), sock.connect(addr)).await?
}

/// the client side of U2N4 on any byte stream; returns the server's epoch
/// the client's signed message for `challenge`: (hs bytes, cnonce, own public key)
fn client_auth_msg(
    cfg: &Cfg,
    challenge: &[u8; 32],
    sid: &[u8; 8],
    idx: usize,
    n: usize,
    ext: &[u8],
) -> std::io::Result<(Vec<u8>, [u8; 16], PubKey)> {
    let Some(sk) = cfg.ident.as_ref() else {
        return Err(std::io::Error::other("no key"));
    };
    let mut cnonce = [0u8; 16];
    getrandom::getrandom(&mut cnonce).unwrap();
    let pk: PubKey = sk.verifying_key().to_bytes();
    let (idx8, n8) = (idx as u8, n as u8);
    let sig = sk.sign(&hs_msg_client(challenge, &pk, sid, idx8, n8, &cnonce, ext));
    let mut hs = Vec::with_capacity(CLI_HS);
    hs.extend_from_slice(&pk);
    hs.extend_from_slice(sid);
    hs.push(idx8);
    hs.push(n8);
    hs.extend_from_slice(&cnonce);
    hs.extend_from_slice(&sig.to_bytes());
    Ok((hs, cnonce, pk))
}

/// check the server's answer: ok flag, epoch, and its signature over the transcript (proves it holds the private key of -server-key); returns the epoch
#[allow(clippy::too_many_arguments)]
fn client_check_ack(
    cfg: &Cfg,
    ack: &[u8; SRV_ACK],
    challenge: &[u8; 32],
    cnonce: &[u8; 16],
    pk: &PubKey,
    sid: &[u8; 8],
    idx: usize,
    n: usize,
    ext: &[u8],
) -> std::io::Result<u64> {
    let Some(server_pub) = cfg.server_pub.as_ref() else {
        return Err(std::io::Error::other("no key"));
    };
    if ack[0] != 1 {
        return Err(std::io::Error::other("rejected"));
    }
    let epoch = u64::from_le_bytes(ack[1..9].try_into().unwrap());
    let sig = Signature::from_slice(&ack[9..])
        .map_err(|_| std::io::Error::other("bad server signature"))?;
    let vk = VerifyingKey::from_bytes(server_pub)
        .map_err(|_| std::io::Error::other("bad server key"))?;
    if vk
        .verify(
            &hs_msg_server(challenge, cnonce, pk, sid, idx as u8, n as u8, epoch, ext),
            &sig,
        )
        .is_err()
    {
        return Err(std::io::Error::other(
            "server identity does not match -server-key",
        ));
    }
    Ok(epoch)
}

async fn client_handshake<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    cfg: &Cfg,
    s: &Session,
    sid: &[u8; 8],
    idx: usize,
    r: &mut R,
    w: &mut W,
) -> std::io::Result<u64> {
    // server -> client: magic + a fresh challenge
    let mut ch = [0u8; CH_LEN];
    timeout(step(cfg), r.read_exact(&mut ch)).await??;
    if &ch[..4] != MAGIC4 {
        return Err(std::io::Error::other("not a U2N4 server"));
    }
    let mut challenge = [0u8; 32];
    challenge.copy_from_slice(&ch[4..]);
    let (hs, cnonce, pk) = client_auth_msg(cfg, &challenge, sid, idx, s.lanes.len(), &[])?;
    timeout(step(cfg), w.write_all(&hs)).await??;
    let mut ack = [0u8; SRV_ACK];
    timeout(step(cfg), r.read_exact(&mut ack)).await??;
    client_check_ack(
        cfg,
        &ack,
        &challenge,
        &cnonce,
        &pk,
        sid,
        idx,
        s.lanes.len(),
        &[],
    )
}

/// one connection of a client lane: connect (tcp or ws), handshake, run until it ends. Err = it never got to run.
async fn client_lane_once(
    cfg: &Cfg,
    s: &Arc<Session>,
    l: &Arc<Lane>,
    sid: &[u8; 8],
    level: u8,
) -> std::io::Result<()> {
    // a mixed session (-lanes-udp K): the lanes from K on stay on TCP while the session is on UDP
    let level = if level == 3 && l.idx >= cfg.lanes_udp && !cfg.connect.is_empty() {
        0
    } else {
        level
    };
    if level == 3 {
        return ulane::client_lane_once(cfg, s, l, sid).await;
    }
    if level == 2 {
        let c = dial(cfg, &cfg.connect_wss).await?;
        let (fd, lport) = (
            c.as_raw_fd(),
            c.local_addr().map(|a| a.port() as u64).unwrap_or(0),
        );
        let Some(tc) = cfg.tls_client.clone() else {
            return Err(std::io::Error::other("no tls config"));
        };
        let host = cfg
            .connect_wss
            .rsplit_once(':')
            .map(|x| x.0)
            .unwrap_or(&cfg.connect_wss)
            .trim_matches(|c| c == '[' || c == ']')
            .to_string();
        let name = rustls::pki_types::ServerName::try_from(host.clone())
            .map_err(|_| std::io::Error::other("bad host name for TLS"))?;
        let n = Arc::new(AtomicU64::new(0));
        let mut t = timeout(
            step(cfg),
            tokio_rustls::TlsConnector::from(tc).connect(name, CountIo { s: c, n: n.clone() }),
        )
        .await??;
        timeout(step(cfg), ws::client_upgrade(&mut t, &host, ws::PATH)).await??;
        let (r, w) = tokio::io::split(t);
        let ctl = ws::new_ctl();
        let (mut r, mut w) = (
            ws::WsRead::new(r, ctl.clone()),
            ws::WsWrite::new(w, true, ctl.clone()),
        );
        let epoch = client_handshake(cfg, s, sid, l.idx, &mut r, &mut w).await?;
        if epoch != 0 {
            s.on_epoch(epoch).await;
        }
        l.reconnects.fetch_add(1, Relaxed);
        l.transport.store(level, Relaxed);
        lane_up_log(l, level);
        run_lane(
            s.clone(),
            l.clone(),
            r,
            w,
            fd,
            lport,
            0,
            Some(WsHooks { wire: n, ctl }),
        )
        .await;
    } else if level == 0 {
        let c = dial(cfg, &cfg.connect).await?;
        let (fd, lport) = (
            c.as_raw_fd(),
            c.local_addr().map(|a| a.port() as u64).unwrap_or(0),
        );
        let (mut r, mut w) = c.into_split();
        let epoch = client_handshake(cfg, s, sid, l.idx, &mut r, &mut w).await?;
        if epoch != 0 {
            s.on_epoch(epoch).await;
        }
        l.reconnects.fetch_add(1, Relaxed);
        l.transport.store(level, Relaxed);
        lane_up_log(l, level);
        run_lane(s.clone(), l.clone(), r, w, fd, lport, CLI_HS as u64, None).await;
    // the client wrote its handshake
    } else {
        let mut c = dial(cfg, &cfg.connect_ws).await?;
        let (fd, lport) = (
            c.as_raw_fd(),
            c.local_addr().map(|a| a.port() as u64).unwrap_or(0),
        );
        let up = timeout(
            step(cfg),
            ws::client_upgrade(&mut c, &cfg.connect_ws, ws::PATH),
        )
        .await??;
        let (r, w) = c.into_split();
        let ctl = ws::new_ctl();
        let (mut r, mut w) = (
            ws::WsRead::new(r, ctl.clone()),
            ws::WsWrite::new(w, true, ctl.clone()),
        );
        let hooks = WsHooks {
            wire: w.wire.clone(),
            ctl,
        };
        let epoch = client_handshake(cfg, s, sid, l.idx, &mut r, &mut w).await?;
        if epoch != 0 {
            s.on_epoch(epoch).await;
        }
        l.reconnects.fetch_add(1, Relaxed);
        l.transport.store(level, Relaxed);
        lane_up_log(l, level);
        run_lane(s.clone(), l.clone(), r, w, fd, lport, up, Some(hooks)).await; // the upgrade request is outside the counter; the handshake is inside it
    }
    Ok(())
}

/// the session-wide transport level of an auto client and the probe-back timing (decisions 4 and 6 of the transports page)
struct Fb {
    level: AtomicU8,
    next_probe: AtomicI64, // mono_ns() at which the next probe of a better transport is due (0 = none: already on the best)
    gap_s: AtomicU64,      // current probe interval: 60, 120, 240, 480, 600 (x probe_s/60)
    base: u64,             // -probe-s
    up_at: AtomicI64,      // mono_ns() of the last switch to a better transport
    best: u8, // A2: the best configured transport (the level a healthy network stays on)
    fallbacks: AtomicU64, // A2: steps down to a worse transport
    probes: [AtomicU64; 2], // A2: probes of a better transport (0 ok, 1 fail)
}

impl Fb {
    fn new(level: u8, base: u64) -> Fb {
        Fb {
            level: AtomicU8::new(level),
            next_probe: AtomicI64::new(0),
            gap_s: AtomicU64::new(base),
            base,
            up_at: AtomicI64::new(0),
            best: level,
            fallbacks: AtomicU64::new(0),
            probes: Default::default(),
        }
    }

    /// two failures within 10 s on `lvl`: the whole session moves to the next transport that has an address
    fn fall_back(&self, cfg: &Cfg, lvl: u8, lane: usize) {
        let Some(next) = levels(cfg).into_iter().find(|&x| rank(x) > rank(lvl)) else {
            return;
        };
        if self
            .level
            .try_update(Relaxed, Relaxed, |cur| {
                if rank(cur) >= rank(next) {
                    None
                } else {
                    Some(next)
                }
            })
            .is_err()
        {
            return; // a sibling lane got there first
        }
        let now = mono_ns();
        // a switch back up that held for less than 2 minutes does not reset the interval: a transport that connects but then fails must not flap every minute
        let gap = if now - self.up_at.load(Relaxed) < 2 * self.base as i64 * 1_000_000_000
            && self.up_at.load(Relaxed) != 0
        {
            (self.gap_s.load(Relaxed) * 2).min(self.base * 10)
        } else {
            self.base
        };
        self.gap_s.store(gap, Relaxed);
        self.next_probe
            .store(now + gap as i64 * 1_000_000_000, Relaxed);
        self.fallbacks.fetch_add(1, Relaxed);
        eprintln!("[transport] lane {lane}: two failures on {}, the session falls back to {}; next probe of the better transport in {gap} s", tname(lvl), tname(next));
    }
}

/// the address a lane dials at a transport level (for the lane state lines)
fn lane_addr(cfg: &Cfg, level: u8, idx: usize) -> String {
    let lvl = if level == 3 && idx >= cfg.lanes_udp && !cfg.connect.is_empty() {
        0
    } else {
        level
    };
    match lvl {
        3 => cfg.connect_udp.clone(),
        2 => cfg.connect_wss.clone(),
        1 => cfg.connect_ws.clone(),
        _ => cfg.connect.clone(),
    }
}

/// the far end of a connected stream socket (A1 lane_remote_info; behind -behind-proxy it is the proxy)
fn peer_of_fd(fd: i32) -> Option<SocketAddr> {
    if fd < 0 {
        return None;
    }
    use std::os::fd::FromRawFd;
    // borrowed, never closed here: ManuallyDrop keeps the lane's socket open
    let t = std::mem::ManuallyDrop::new(unsafe { std::net::TcpStream::from_raw_fd(fd) });
    t.peer_addr().ok()
}

/// A2 lane state for the metrics: 0 down, 1 dialing, 2 up, 3 resting, 4 parked (up but parked by the re-dial rule)
pub(crate) fn lane_state(alive: bool, dialing: bool, resting: bool, parked: bool) -> u8 {
    match (alive, resting, parked, dialing) {
        (false, _, _, true) => 1,
        (false, _, _, false) => 0,
        (true, true, _, _) => 3,
        (true, false, true, _) => 4,
        (true, false, false, _) => 2,
    }
}

/// a lane reached the state "up" (handshake done): one line
pub(crate) fn lane_up_log(l: &Lane, level: u8) {
    eprintln!("[lane] lane {}: up on {}", l.idx, tname(level));
}

fn tname(level: u8) -> &'static str {
    ["tcp", "ws", "wss", "udp"]
        .get(level as usize)
        .copied()
        .unwrap_or("?")
}

/// one probe of transport `level`: connect, (TLS), upgrade, and read the server's challenge; nothing is sent after that, so no lane is taken over
async fn probe_once(cfg: &Cfg, level: u8) -> std::io::Result<()> {
    if level == 3 {
        return ulane::probe(cfg).await;
    }
    let mut ch = [0u8; CH_LEN];
    match level {
        0 => {
            let mut c = dial(cfg, &cfg.connect).await?;
            timeout(step(cfg), c.read_exact(&mut ch)).await??;
        }
        1 => {
            let mut c = dial(cfg, &cfg.connect_ws).await?;
            timeout(
                step(cfg),
                ws::client_upgrade(&mut c, &cfg.connect_ws, ws::PATH),
            )
            .await??;
            let (r, _w) = c.into_split();
            let mut r = ws::WsRead::new(r, ws::new_ctl());
            timeout(step(cfg), r.read_exact(&mut ch)).await??;
        }
        _ => {
            let c = dial(cfg, &cfg.connect_wss).await?;
            let tc = cfg
                .tls_client
                .clone()
                .ok_or_else(|| std::io::Error::other("no tls config"))?;
            let host = cfg
                .connect_wss
                .rsplit_once(':')
                .map(|x| x.0)
                .unwrap_or(&cfg.connect_wss)
                .trim_matches(|c| c == '[' || c == ']')
                .to_string();
            let name = rustls::pki_types::ServerName::try_from(host.clone())
                .map_err(|_| std::io::Error::other("bad host name for TLS"))?;
            let mut t = timeout(
                step(cfg),
                tokio_rustls::TlsConnector::from(tc).connect(name, c),
            )
            .await??;
            timeout(step(cfg), ws::client_upgrade(&mut t, &host, ws::PATH)).await??;
            let (r, _w) = tokio::io::split(t);
            let mut r = ws::WsRead::new(r, ws::new_ctl());
            timeout(step(cfg), r.read_exact(&mut ch)).await??;
        }
    }
    if &ch[..4] != MAGIC4 {
        return Err(std::io::Error::other("not a U2N4 server"));
    }
    Ok(())
}

/// while the session runs on a worse transport than it could: probe the next better one when due (60 s after the fallback, then 2, 4, 8, 10 min); on success the lanes
/// are moved one by one (their connection ends, and they come back on the better transport); a failed probe doubles the interval
async fn probe_back(cfg: Cfg, s: Arc<Session>, fb: Arc<Fb>, _sid: [u8; 8]) {
    let lv = levels(&cfg);
    loop {
        sleep(Duration::from_secs(1)).await;
        let cur = fb.level.load(Relaxed);
        let due = fb.next_probe.load(Relaxed);
        if due == 0 || mono_ns() < due {
            continue;
        }
        let Some(&better) = lv.iter().rev().find(|&&x| rank(x) < rank(cur)) else {
            fb.next_probe.store(0, Relaxed);
            continue;
        };
        let r = probe_once(&cfg, better).await;
        fb.probes[r.is_err() as usize].fetch_add(1, Relaxed);
        match r {
            Ok(()) => {
                eprintln!(
                    "[transport] probe of {} succeeded: lanes move back from {}",
                    tname(better),
                    tname(cur)
                );
                fb.level.store(better, Relaxed);
                fb.up_at.store(mono_ns(), Relaxed);
                let more = lv.iter().any(|&x| rank(x) < rank(better));
                fb.next_probe.store(
                    if more {
                        mono_ns() + fb.gap_s.load(Relaxed) as i64 * 1_000_000_000
                    } else {
                        0
                    },
                    Relaxed,
                );
                for l in s.lanes.iter() {
                    l.kick.notify_waiters();
                    sleep(Duration::from_millis(300)).await;
                }
            }
            Err(e) => {
                let gap = (fb.gap_s.load(Relaxed) * 2).min(fb.base * 10);
                fb.gap_s.store(gap, Relaxed);
                fb.next_probe
                    .store(mono_ns() + gap as i64 * 1_000_000_000, Relaxed);
                eprintln!(
                    "[transport] probe of {} failed ({e}); next in {gap} s",
                    tname(better)
                );
            }
        }
    }
}

/// a client is a set of sessions, each to a far end with its own key, channels and rate; the command line starts one (a second `-connect` group is the
/// way to a direct site-to-site route later: supported by this structure, not built)
async fn run_client(cfgs: Vec<Cfg>) {
    let hs: Vec<_> = cfgs
        .into_iter()
        .map(|c| tokio::spawn(run_client_session(c)))
        .collect();
    for h in hs {
        let _ = h.await;
    }
}

async fn run_client_session(cfg: Cfg) {
    let udp = UdpSocket::bind(&cfg.listen).await.expect("listen");
    set_udp_bufs_checked(&udp, cfg.udpbuf, "-udpbuf");
    let udp = Arc::new(udp);
    let mut sid = [0u8; 8];
    getrandom::getrandom(&mut sid).unwrap();
    let s = Session::new(&cfg, cfg.lanes, udp.clone(), false);
    metrics::CLIENT_SESSIONS.lock().unwrap().push(s.clone());
    let _ = s.me.set(Arc::downgrade(&s));
    {
        // close the sockets of devices that have been quiet for DEV_IDLE
        let s2 = s.clone();
        let h = tokio::spawn(async move {
            loop {
                sleep(Duration::from_secs(10)).await;
                let now = mono_ns();
                s2.dyn_socks
                    .lock()
                    .unwrap()
                    .retain(|_, d| now - d.last.load(Relaxed) < DEV_IDLE.as_nanos() as i64);
            }
        });
        s.tasks.lock().unwrap().push(h.abort_handle());
    }
    for &(k, port, wg) in &cfg.listen_chans {
        // one local UDP port per far side (relay mode): what arrives there is sent as channel k, frames of channel k go back out of it
        let host = cfg
            .listen
            .rsplit_once(':')
            .map(|x| x.0)
            .unwrap_or("127.0.0.1");
        let sock = Arc::new(
            UdpSocket::bind(format!("{host}:{port}"))
                .await
                .expect("listen-chan"),
        );
        set_udp_bufs(&sock, cfg.udpbuf);
        let cs = Arc::new(ChanSock {
            sock: sock.clone(),
            last: Mutex::new(wg),
        });
        s.chan_socks.lock().unwrap().insert(k, cs.clone());
        let s2 = s.clone();
        let h = tokio::spawn(async move {
            let mut buf = vec![0u8; 65536];
            while let Ok((n, from)) = cs.sock.recv_from(&mut buf).await {
                *cs.last.lock().unwrap() = Some(from);
                s2.intake(&buf[..n], k).await;
            }
        });
        s.tasks.lock().unwrap().push(h.abort_handle());
    }
    let fb = Arc::new(Fb::new(start_level(&cfg), cfg.probe_s));
    let _ = s.fb.set(fb.clone());
    if cfg.transport == "auto" && levels(&cfg).len() > 1 {
        tokio::spawn(probe_back(cfg.clone(), s.clone(), fb.clone(), sid));
    }
    for l in s.lanes.iter().cloned() {
        let (s, cfg, fb) = (s.clone(), cfg.clone(), fb.clone());
        tokio::spawn(async move {
            let mut back = Duration::from_millis(300);
            let mut fails: VecDeque<Instant> = VecDeque::new();
            let (mut attempts, mut last_log) = (0u32, Instant::now() - Duration::from_secs(60));
            loop {
                let lvl = fb.level.load(Relaxed);
                let t0 = Instant::now();
                attempts += 1;
                // one state line per lane transition, rate-limited to one dialing / failed line per 10 s per lane (the first two attempts always)
                let quiet = attempts > 2 && last_log.elapsed() < Duration::from_secs(10);
                if !quiet {
                    last_log = Instant::now();
                    eprintln!(
                        "[lane] lane {}: dialing {} {} (attempt {})",
                        l.idx,
                        tname(lvl),
                        lane_addr(&cfg, lvl, l.idx),
                        attempts
                    );
                }
                let up_before = l.reconnects.load(Relaxed);
                l.dialing.store(true, Relaxed);
                let r = client_lane_once(&cfg, &s, &l, &sid, lvl).await;
                l.dialing.store(false, Relaxed);
                if l.reconnects.load(Relaxed) != up_before {
                    // the lane was up during this call: it ended now
                    match &r {
                        Ok(()) => eprintln!(
                            "[lane] lane {}: down after {:.1} s on {}",
                            l.idx,
                            t0.elapsed().as_secs_f64(),
                            tname(lvl)
                        ),
                        Err(e) => eprintln!(
                            "[lane] lane {}: down after {:.1} s on {}: {e}",
                            l.idx,
                            t0.elapsed().as_secs_f64(),
                            tname(lvl)
                        ),
                    }
                    attempts = 0;
                } else if let Err(e) = &r {
                    if !quiet {
                        eprintln!("[lane] lane {}: connect or handshake failed on {} {}: {e} (attempt {}, next try in {} ms)", l.idx, tname(lvl), lane_addr(&cfg, lvl, l.idx), attempts, back.as_millis());
                    }
                }
                if r.is_ok() {
                    back = Duration::from_millis(300);
                }
                // a failure: it never connected, or the lane died within 5 s of connecting (a network that resets after the first bytes)
                if cfg.transport == "auto" && (r.is_err() || t0.elapsed() < Duration::from_secs(5))
                {
                    let now = Instant::now();
                    fails.push_back(now);
                    fails.retain(|t| now.duration_since(*t) < Duration::from_secs(10));
                    if fails.len() >= 2 {
                        fails.clear();
                        fb.fall_back(&cfg, lvl, l.idx);
                    }
                } else if r.is_ok() {
                    fails.clear();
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
            let mut clk = Clk::default();
            for i in 0..n {
                s.intake_clk(rb.packet(i), 0, &mut clk).await;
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
        s.intake(&buf[..n], 0).await;
    }
}

/// set SO_RCVBUF and SO_SNDBUF to `n` and read SO_RCVBUF back: the kernel's reported value (Linux reports double the effective size and caps the
/// request at net.core.rmem_max), 0 if it cannot be read
fn set_udp_bufs(u: &UdpSocket, n: usize) -> u64 {
    let fd = u.as_raw_fd();
    setsockopt_int(fd, libc::SOL_SOCKET, libc::SO_RCVBUF, n as i32);
    setsockopt_int(fd, libc::SOL_SOCKET, libc::SO_SNDBUF, n as i32);
    rcvbuf_of(fd)
}

/// SO_RCVBUF as the kernel reports it (double the effective size on Linux), 0 if it cannot be read
fn rcvbuf_of(fd: i32) -> u64 {
    let mut v: i32 = 0;
    let mut len = 4u32;
    let r = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_RCVBUF,
            &mut v as *mut i32 as *mut libc::c_void,
            &mut len,
        )
    };
    if r != 0 {
        0
    } else {
        v.max(0) as u64
    }
}

static UDPBUF_WARNED: AtomicBool = AtomicBool::new(false);

/// the warning for a socket buffer the kernel granted short of the request: Linux reports double the effective size, so a full grant reads 2 x asked;
/// None when the grant is full, or nothing was asked, or the value could not be read (0). `what` names the request ("-udpbuf", "the UDP lane socket").
fn udpbuf_warning(
    what: &str,
    asked: usize,
    reported: u64,
    rmem_max: Option<u64>,
) -> Option<String> {
    if asked == 0 || reported == 0 || reported >= 2 * asked as u64 {
        return None;
    }
    let max = rmem_max.map_or("unknown".to_string(), |m| m.to_string());
    Some(format!(
        "warning: {what} asked {asked} bytes, the kernel granted {reported} (net.core.rmem_max = {max}): raise net.core.rmem_max and net.core.wmem_max, see docs/handbook/limits.md"
    ))
}

/// set the buffers as asked by -udpbuf (or a lane socket's request), and print the warning once per process if the kernel granted less
fn set_udp_bufs_checked(u: &UdpSocket, n: usize, what: &str) -> u64 {
    let got = set_udp_bufs(u, n);
    if let Some(w) = udpbuf_warning(what, n, got, read_rmem_max()) {
        if !UDPBUF_WARNED.swap(true, Relaxed) {
            eprintln!("{w}");
        }
    }
    got
}

fn read_rmem_max() -> Option<u64> {
    std::fs::read_to_string("/proc/sys/net/core/rmem_max")
        .ok()
        .and_then(|t| t.trim().parse().ok())
}

// ------------------------------------------------------------------ server
async fn run_server(cfg: Cfg) {
    let ln = TcpListener::bind(&cfg.listen).await.expect("listen");
    let fwd: SocketAddr = lookup_host(&cfg.forward)
        .await
        .expect("forward")
        .next()
        .expect("forward");
    let sessions: Arc<tokio::sync::Mutex<HashMap<[u8; 8], Arc<Session>>>> =
        Arc::new(tokio::sync::Mutex::new(HashMap::new()));
    let relay: Option<Arc<Relay>> = cfg.peers.as_ref().map(|path| {
        let text = std::fs::read_to_string(path).unwrap_or_else(|e| {
            eprintln!("-peers {path}: {e}");
            std::process::exit(2);
        });
        let table = parse_peers(&text).unwrap_or_else(|e| {
            eprintln!("-peers {path}: {e}");
            std::process::exit(2);
        });
        eprintln!("[peers] {} sites, {} route ends, {} device ports (device ports are served from a later version)", table.sites.len(), table.routes.len(), table.device_ports.len());
        Arc::new(Relay { path: path.clone(), mtime: Mutex::new(std::fs::metadata(path).and_then(|m| m.modified()).ok()), cur_table: Mutex::new(Arc::new(table)), current: Mutex::new(HashMap::new()), devs: Mutex::new(DevState::default()), devports: std::sync::OnceLock::new(), sites_pub: Mutex::new(HashMap::new()), fwd: AtomicU64::new(0), no_route: AtomicU64::new(0), route_down: AtomicU64::new(0), takeover: AtomicU64::new(0) })
    });
    if let Some(r) = &relay {
        let mut dps = Vec::new();
        for (port, site_name) in r.snapshot().device_ports.clone() {
            let Some((&pk, _)) = r.snapshot().sites.iter().find(|(_, v)| v.name == site_name)
            else {
                continue;
            };
            let port: u16 = port.parse().unwrap_or_else(|_| {
                eprintln!("device-port {port}: not a port number");
                std::process::exit(2);
            });
            let sock = bind_dual(port).unwrap_or_else(|e| {
                eprintln!("device-port {port}: {e}");
                std::process::exit(2);
            });
            dps.push(Arc::new(DevPort {
                port,
                site: pk,
                site_name,
                sock: Arc::new(sock),
                chan_new: AtomicU64::new(0),
                chan_expired: AtomicU64::new(0),
                chan_full: AtomicU64::new(0),
                rate_drop: AtomicU64::new(0),
                no_site: AtomicU64::new(0),
                rx_pk: AtomicU64::new(0),
                rx_bytes: AtomicU64::new(0),
                tx_pk: AtomicU64::new(0),
                tx_bytes: AtomicU64::new(0),
            }));
        }
        for dp in &dps {
            eprintln!(
                "[relay] device port {} (dual-stack) -> site {}",
                dp.port, dp.site_name
            );
            let (r2, dp2) = (r.clone(), dp.clone());
            tokio::spawn(async move {
                let mut buf = vec![0u8; 65536];
                loop {
                    let Ok((n, from)) = dp2.sock.recv_from(&mut buf).await else {
                        continue;
                    };
                    let from = SocketAddr::new(from.ip().to_canonical(), from.port());
                    dp2.rx_pk.fetch_add(1, Relaxed);
                    dp2.rx_bytes.fetch_add(n as u64, Relaxed);
                    let chan =
                        dev_channel(&mut r2.devs.lock().unwrap(), &dp2, from, Instant::now());
                    match chan {
                        Ok(c) => {
                            let dest = r2.current.lock().unwrap().get(&dp2.site).cloned();
                            match dest {
                                Some(d) => d.intake_nowait(&buf[..n], c),
                                None => {
                                    dp2.no_site.fetch_add(1, Relaxed);
                                }
                            }
                        }
                        Err(true) => {
                            dp2.rate_drop.fetch_add(1, Relaxed);
                        }
                        Err(false) => {
                            dp2.chan_full.fetch_add(1, Relaxed);
                        }
                    }
                }
            });
        }
        let _ = r.devports.set(dps);
        let r3 = r.clone();
        tokio::spawn(async move {
            loop {
                sleep(Duration::from_secs(10)).await;
                dev_expire(&mut r3.devs.lock().unwrap(), Instant::now());
            }
        });
    }
    if let Some(addr) = cfg.metrics.clone() {
        let (ss, rl) = (sessions.clone(), relay.clone());
        tokio::spawn(metrics::serve(addr, move || {
            let (ss, rl) = (ss.clone(), rl.clone());
            Box::pin(async move {
                let list: Vec<(String, Arc<Session>)> = ss
                    .lock()
                    .await
                    .iter()
                    .map(|(k, v)| {
                        let sid: String = k[..4].iter().map(|b| format!("{b:02x}")).collect();
                        let site = rl
                            .as_ref()
                            .and_then(|r| {
                                v.site
                                    .get()
                                    .and_then(|p| r.snapshot().sites.get(p).map(|x| x.name.clone()))
                            })
                            .unwrap_or_default();
                        (format!("session=\"{sid}\",site=\"{site}\""), v.clone())
                    })
                    .collect();
                (list, rl)
            })
        }));
    }
    if !cfg.stats.is_zero() {
        let (ss, cfg2) = (sessions.clone(), cfg.clone());
        tokio::spawn(async move {
            loop {
                sleep(cfg2.stats).await;
                let list: Vec<_> = ss
                    .lock()
                    .await
                    .iter()
                    .map(|(k, v)| {
                        (
                            k[..4]
                                .iter()
                                .map(|b| format!("{b:02x}"))
                                .collect::<String>(),
                            v.clone(),
                        )
                    })
                    .collect();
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
                    eprintln!(
                        "[server] sessions_in_map={} sessions_live={}",
                        map.len(),
                        LIVE_SESSIONS.load(Relaxed)
                    );
                }
                let idle = cfg2.session_idle.as_nanos() as i64;
                let dead: Vec<[u8; 8]> = map
                    .iter()
                    .filter(|(_, s)| {
                        !s.lanes.iter().any(|l| l.alive.load(Relaxed))
                            && mono_ns() - s.last_rx.load(Relaxed) > idle
                    })
                    .map(|(k, _)| *k)
                    .collect();
                for k in dead {
                    if let Some(s) = map.remove(&k) {
                        for h in s.tasks.lock().unwrap().drain(..) {
                            h.abort();
                        }
                        if let (Some(r), Some(kid)) = (s.relay.get(), s.site.get()) {
                            let mut cur = r.current.lock().unwrap();
                            if cur.get(kid).map(|x| Arc::ptr_eq(x, &s)).unwrap_or(false) {
                                cur.remove(kid);
                            }
                        }
                    }
                }
            }
        });
    }
    if !cfg.listen_ws.is_empty() {
        // lanes over WebSocket: same session table, same handshake inside the stream; a plain 404 for anything that is not the upgrade on /u2n; per-address rate limit
        let wl = TcpListener::bind(&cfg.listen_ws).await.expect("listen-ws");
        tokio::spawn(ws_accept_loop(
            wl,
            cfg.clone(),
            sessions.clone(),
            relay.clone(),
            fwd,
        ));
    }
    if std::env::var_os("U2N_TEST_WS").is_some() {
        // test hook (tests/netns/faults.sh over ws): the plain -listen port speaks WebSocket instead of raw lanes
        ws_accept_loop(ln, cfg.clone(), sessions.clone(), relay.clone(), fwd).await;
        return;
    }
    let listen_udp = if std::env::var_os("U2N_TEST_UDP").is_some() && cfg.listen_udp.is_empty() {
        cfg.listen.clone()
    } else {
        cfg.listen_udp.clone()
    }; // test hook: UDP lanes also on the -listen address
    if !listen_udp.is_empty() {
        let us = UdpSocket::bind(&listen_udp).await.expect("listen-udp");
        set_udp_bufs_checked(&us, cfg.udpbuf.max(8 << 20), "the UDP lane socket");
        tokio::spawn(ulane::serve(
            Arc::new(us),
            cfg.clone(),
            sessions.clone(),
            relay.clone(),
            fwd,
        ));
    }
    if !cfg.listen_wss.is_empty() {
        let key_file = cfg.key_file.clone().unwrap_or_default();
        let (tcfg, pin) =
            match tls::server_config(cfg.tls_cert.as_deref(), cfg.tls_key.as_deref(), &key_file) {
                Ok(x) => x,
                Err(e) => {
                    eprintln!("-listen-wss: {e}");
                    std::process::exit(2);
                }
            };
        eprintln!(
            "[tls] wss on {}: certificate pin (give it to the clients as -tls-pin): {pin}",
            cfg.listen_wss
        );
        let wl = TcpListener::bind(&cfg.listen_wss)
            .await
            .expect("listen-wss");
        let acceptor = tokio_rustls::TlsAcceptor::from(tcfg);
        let (cfg, sessions, relay) = (cfg.clone(), sessions.clone(), relay.clone());
        tokio::spawn(async move {
            let limit: Mutex<HashMap<std::net::IpAddr, (Instant, u32)>> =
                Mutex::new(HashMap::new());
            loop {
                let (c, from) = match wl.accept().await {
                    Ok(x) => x,
                    Err(_) => continue,
                };
                if !accept_allowed(&limit, from.ip()) {
                    continue;
                }
                let (cfg, sessions, relay, acceptor) = (
                    cfg.clone(),
                    sessions.clone(),
                    relay.clone(),
                    acceptor.clone(),
                );
                tokio::spawn(async move {
                    tune_fd(&cfg, c.as_raw_fd());
                    let (fd, lport) = (
                        c.as_raw_fd(),
                        c.local_addr().map(|a| a.port() as u64).unwrap_or(0),
                    );
                    let n = Arc::new(AtomicU64::new(0));
                    let Ok(Ok(mut t)) = timeout(
                        Duration::from_secs(10),
                        acceptor.accept(CountIo { s: c, n: n.clone() }),
                    )
                    .await
                    else {
                        return;
                    };
                    let Ok(Ok(Some(_))) = timeout(
                        Duration::from_secs(10),
                        ws::server_upgrade(&mut t, ws::PATH),
                    )
                    .await
                    else {
                        return;
                    };
                    let (r, w) = tokio::io::split(t);
                    let ctl = ws::new_ctl();
                    let (r, w) = (
                        ws::WsRead::new(r, ctl.clone()),
                        ws::WsWrite::new(w, false, ctl.clone()),
                    );
                    // offsets are socket bytes: the CountIo counter covers the TLS handshake, the upgrade and every record
                    serve_lane(
                        cfg,
                        sessions,
                        relay,
                        fwd,
                        r,
                        w,
                        fd,
                        lport,
                        from.to_string(),
                        Some(WsHooks { wire: n, ctl }),
                        0,
                        2,
                    )
                    .await;
                });
            }
        });
    }
    loop {
        let (c, _) = match ln.accept().await {
            Ok(x) => x,
            Err(_) => continue,
        };
        let (cfg, sessions, relay) = (cfg.clone(), sessions.clone(), relay.clone());
        tokio::spawn(async move {
            tune_fd(&cfg, c.as_raw_fd());
            let peer_src = c.peer_addr().map(|a| a.to_string()).unwrap_or_default();
            let (fd, lport) = (
                c.as_raw_fd(),
                c.local_addr().map(|a| a.port() as u64).unwrap_or(0),
            );
            let (r, w) = c.into_split();
            serve_lane(
                cfg,
                sessions,
                relay,
                fwd,
                r,
                w,
                fd,
                lport,
                peer_src,
                None,
                (CH_LEN + SRV_ACK) as u64,
                0,
            )
            .await;
        });
    }
}

async fn ws_accept_loop(
    wl: TcpListener,
    cfg: Cfg,
    sessions: Arc<tokio::sync::Mutex<HashMap<[u8; 8], Arc<Session>>>>,
    relay: Option<Arc<Relay>>,
    fwd: SocketAddr,
) {
    let limit: Mutex<HashMap<std::net::IpAddr, (Instant, u32)>> = Mutex::new(HashMap::new());
    loop {
        let (c, from) = match wl.accept().await {
            Ok(x) => x,
            Err(_) => continue,
        };
        if !accept_allowed(&limit, from.ip()) {
            continue; // dropped without an answer
        }
        let (cfg, sessions, relay) = (cfg.clone(), sessions.clone(), relay.clone());
        tokio::spawn(async move {
            let mut c = c;
            tune_fd(&cfg, c.as_raw_fd());
            let Ok(Ok(Some(up))) = timeout(
                Duration::from_secs(10),
                ws::server_upgrade(&mut c, ws::PATH),
            )
            .await
            else {
                return;
            };
            let (fd, lport) = (
                c.as_raw_fd(),
                c.local_addr().map(|a| a.port() as u64).unwrap_or(0),
            );
            let (r, w) = c.into_split();
            let ctl = ws::new_ctl();
            let (r, w) = (
                ws::WsRead::new(r, ctl.clone()),
                ws::WsWrite::new(w, false, ctl.clone()),
            );
            let hooks = WsHooks {
                wire: w.wire.clone(),
                ctl,
            };
            serve_lane(
                cfg,
                sessions,
                relay,
                fwd,
                r,
                w,
                fd,
                lport,
                from.to_string(),
                Some(hooks),
                up,
                1,
            )
            .await;
        });
    }
}

/// one accepted connection on any transport, after the transport is ready (tcp: right away; ws: upgraded): the U2N4 handshake, session lookup/creation, then the lane
#[allow(clippy::too_many_arguments)]
/// what the transport-independent part of the server handshake produces
struct Authed {
    s: Arc<Session>,
    pk: PubKey,
    sid: [u8; 8],
    idx: usize,
    n: usize,
    cnonce: [u8; 16],
}

/// the server side of U2N4 that does not depend on the transport: parse the client message, check that its public key is listed and its signature over `challenge` verifies, find or create the session
async fn auth_session(
    cfg: &Cfg,
    sessions: &Arc<tokio::sync::Mutex<HashMap<[u8; 8], Arc<Session>>>>,
    relay: &Option<Arc<Relay>>,
    fwd: SocketAddr,
    hs: &[u8; CLI_HS],
    challenge: &[u8; 32],
    peer_src: &str,
    ext: &[u8],
) -> Option<Authed> {
    let mut pk: PubKey = [0u8; 32];
    pk.copy_from_slice(&hs[..32]);
    let mut sid = [0u8; 8];
    sid.copy_from_slice(&hs[32..40]);
    let (idx, n) = (hs[40] as usize, hs[41] as usize);
    let mut cnonce = [0u8; 16];
    cnonce.copy_from_slice(&hs[42..58]);
    if n == 0 || n > 64 || idx >= n {
        return None;
    }
    // who is this? only a public key listed in the peers file gets in; then the signature must verify
    let Some(relay_ref) = relay.as_ref() else {
        return None; // no -peers: nobody is allowed
    };
    relay_ref.refresh();
    let table = relay_ref.snapshot();
    let Some(site) = table.sites.get(&pk) else {
        return None; // unknown public key
    };
    let Ok(vk) = VerifyingKey::from_bytes(&pk) else {
        return None;
    };
    let Ok(sig) = Signature::from_slice(&hs[58..]) else {
        return None;
    };
    if vk
        .verify(
            &hs_msg_client(challenge, &pk, &sid, idx as u8, n as u8, &cnonce, ext),
            &sig,
        )
        .is_err()
    {
        return None;
    }
    let key_id = pk;
    // lookup and creation under one lock, so lanes that connect at the same moment share one session
    let s = {
        let mut map = sessions.lock().await;
        match map.get(&sid).cloned() {
            Some(s) => {
                if s.site.get() != Some(&key_id) {
                    return None; // a lane of another client's key cannot join this session
                }
                s
            }
            None => {
                let udp = match UdpSocket::bind("127.0.0.1:0").await {
                    Ok(u) => u,
                    Err(_) => return None,
                };
                if udp.connect(fwd).await.is_err() {
                    return None;
                }
                set_udp_bufs_checked(&udp, cfg.udpbuf, "-udpbuf");
                // relay mode: the site's own bucket and CoDel target
                let mut cfg_s = cfg.clone();
                if let Some(site) = table.sites.get(&key_id) {
                    if site.rate > 0 {
                        cfg_s.rate = site.rate;
                    }
                    if !site.intake.is_zero() {
                        cfg_s.intake = site.intake;
                        cfg_s.udpbuf = cfg_s.udpbuf.max(4 << 20);
                    }
                }
                let s = Session::new(&cfg_s, n, Arc::new(udp), true);
                let _ = s.site.set(key_id);
                *s.src.lock().unwrap() = peer_src.to_string();
                if let Some(r) = relay {
                    let _ = s.relay.set(r.clone());
                    r.sites_pub
                        .lock()
                        .unwrap()
                        .insert(key_id, peer_src.to_string());
                    let old = r.current.lock().unwrap().insert(key_id, s.clone());
                    if let Some(o) = old {
                        // the newest authenticated session of a key id serves its site: a restarted client, or (if a key leaked) a takeover
                        r.takeover.fetch_add(1, Relaxed);
                        eprintln!(
                            "[relay] site_takeover site={} key={} old_src={} new_src={}",
                            site.name,
                            pub_b64(&key_id),
                            o.src.lock().unwrap(),
                            peer_src
                        );
                        map.retain(|_, x| {
                            if Arc::ptr_eq(x, &o) {
                                for h in x.tasks.lock().unwrap().drain(..) {
                                    h.abort();
                                }
                                false
                            } else {
                                true
                            }
                        });
                    }
                }
                map.insert(sid, s.clone());
                let s2 = s.clone();
                let h = tokio::spawn(async move {
                    if s2.cfg.batch > 1 {
                        let mut rb = RecvBatch::new(s2.cfg.batch);
                        while let Ok(n) = read_batch(&s2.udp, &mut rb).await {
                            let mut clk = Clk::default();
                            for i in 0..n {
                                s2.intake_clk(rb.packet(i), 0, &mut clk).await;
                            }
                        }
                    } else {
                        let mut buf = vec![0u8; 65536];
                        while let Ok(k) = s2.udp.recv(&mut buf).await {
                            s2.intake(&buf[..k], 0).await;
                        }
                    }
                });
                s.tasks.lock().unwrap().push(h.abort_handle());
                s
            }
        }
    };
    if idx >= s.lanes.len() {
        return None;
    }
    Some(Authed {
        s,
        pk,
        sid,
        idx,
        n,
        cnonce,
    })
}

/// the server's answer: ok + epoch + a signature over the transcript (proves the server key to the client)
fn server_ack(sk: &SigningKey, a: &Authed, challenge: &[u8; 32], ext: &[u8]) -> Vec<u8> {
    let epoch = a.s.epoch_mine;
    let sig = sk.sign(&hs_msg_server(
        challenge,
        &a.cnonce,
        &a.pk,
        &a.sid,
        a.idx as u8,
        a.n as u8,
        epoch,
        ext,
    ));
    let mut ack = Vec::with_capacity(SRV_ACK);
    ack.push(1);
    ack.extend_from_slice(&epoch.to_le_bytes());
    ack.extend_from_slice(&sig.to_bytes());
    ack
}

async fn serve_lane<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    cfg: Cfg,
    sessions: Arc<tokio::sync::Mutex<HashMap<[u8; 8], Arc<Session>>>>,
    relay: Option<Arc<Relay>>,
    fwd: SocketAddr,
    mut r: R,
    mut w: W,
    fd: i32,
    lport: u64,
    peer_src: String,
    wsh: Option<WsHooks>,
    base: u64,
    transport: u8,
) {
    let Some(sk) = cfg.ident.clone() else {
        return;
    };
    let mut challenge = [0u8; 32];
    getrandom::getrandom(&mut challenge).unwrap();
    let mut ch = [0u8; CH_LEN];
    ch[..4].copy_from_slice(MAGIC4);
    ch[4..].copy_from_slice(&challenge);
    if w.write_all(&ch).await.is_err() {
        return;
    }
    let mut hs = [0u8; CLI_HS];
    if !matches!(
        timeout(Duration::from_secs(10), r.read_exact(&mut hs)).await,
        Ok(Ok(_))
    ) {
        return;
    }
    let Some(a) = auth_session(
        &cfg,
        &sessions,
        &relay,
        fwd,
        &hs,
        &challenge,
        &peer_src,
        &[],
    )
    .await
    else {
        return;
    };
    set_pacing(&cfg, fd, a.n);
    let ack = server_ack(&sk, &a, &challenge, &[]);
    if w.write_all(&ack).await.is_err() {
        return;
    }
    let (s, idx) = (a.s, a.idx);
    let l = s.lanes[idx].clone();
    l.reconnects.fetch_add(1, Relaxed);
    l.transport.store(transport, Relaxed);
    run_lane(s, l, r, w, fd, lport, base, wsh).await; // base: what this end wrote outside the counter (tcp: the challenge and the answer; ws: the upgrade answer)
}

fn lane_retx(fd: i32) -> (u64, u64) {
    if fd < 0 {
        return (0, 0);
    }
    let mut buf = [0u8; 256];
    let mut len = buf.len() as u32;
    let r = unsafe {
        libc::getsockopt(
            fd,
            libc::IPPROTO_TCP,
            11,
            buf.as_mut_ptr() as *mut libc::c_void,
            &mut len,
        )
    };
    if r != 0 || len < 104 {
        return (0, 0);
    }
    let segs = u32::from_ne_bytes([buf[100], buf[101], buf[102], buf[103]]) as u64;
    let bytes = if len >= 216 {
        u64::from_ne_bytes([
            buf[208], buf[209], buf[210], buf[211], buf[212], buf[213], buf[214], buf[215],
        ])
    } else {
        segs * 1448
    };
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
    let hist: Vec<String> = s
        .hold_hist
        .iter()
        .map(|h| h.load(Relaxed).to_string())
        .collect();
    let mut line = format!("[{}] delivered={} reordered={} late={} (dropped {}, dup {}) skipped={} drops={} held={} fast_tx={} fast_rx={} wait={}ms oversize={} hold_hist={} hold_max_ms={:.1} overflow={} rate_blocked_ms={} iq_codel={} iq_cap={} iq_peak={} iq_hist={} rate_now={} rate_min={} rate_max={} rate_changes={} resets={} redials={} rests={} rest_ok={} rest_bad={} rest_ms={} retx_segs={} retx_bytes={} cwnd4_ep={} cwnd4_max_ms={:.0} loss_entries={} recov_entries={} fast_drop={} udp_out_drop={} chan_drop={} relay_fwd={} relay_no_route={} relay_down={} site_takeover={} lanes:", name, s.delivered.load(Relaxed), s.reordered.load(Relaxed),
        s.late.load(Relaxed), s.late_dropped.load(Relaxed), s.dup_dropped.load(Relaxed), s.skipped.load(Relaxed), s.drops.load(Relaxed), held, s.fast_tx.load(Relaxed), s.fast_rx.load(Relaxed), s.wait_ns.load(Relaxed) / 1_000_000, s.oversize.load(Relaxed), hist.join(","), s.hold_max_ns.load(Relaxed) as f64 / 1e6, s.overflow_skips.load(Relaxed), s.bucket_blocked_ns.load(Relaxed) / 1_000_000, s.iq_codel.load(Relaxed), s.iq_cap.load(Relaxed), s.iq_peak.get(), s.iq_hist.iter().map(|h| h.load(Relaxed).to_string()).collect::<Vec<_>>().join(","), s.rate_kbit.load(Relaxed) / 1000, s.ra_min.load(Relaxed) / 1000, s.ra_max.load(Relaxed) / 1000, s.ra_changes.load(Relaxed), s.resets.load(Relaxed), s.redials.load(Relaxed), s.rests.load(Relaxed), s.rest_ok.load(Relaxed), s.rest_bad.load(Relaxed), s.rest_ms.load(Relaxed), rsegs, rbytes,
        s.lanes.iter().map(|l| l.cw4_episodes.load(Relaxed)).sum::<u64>(), s.lanes.iter().map(|l| l.cw4_longest_ns.load(Relaxed)).max().unwrap_or(0) as f64 / 1e6,
        s.lanes.iter().map(|l| l.loss_entries.load(Relaxed)).sum::<u64>(), s.lanes.iter().map(|l| l.recov_entries.load(Relaxed)).sum::<u64>(), s.lanes.iter().map(|l| l.fdrop.load(Relaxed)).sum::<u64>(), s.udp_out_drop.load(Relaxed), s.chan_drop.load(Relaxed), s.relay.get().map(|r| r.fwd.load(Relaxed)).unwrap_or(0), s.relay.get().map(|r| r.no_route.load(Relaxed)).unwrap_or(0), s.relay.get().map(|r| r.route_down.load(Relaxed)).unwrap_or(0), s.relay.get().map(|r| r.takeover.load(Relaxed)).unwrap_or(0));
    for l in &s.lanes {
        line += &format!(" {}{{up={} tx={} rx={} q={}/{} re={} wr={} wb={} busy={} rwnd={} sndl={} dr={} pr={} cw={} ua={} ca={} ns={} lp={} rb={} sb={} tr={}}}", l.idx, l.alive.load(Relaxed) as u8, l.tx_pk.load(Relaxed), l.rx_pk.load(Relaxed),
            l.qlen.load(Relaxed), l.cap.load(Relaxed), l.reconnects.load(Relaxed), l.wr.load(Relaxed), l.wb.load(Relaxed), l.d_busy.load(Relaxed), l.d_rwnd.load(Relaxed), l.d_sndl.load(Relaxed), l.d_dr.load(Relaxed), l.d_pr.load(Relaxed), l.d_cw.load(Relaxed), l.d_ua.load(Relaxed), l.d_ca.load(Relaxed), l.d_ns.load(Relaxed), l.lport.load(Relaxed), l.d_bretx.load(Relaxed), l.d_bsent.load(Relaxed), tname(l.transport.load(Relaxed)));
    }
    eprintln!("{line}");
}

/// where the worker count came from (D12)
#[derive(Clone, Copy, Debug, PartialEq)]
enum ThreadSource {
    Flag,
    Env,
    Auto,
}

/// D12, the default when neither -threads nor TOKIO_WORKER_THREADS is given. x86: 1 (S17: one worker costs 15-17 us per received packet,
/// two 20-33; an x86 reaches ~500 Mbit on one). Other arches: 2 from 4 cpus up (Pi 4: 146 -> 195 Mbit with 2, nothing more with 3), else 1
/// (a 2-core router needs its other core for WireGuard). Never more than 2. `cpus` None (available_parallelism failed): 1.
fn auto_threads(arch: &str, cpus: Option<usize>) -> usize {
    match cpus {
        Some(n) if n >= 4 && !matches!(arch, "x86_64" | "x86") => 2,
        _ => 1,
    }
}

/// -threads wins, then a valid TOKIO_WORKER_THREADS (a number >= 1; anything else is ignored), then the auto rule
fn choose_threads(
    flag: Option<usize>,
    env: Option<&str>,
    arch: &str,
    cpus: Option<usize>,
) -> (usize, ThreadSource) {
    if let Some(n) = flag {
        return (n.max(1), ThreadSource::Flag);
    }
    if let Some(n) = env
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&n| n >= 1)
    {
        return (n, ThreadSource::Env);
    }
    (auto_threads(arch, cpus), ThreadSource::Auto)
}

/// D11: on a static musl build, warn once when the kernel's vDSO has no DT_HASH (GNU_HASH only, e.g. Ubuntu's raspi kernels): musl's vDSO
/// lookup needs DT_HASH, so every clock read becomes a system call. No behaviour change; exported as udp2nlane_vdso_clock_fast.
fn vdso_check() {
    if !cfg!(target_env = "musl") {
        return;
    }
    let base = unsafe { libc::getauxval(libc::AT_SYSINFO_EHDR) } as usize;
    if base == 0 {
        return;
    }
    // the vDSO is the kernel's own ELF image mapped into this process: read it in place, but only inside its mapping as
    // /proc/self/maps gives it (about 2 pages); an offset of an unusual layout outside it is refused (None: no warning), never read
    let Some(len) = std::fs::read_to_string("/proc/self/maps")
        .ok()
        .and_then(|m| vdso_len(&m, base))
    else {
        return;
    };
    let rd = |off: usize, n: usize| -> Option<&'static [u8]> {
        in_image(len, off, n)
            .then(|| unsafe { std::slice::from_raw_parts((base + off) as *const u8, n) })
    };
    if elf_dyn_has_hash(rd) == Some(false) {
        metrics::VDSO_CLOCK_FAST.store(false, Relaxed);
        eprintln!("[start] warning: this kernel's vDSO has no DT_HASH (GNU_HASH only), so this static musl build reads the clock by system call (more CPU under load); use the glibc build (udp2nlane-aarch64-gnu) on this host");
    }
}

/// the length of the [vdso] mapping that starts at `base`, from /proc/self/maps text (None: not found, or it does not start at `base`)
fn vdso_len(maps: &str, base: usize) -> Option<usize> {
    let line = maps.lines().find(|l| l.trim_end().ends_with("[vdso]"))?;
    let (a, b) = line.split_whitespace().next()?.split_once('-')?;
    let (a, b) = (
        usize::from_str_radix(a, 16).ok()?,
        usize::from_str_radix(b, 16).ok()?,
    );
    (a == base && b > a).then_some(b - a)
}

/// bytes off..off+n lie inside an image of `len` bytes (no overflow)
fn in_image(len: usize, off: usize, n: usize) -> bool {
    off.checked_add(n).is_some_and(|e| e <= len)
}

/// does an ELF64 little-endian image have DT_HASH in its dynamic section? `rd(offset, len)` returns those bytes of the image (None = out of range).
/// None if it is not such an image or has no PT_DYNAMIC.
fn elf_dyn_has_hash<'a>(rd: impl Fn(usize, usize) -> Option<&'a [u8]>) -> Option<bool> {
    let h = rd(0, 64)?;
    if &h[..4] != b"\x7fELF" || h[4] != 2 || h[5] != 1 {
        return None; // not ELF64 LE
    }
    let u16at = |b: &[u8], o: usize| u16::from_le_bytes([b[o], b[o + 1]]) as usize;
    let u64at = |b: &[u8], o: usize| u64::from_le_bytes(b[o..o + 8].try_into().unwrap());
    let (phoff, phent, phnum) = (u64at(h, 0x20) as usize, u16at(h, 0x36), u16at(h, 0x38));
    if phent < 56 || phnum > 64 {
        return None;
    }
    for i in 0..phnum {
        let ph = rd(phoff + i * phent, 56)?;
        if u32::from_le_bytes(ph[..4].try_into().unwrap()) != 2 {
            continue; // not PT_DYNAMIC
        }
        // the dynamic section is found by p_offset: in the kernel's vDSO (one image mapped from its start) p_offset equals
        // p_vaddr minus the first PT_LOAD's p_vaddr, so the offset from the mapping's base is the right address
        let (off, size) = (u64at(ph, 8) as usize, u64at(ph, 0x20) as usize);
        let d = rd(off, size.min(16 * 256))?;
        for e in d.as_chunks::<16>().0 {
            match u64at(&e[..], 0) {
                0 => break,             // DT_NULL
                4 => return Some(true), // DT_HASH
                _ => {}
            }
        }
        return Some(false);
    }
    None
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
    // the lane clock's origin: process start
    let _ = mono_ns();
    // worker threads: -threads N, else TOKIO_WORKER_THREADS, else the auto rule (D12): on the link one worker cost 15-17 us per received packet against 20-33 with two and 25-45 with one per core (S17), and it does not fight WireGuard
    // for the cores of a small router; use 2 above about 500 Mbit on x86, above about 150 Mbit on a Pi-class aarch64 host (Pi 4: 146 -> 195 Mbit
    // with 2, 3 gave no more and cost about 10 % more CPU per MB), or on a relay that serves several sites at once
    // 0.1.2-obs D12: with neither given, the count comes from the arch and the cores (auto_threads)
    let args: Vec<String> = std::env::args().collect();
    let env = std::env::var("TOKIO_WORKER_THREADS").ok();
    let (threads, src) = choose_threads(
        thread_arg(&args),
        env.as_deref(),
        std::env::consts::ARCH,
        std::thread::available_parallelism().ok().map(|n| n.get()),
    );
    metrics::WORKERS_AUTO.store(src == ThreadSource::Auto, Relaxed);
    let help = args
        .iter()
        .skip(1)
        .any(|a| matches!(a.as_str(), "-h" | "--help" | "-help"));
    if matches!(args.get(1).map(|a| a.as_str()), Some("client" | "server")) && !help {
        let why = match src {
            ThreadSource::Flag => "-threads".to_string(),
            ThreadSource::Env => "TOKIO_WORKER_THREADS".to_string(),
            ThreadSource::Auto => format!(
                "auto: {}, {} cpus",
                std::env::consts::ARCH,
                std::thread::available_parallelism()
                    .map(|n| n.get().to_string())
                    .unwrap_or_else(|_| "?".into())
            ),
        };
        eprintln!(
            "[start] udp2nlane {} ({}) {}: {threads} worker{} ({why})",
            env!("CARGO_PKG_VERSION"),
            env!("U2N_GIT"),
            args[1],
            if threads == 1 { "" } else { "s" }
        );
        vdso_check();
    }
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(threads)
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(real_main());
}

async fn real_main() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() >= 2 && (args[1] == "version" || args[1] == "--version") {
        println!(
            "udp2nlane {} ({})",
            env!("CARGO_PKG_VERSION"),
            env!("U2N_GIT")
        );
        return;
    }
    if args.len() >= 2 && matches!(args[1].as_str(), "help" | "-h" | "--help" | "-help")
        || args.len() >= 3
            && args[2..]
                .iter()
                .any(|a| matches!(a.as_str(), "-h" | "--help" | "-help"))
    {
        print!("{}", help_text());
        return;
    }
    if args.len() >= 2 && args[1] == "genkey" {
        // like `wg genkey`: a new private key (base64), to a file with umask 077; `udp2nlane pubkey < private` prints the public key
        let mut seed = [0u8; 32];
        getrandom::getrandom(&mut seed).unwrap();
        println!("{}", B64.encode(seed));
        return;
    }
    if args.len() >= 2 && args[1] == "pubkey" {
        let mut t = String::new();
        let _ = std::io::Read::read_to_string(&mut std::io::stdin(), &mut t);
        match B64
            .decode(t.trim())
            .ok()
            .and_then(|b| <[u8; 32]>::try_from(b).ok())
        {
            Some(seed) => println!(
                "{}",
                pub_b64(&SigningKey::from_bytes(&seed).verifying_key().to_bytes())
            ),
            None => {
                eprintln!("pubkey: expected a base64 private key on stdin (udp2nlane genkey)");
                std::process::exit(1);
            }
        }
        return;
    }
    if args.len() < 2 || (args[1] != "client" && args[1] != "server") {
        eprintln!("usage: udp2nlane genkey | pubkey < private\n       udp2nlane server -listen A -forward A -key-file PRIV -peers FILE [options]\n       udp2nlane client -listen A -connect A -key-file PRIV -server-key PUBLIC [-lanes N] [options]");
        std::process::exit(2);
    }
    let mut cfg = parse(&args[2..]);
    TAIL_REPAIR.store(cfg.lane_tail_repair, Relaxed);
    SLID_REPAIR.store(cfg.lane_slid_repair, Relaxed);
    PROBE_RUN.store(cfg.lane_probe_run, Relaxed);
    REORDER_ADAPT.store(cfg.lane_reorder_adapt, Relaxed);
    if cfg.listen.is_empty() {
        eprintln!("-listen is required");
        std::process::exit(2);
    }
    match cfg.key_file.as_deref().map(load_signing) {
        Some(Ok(k)) => cfg.ident = Some(Arc::new(k)),
        Some(Err(e)) => {
            eprintln!("-key-file: {e}");
            std::process::exit(2);
        }
        None => {
            eprintln!("-key-file PRIVATE is required (create one with: udp2nlane genkey)");
            std::process::exit(2);
        }
    }
    if args[1] == "client" {
        match cfg.server_key.as_deref().map(parse_pub) {
            Some(Ok(k)) => cfg.server_pub = Some(k),
            Some(Err(e)) => {
                eprintln!("-server-key: {e}");
                std::process::exit(2);
            }
            None => {
                eprintln!("-server-key PUBLIC is required: the client only talks to the server it has the public key of");
                std::process::exit(2);
            }
        }
    } else if cfg.peers.is_none() {
        eprintln!("server needs -peers FILE (the public keys that may connect)");
        std::process::exit(2);
    }
    if args[1] == "client" && (cfg.lanes == 0 || cfg.lanes > 64) {
        eprintln!("-lanes must be between 1 and 64");
        std::process::exit(2);
    }
    if args[1] == "client" {
        if cfg.connect.is_empty()
            && cfg.connect_ws.is_empty()
            && cfg.connect_wss.is_empty()
            && cfg.connect_udp.is_empty()
        {
            eprintln!("client needs -connect (or -connect-ws, -connect-wss, -connect-udp)");
            std::process::exit(2);
        }
        if !cfg.connect_wss.is_empty() {
            match tls::client_config(cfg.tls_pin.as_deref(), cfg.tls_ca.as_deref()) {
                Ok(t) => cfg.tls_client = Some(t),
                Err(e) => {
                    eprintln!("-connect-wss: {e}");
                    std::process::exit(2);
                }
            }
        }
        if let Some(addr) = cfg.metrics.clone() {
            tokio::spawn(metrics::serve(addr, || {
                Box::pin(async {
                    (
                        metrics::CLIENT_SESSIONS
                            .lock()
                            .unwrap()
                            .iter()
                            .map(|s| ("session=\"client\"".to_string(), s.clone()))
                            .collect(),
                        None,
                    )
                })
            }));
        }
        run_client(vec![cfg]).await;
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

    #[test]
    fn a_short_socket_buffer_grant_gives_one_clear_warning() {
        // a host where 4 MiB was asked with rmem_max 212992: the kernel reports 2 x 212992
        let w = udpbuf_warning("-udpbuf", 4 << 20, 425_984, Some(212_992)).expect("short grant");
        assert_eq!(
            w,
            "warning: -udpbuf asked 4194304 bytes, the kernel granted 425984 (net.core.rmem_max = 212992): raise net.core.rmem_max and net.core.wmem_max, see docs/handbook/limits.md"
        );
        // a full grant reads 2 x asked (Linux doubles it): no warning; nor when nothing was asked or the value could not be read
        assert_eq!(
            udpbuf_warning("-udpbuf", 4 << 20, 8 << 20, Some(16 << 20)),
            None
        );
        assert_eq!(udpbuf_warning("-udpbuf", 0, 4608, Some(212_992)), None);
        assert_eq!(udpbuf_warning("-udpbuf", 4 << 20, 0, None), None);
        // one byte short of the full grant warns; rmem_max unreadable says so
        assert!(udpbuf_warning("the UDP lane socket", 1000, 1999, None)
            .unwrap()
            .contains("(net.core.rmem_max = unknown)"));
    }

    #[tokio::test]
    async fn set_udp_bufs_reads_the_grant_back() {
        let u = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        // 64 KiB fits under any stock rmem_max: the kernel reports double
        assert_eq!(set_udp_bufs(&u, 64 << 10), 2 * (64 << 10));
        // 1 GiB is capped at rmem_max (unless the host allows it): the read-back shows the cap and the warning condition holds
        let max = read_rmem_max().unwrap_or(0);
        if max > 0 && max < 1 << 30 {
            let got = set_udp_bufs(&u, 1 << 30);
            assert_eq!(got, 2 * max);
            assert!(udpbuf_warning("-udpbuf", 1 << 30, got, Some(max)).is_some());
        }
        let got = set_udp_bufs(&u, 64 << 10);
        assert_eq!(rcvbuf_of(u.as_raw_fd()), got);
    }

    #[test]
    fn a_udp_lane_under_the_cap_gets_no_weight_penalty() {
        // a UDP lane with the cap on: exempt; lab bit 32768 restores the rule
        assert!(weight_exempt(true, true, false));
        assert!(!weight_exempt(true, true, true));
        // no cap (a mixed session, -lane-cap 0): the rule applies to UDP lanes as before
        assert!(!weight_exempt(true, false, false));
        // TCP and WebSocket lanes: always the rule
        assert!(!weight_exempt(false, true, false));
        assert!(!weight_exempt(false, false, false));
    }

    #[test]
    fn the_weight_penalty_is_unchanged_for_the_lanes_that_keep_it() {
        let k = 16;
        // 0.3 % against siblings at 0: 3 x 16 = 48 frames; 2 % and above: capped at 20 x 16 = 320
        assert_eq!(
            weight_penalty(Some(0.31), MIN_RETX_BYTES, &[0.0, 0.0], k),
            49
        );
        assert_eq!(
            weight_penalty(Some(2.0), MIN_RETX_BYTES, &[0.0, 0.0], k),
            320
        );
        assert_eq!(
            weight_penalty(Some(9.0), MIN_RETX_BYTES, &[0.0, 0.0], k),
            320
        );
        // relative to the median of the others
        assert_eq!(
            weight_penalty(Some(1.5), MIN_RETX_BYTES, &[0.5, 0.4], k),
            32
        );
        // at or below 0.3 %, too few bytes, or no window yet: none
        assert_eq!(weight_penalty(Some(0.3), MIN_RETX_BYTES, &[0.0], k), 0);
        assert_eq!(weight_penalty(Some(5.0), MIN_RETX_BYTES - 1, &[0.0], k), 0);
        assert_eq!(weight_penalty(None, MIN_RETX_BYTES, &[0.0], k), 0);
    }

    fn cfg() -> Cfg {
        let mut c = parse(&[]);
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
    async fn reorder_ring_grows_and_keeps_held_packets() {
        let (s, _rx) = session(2).await;
        let mut rb = new_reorder_n(1024);
        rb.started = true;
        let mut out = Vec::new();
        for seq in [1u32, 3, 700, 1000] {
            {
                let mut v = vec![seq as u8; 10];
                v.push(0);
                s.push_owned(&mut rb, &mut out, seq, v);
            }
        }
        grow_reorder(&mut rb, 8192);
        assert_eq!(rb.slots.len(), 8192);
        s.push_owned(&mut rb, &mut out, 0, vec![0; 11]);
        s.push_owned(&mut rb, &mut out, 2, vec![2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 0]);
        assert_eq!(rb.next, 4, "0..3 flushed in order after the ring grew");
        assert_eq!(rb.held, 2);
    }

    #[tokio::test]
    async fn every_expired_gap_is_skipped_in_one_pass() {
        let (s, rx) = session(2).await;
        let mut rb = new_reorder();
        let mut out = Vec::new();
        for seq in [1u32, 3, 5] {
            {
                let mut v = vec![seq as u8; 10];
                v.push(0);
                s.push_owned(&mut rb, &mut out, seq, v);
            } // gaps at 0, 2, 4 (the last byte is the channel)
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
            let n = tokio::time::timeout(Duration::from_secs(1), rx.recv(&mut buf))
                .await
                .unwrap()
                .unwrap();
            assert_eq!((n, buf[0]), (10, want));
        }
    }

    fn args(a: &[&str]) -> Vec<String> {
        a.iter().map(|x| x.to_string()).collect()
    }

    /// the error of a command line that must be refused (Cfg has no Debug, so the Ok side is dropped first)
    fn perr(a: &[&str]) -> String {
        try_parse(&args(a)).map(|_| ()).unwrap_err()
    }

    #[test]
    fn mistyped_numbers_and_durations_name_the_flag() {
        for (a, flag) in [
            (&["-lanes", "x"][..], "-lanes"),
            (&["-lane-weight", "x"], "-lane-weight"),
            (&["-batch", "x"], "-batch"),
            (&["-lane-gather-us", "x"], "-lane-gather-us"),
            (&["-lane-probe-run", "x"], "-lane-probe-run"),
            (&["-wait", "x"], "-wait"),
            (&["-intake-delay", "5xs"], "-intake-delay"),
            (&["-stats", "x"], "-stats"),
            (&["-rate-total", "fast"], "-rate-total"),
            (&["-session-idle", "x"], "-session-idle"),
            (&["-threads", "x"], "-threads"),
        ] {
            let e = try_parse(&args(a))
                .err()
                .unwrap_or_else(|| panic!("{a:?} must be an error"));
            assert!(e.contains(flag) && e.contains("bad value"), "{a:?}: {e}");
        }
        // valid values keep their meaning
        assert_eq!(
            try_parse(&args(&["-wait", "500ms"])).unwrap().wait,
            Duration::from_millis(500)
        );
        assert_eq!(
            try_parse(&args(&["-wait", "2s"])).unwrap().wait,
            Duration::from_secs(2)
        );
        assert_eq!(
            try_parse(&args(&["-wait", "500"])).unwrap().wait,
            Duration::from_millis(500)
        );
        assert_eq!(try_parse(&args(&["-batch", "500"])).unwrap().batch, 64);
        assert_eq!(try_parse(&args(&["-lanes", "6"])).unwrap().lanes, 6);
    }

    #[test]
    fn a_flag_without_a_value_or_with_a_flag_as_value_is_an_error() {
        assert!(perr(&["-lossless"]).contains("-lossless needs a value"));
        let e = perr(&["-lossless", "-lanes", "4"]);
        assert!(e.contains("-lossless needs a value"), "{e}");
        assert!(perr(&["-nosuchflag", "1"]).contains("unknown flag -nosuchflag"));
        // an empty value is a value (-cc "" means the system default)
        assert_eq!(try_parse(&args(&["-cc", ""])).unwrap().cc, "");
        // both spellings of a flag work
        assert_eq!(try_parse(&args(&["--lanes", "6"])).unwrap().lanes, 6);
    }

    #[test]
    fn booleans_keep_one_and_zero_and_accept_the_words() {
        // '1' and '0' mean what they meant for every flag, whether it used to read "== 1" or "!= 0"
        for f in [
            "udp-gso",
            "hedge",
            "lossless",
            "lane-rest",
            "lane-redial",
            "rtt-auto",
            "lane-redial-wait",
            "lane-redial-floor",
            "lane-tail-repair",
            "lane-slid-repair",
            "lane-reorder-adapt",
            "udp-wait-auto",
            "epoch",
            "test-kill-rst",
        ] {
            assert!(try_parse(&args(&[&format!("-{f}"), "1"])).is_ok(), "{f} 1");
            assert!(try_parse(&args(&[&format!("-{f}"), "0"])).is_ok(), "{f} 0");
            assert!(
                perr(&[&format!("-{f}"), "maybe"]).contains("bad value"),
                "{f} maybe"
            );
        }
        let c = |a: &[&str]| try_parse(&args(a)).unwrap();
        assert!(c(&["-lane-gso", "1"]).lane_gso && !c(&["-lane-gso", "0"]).lane_gso);
        assert!(!c(&[]).lane_pace, "pacing is off by default");
        assert!(c(&["-lane-pace", "1"]).lane_pace && !c(&["-lane-pace", "0"]).lane_pace);
        assert!(c(&["-lane-gso", "true"]).lane_gso && !c(&["-lane-gso", "off"]).lane_gso);
        assert!(
            c(&["-udp-gso", "true"]).udp_gso
                && !c(&["-udp-gso", "false"]).udp_gso
                && c(&["-udp-gso", "on"]).udp_gso
        );
        assert!(c(&["-lane-cap", "1"]).lane_cap && !c(&["-lane-cap", "0"]).lane_cap);
        assert!(
            c(&[]).codel_interval_auto && !c(&["-codel-interval-auto", "0"]).codel_interval_auto
        );
        assert_eq!(c(&[]).cap_qfloor_ms, 5.0);
        assert_eq!(c(&["-cap-qfloor-ms", "2.5"]).cap_qfloor_ms, 2.5);
        assert!(c(&["-lane-gro", "1"]).lane_gro && !c(&["-lane-gro", "0"]).lane_gro);
        assert!(
            c(&["-behind-proxy", "1"]).behind_proxy && !c(&["-behind-proxy", "0"]).behind_proxy
        );
        assert!(c(&["-hedge", "1"]).hedge && !c(&["-hedge", "0"]).hedge);
    }

    #[test]
    fn threads_are_read_with_one_or_two_dashes() {
        assert_eq!(
            thread_arg(&args(&["udp2nlane", "client", "-threads", "2"])),
            Some(2)
        );
        assert_eq!(
            thread_arg(&args(&["udp2nlane", "client", "--threads", "3"])),
            Some(3)
        );
        assert_eq!(
            thread_arg(&args(&["udp2nlane", "client", "-lanes", "4"])),
            None
        );
        assert!(try_parse(&args(&["--threads", "2"])).is_ok());
        assert!(perr(&["-threads", "0"]).contains("bad value for -threads"));
    }

    #[test]
    fn the_help_table_the_parser_and_the_initialiser_cannot_drift() {
        let c = parse(&[]);
        // 1. every flag of the table is accepted by the parser with its own default (the default is read from the initialiser)
        for (name, _, _) in FLAGS {
            let d = default_of(&c, name);
            assert_ne!(d, "?", "no default for -{name}");
            let value_args: Vec<&str> = if d.starts_with('(') || d.contains(' ') {
                continue;
            } else {
                vec![name, &d]
            };
            let flag = format!("-{}", value_args[0]);
            // flags whose default is a path or address string are not parseable as such: only numbers, durations and 0/1 are round-tripped
            if d.parse::<f64>().is_ok() {
                let r = try_parse(&args(&[&flag, &d])).map(|_| ());
                assert!(r.is_ok(), "-{name} {d}: {r:?}");
            }
        }
        // 2. the parser's match arms and the table list exactly the same names (read from this source file)
        let src = include_str!("main.rs");
        let start = src.find("fn try_parse(args").unwrap();
        let end = start
            + src[start..]
                .find("_ => return Err(format!(\"unknown flag")
                .unwrap();
        let mut arms: Vec<String> = src[start..end]
            .lines()
            .filter_map(|l| {
                let t = l.trim_start();
                let rest = t.strip_prefix('"')?;
                let (name, tail) = rest.split_once('"')?;
                (tail.trim_start().starts_with("=>")
                    && !name.is_empty()
                    && name
                        .chars()
                        .all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || ch == '-'))
                .then(|| name.to_string())
            })
            .collect();
        arms.sort();
        arms.dedup();
        let mut table: Vec<String> = FLAGS.iter().map(|f| f.0.to_string()).collect();
        table.sort();
        assert_eq!(arms, table, "the parser's arms and the FLAGS table differ");
        // 3. the help text lists every flag with its default
        let h = help_text();
        for (name, _, _) in FLAGS {
            assert!(
                h.contains(&format!("  -{name} ")),
                "-{name} missing in the help text"
            );
        }
        assert!(
            h.contains("-lane-redial-wait 0|1  [1]") && h.contains("-lanes N  [4]"),
            "defaults come from the initialiser"
        );
    }

    #[tokio::test]
    async fn a_lane_end_doubles_the_wait_for_existing_gaps_once() {
        let (s, _rx) = session(2).await;
        let wait = Duration::from_nanos(s.wait_ns.load(Relaxed));
        let mut rb = new_reorder();
        let mut out = Vec::new();
        let mut v = vec![1u8; 10];
        v.push(0);
        s.push_owned(&mut rb, &mut out, 1, v); // gap at 0
        let old = Instant::now() - wait * 3 / 2; // waiting for 1.5 x the wait
        rb.at[1] = old;
        rb.oldest = old;
        // a lane ended: gaps that opened within three waits wait twice as long
        rb.ext_until = Some(Instant::now() + wait * 3);
        s.expire(&mut rb, &mut out);
        assert_eq!(rb.held, 1, "1.5 x the wait is inside the doubled wait");
        assert_eq!(s.skipped.load(Relaxed), 0);
        let older = Instant::now() - wait * 5 / 2; // 2.5 x the wait
        rb.at[1] = older;
        rb.oldest = older;
        s.expire(&mut rb, &mut out);
        assert_eq!(rb.held, 0, "past twice the wait the gap is skipped");
        assert_eq!(s.skipped.load(Relaxed), 1);
        // without the extension 1.5 x the wait is enough
        let mut rb = new_reorder();
        let mut v = vec![3u8; 10];
        v.push(0);
        s.push_owned(&mut rb, &mut out, 3, v);
        rb.at[3] = old;
        rb.oldest = old;
        s.expire(&mut rb, &mut out);
        assert_eq!(rb.held, 0);
    }

    #[tokio::test]
    async fn skip_notice_releases_the_head_gap_and_a_later_gap_at_once() {
        let (s, rx) = session(2).await;
        let mut rb = new_reorder();
        let mut out = Vec::new();
        for seq in [1u32, 3, 4, 6] {
            let mut v = vec![seq as u8; 10];
            v.push(0);
            s.push_owned(&mut rb, &mut out, seq, v); // gaps at 0, 2, 5
        }
        assert_eq!((rb.next, rb.held), (0, 4));
        s.handle(&mut rb, &mut out, Msg::Skip(2), &mut Clk::default()); // a gap ahead: remembered, nothing moves
        assert_eq!((rb.next, rb.held, rb.dead.len()), (0, 4, 1));
        s.handle(&mut rb, &mut out, Msg::Skip(0), &mut Clk::default()); // the head gap: 0 skipped, 1 delivered, 2 skipped (dead), 3 and 4 delivered, stops at 5
        assert_eq!((rb.next, rb.held, rb.dead.len()), (5, 1, 0));
        assert_eq!(s.skipped.load(Relaxed), 2);
        assert_eq!(s.skip_applied.load(Relaxed), 2);
        s.handle(&mut rb, &mut out, Msg::Skip(5), &mut Clk::default());
        assert_eq!((rb.next, rb.held), (7, 0));
        s.handle(&mut rb, &mut out, Msg::Skip(3), &mut Clk::default()); // already past: ignored
        assert_eq!(s.skipped.load(Relaxed), 3);
        s.drain_out(&mut out, &mut rb.pool);
        let mut buf = [0u8; 64];
        for want in [1u8, 3, 4, 6] {
            let n = tokio::time::timeout(Duration::from_secs(1), rx.recv(&mut buf))
                .await
                .unwrap()
                .unwrap();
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
        assert_eq!(
            s.lanes[0].qlen.load(Relaxed),
            0,
            "the dead lane's count is subtracted, not stored as 0 over a racing enqueue"
        );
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
        assert_eq!(
            s.drops.load(Relaxed),
            0,
            "no drops: the frames stay on the lane"
        );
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
        s.send_wait(&vec![0u8; MAX_DATAGRAM + 1], 0).await;
        assert_eq!(s.oversize.load(Relaxed), 1);
        assert_eq!(s.lanes[0].qlen.load(Relaxed), 0);
        s.send_wait(&vec![0u8; MAX_DATAGRAM], 0).await;
        assert_eq!(s.lanes[0].qlen.load(Relaxed), 1);
    }

    #[tokio::test]
    async fn the_bucket_at_an_earlier_reading_refills_nothing_and_keeps_its_clock() {
        // a batch shares one clock reading: a datagram taken at a reading older than the bucket's last refill must not move the clock back
        let tx = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        tx.connect("127.0.0.1:9").await.unwrap();
        let mut c = cfg();
        c.rate = 8; // 1,000,000 bytes per second, depth 5,000 bytes
        let s = Session::new(&c, 1, Arc::new(tx), true);
        let t1 = s.bucket.lock().unwrap().1 + Duration::from_millis(50); // full again
        assert!(s.bucket_take_at(4000, false, t1).is_zero());
        let before = *s.bucket.lock().unwrap();
        let w = s.bucket_take_at(4000, false, t1 - Duration::from_millis(3));
        assert_eq!(
            w.as_micros(),
            3000,
            "1,000 - 4,000 = -3,000 bytes: 3 ms at the rate, nothing refilled"
        );
        let after = *s.bucket.lock().unwrap();
        assert_eq!(after.1, before.1, "the clock stays at the later reading");
        assert!(
            (after.0 - (before.0 - 4000.0)).abs() < 1e-6,
            "no refill from an earlier reading: {} -> {}",
            before.0,
            after.0
        );
    }

    #[tokio::test]
    async fn the_bucket_paces_to_the_rate_and_fast_packets_never_wait() {
        let rx = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let tx = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        tx.connect(rx.local_addr().unwrap()).await.unwrap();
        let mut c = cfg();
        c.rate = 8; // 1,000,000 bytes per second, depth 5,000 bytes
        let s = Session::new(&c, 1, Arc::new(tx), true);
        assert!(
            s.bucket_take(1400, false).is_zero(),
            "the first frames fit in the depth"
        );
        let mut last = Duration::ZERO;
        for _ in 0..199 {
            last = s.bucket_take(1400, false);
        }
        // 200 x 1,400 = 280,000 bytes, 5,000 of them free: the last sender waits about 0.275 s
        assert!(
            last > Duration::from_millis(250) && last < Duration::from_millis(300),
            "{last:?}"
        );
        for _ in 0..100 {
            assert!(s.bucket_take(100, true).is_zero());
        }
    }

    #[test]
    fn codel_leaves_a_short_queue_alone_and_drops_gradually_when_it_stays_long() {
        let ms = 1_000_000i64;
        let mut c = Codel::new(20 * ms);
        // sojourn 5 ms for a second: never drops
        for i in 0..1000 {
            assert!(!c.drop_head(i * ms, 5 * ms, false));
        }
        // a 200 ms stall (sojourn 200 ms for 100 ms or less) does not drop: the interval has not passed
        let mut drops = 0;
        for i in 0..90 {
            if c.drop_head(2000 * ms + i * ms, 200 * ms, false) {
                drops += 1;
            }
        }
        assert_eq!(drops, 0, "a stall shorter than the interval must not drop");
        // a standing queue of 60 ms for a second: drops start after the interval and speed up
        let mut c = Codel::new(20 * ms);
        let mut times = Vec::new();
        for i in 0..1000 {
            if c.drop_head(i * ms, 60 * ms, false) {
                times.push(i);
            }
        }
        assert!(times.len() >= 5, "{times:?}");
        assert!(
            times[0] >= 200 && times[0] <= 210,
            "first drop after the arming interval plus one more (RFC 8289): {times:?}"
        );
        assert!(
            times[2] - times[1] < times[1] - times[0],
            "drops speed up: {times:?}"
        );
        // the queue drains: dropping stops
        assert!(!c.drop_head(1100 * ms, ms, true));
        assert!(!c.dropping);
    }

    #[tokio::test]
    async fn intake_queue_bypasses_fast_packets_and_counts_cap_drops() {
        let rx = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let tx = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        tx.connect(rx.local_addr().unwrap()).await.unwrap();
        let mut c = cfg();
        c.intake = Duration::from_millis(10);
        c.rate = 8; // 8 Mbit: the cap is 250 ms = 250,000 bytes
        let s = Session::new(&c, 1, Arc::new(tx), true);
        // no lane is alive: a small packet takes the fast path and is counted as a drop there, not queued
        s.intake(&[0u8; 100], 0).await;
        assert_eq!(s.iq_bytes.load(Relaxed), 0);
        // big packets queue up to the cap, then are tail-dropped (the dispatcher cannot send: no lane)
        for _ in 0..300 {
            s.intake(&[0u8; 1400], 0).await;
        }
        assert!(s.iq_cap.load(Relaxed) > 0);
        assert!(s.iq_bytes.load(Relaxed) <= 250_000);
    }

    #[test]
    fn the_loss_share_window_needs_volume() {
        let mut h = VecDeque::new();
        // 100 KB per second sent, 50 KB retransmitted in total: below 2 MB sent for 15 s -> no verdict
        for i in 0..16u64 {
            assert!(window_share(&mut h, (i * 3_000, i * 100_000)).is_none());
        }
        // 1 MB/s: the window stretches to 2 s... but is never shorter than 3 s
        let mut h = VecDeque::new();
        let mut got = None;
        for i in 0..8u64 {
            got = window_share(&mut h, (i * 20_000, i * 1_000_000));
        }
        let (sh, rb) = got.unwrap();
        assert!((sh - 2.0).abs() < 1e-9 && rb == 60_000, "{sh} {rb}");
        // a restarted connection clears the history
        assert!(window_share(&mut h, (0, 10)).is_none());
    }

    #[test]
    fn the_adaptive_rate_law() {
        // MIN 250, MAX 520 Mbit; target 0.5%
        let (min, max) = (250, 520);
        assert_eq!(auto_next(520_000, 1.5, 0.5, 0.9, min, max, 0), 442_000); // above 2 x target: x 0.85
        assert_eq!(auto_next(500_000, 0.7, 0.5, 0.9, min, max, 0), 485_000); // above target: x 0.97
        assert_eq!(auto_next(400_000, 0.1, 0.5, 0.5, min, max, 0), 410_400); // clean and binding: + 2% of MAX
        assert_eq!(auto_next(400_000, 0.1, 0.5, 0.5, min, max, 10), 426_000); // after 10 clean steps: + 5% of MAX
        assert_eq!(auto_next(400_000, 0.1, 0.5, 0.1, min, max, 0), 400_000); // clean but not binding: hold
        assert_eq!(auto_next(400_000, 0.4, 0.5, 0.9, min, max, 0), 400_000); // between half target and target: hold
        assert_eq!(auto_next(519_000, 0.0, 0.5, 1.0, min, max, 0), 520_000); // clamp to MAX
        assert_eq!(auto_next(255_000, 3.0, 0.5, 1.0, min, max, 0), 250_000); // clamp to MIN
    }

    #[test]
    fn frame_header_roundtrip_and_channel_byte() {
        for (fast, chan, seq) in [
            (false, 0u8, 7u32),
            (true, 0, 0),
            (false, 5, 4_000_000_000),
            (true, 255, 0),
        ] {
            let mut fr = Vec::new();
            build_frame(&mut fr, b"hello", seq, fast, chan);
            assert_eq!(
                fr.len(),
                HDR + if chan != 0 { 1 } else { 0 } + 5,
                "channel 0 costs no extra byte"
            );
            let mut h = [0u8; HDR];
            h.copy_from_slice(&fr[..HDR]);
            assert_eq!(parse_header(&h), (fast, chan != 0, 5, seq));
            if chan != 0 {
                assert_eq!(fr[HDR], chan);
            }
            assert_eq!(&fr[fr.len() - 5..], b"hello");
        }
    }

    fn keypair() -> (SigningKey, String) {
        let mut seed = [0u8; 32];
        getrandom::getrandom(&mut seed).unwrap();
        let sk = SigningKey::from_bytes(&seed);
        let p = pub_b64(&sk.verifying_key().to_bytes());
        (sk, p)
    }

    #[test]
    fn peers_file_parses_and_rejects_nonsense() {
        let (_, site_a) = keypair();
        let (_, site_b) = keypair();
        let t = parse_peers(&format!("# t\nsite site_a {site_a} rate 520 intake 5\nsite site_b {site_b} rate 400\nroute site_a:10 site_b:12\ndevice-port 51821 site_a # x\n")).unwrap();
        let (h, b) = (parse_pub(&site_a).unwrap(), parse_pub(&site_b).unwrap());
        assert_eq!(
            (t.sites[&h].rate, t.sites[&h].intake, t.sites[&b].rate),
            (520, Duration::from_millis(5), 400)
        );
        assert_eq!(t.routes[&(h, 10)], (b, 12));
        assert_eq!(t.routes[&(b, 12)], (h, 10), "routes are bidirectional");
        assert_eq!(
            t.device_ports,
            vec![("51821".to_string(), "site_a".to_string())]
        );
        let two = format!("site a {site_a}\nsite b {site_b}\n");
        assert!(parse_peers("route a:1 b:1").is_err(), "unknown sites");
        assert!(
            parse_peers(&format!("{two}route a:0 b:1")).is_err(),
            "channel 0 is the local WireGuard"
        );
        assert!(
            parse_peers(&format!("{two}route a:64 b:1")).is_err(),
            "64.. are dynamic"
        );
        assert!(
            parse_peers(&format!("{two}route a:1 b:1\nroute a:1 b:2")).is_err(),
            "a channel end is in one route only"
        );
        assert!(
            parse_peers(&format!("site a {site_a}\nsite a {site_b}")).is_err(),
            "duplicate name"
        );
        assert!(
            parse_peers(&format!("site a {site_a}\nsite b {site_a}")).is_err(),
            "duplicate key"
        );
        assert!(parse_peers("site a notakey").is_err(), "bad public key");
        assert!(parse_peers("bogus").is_err());
    }

    #[test]
    fn handshake_signatures_bind_everything() {
        let (csk, _) = keypair();
        let (ssk, _) = keypair();
        let (cpk, spk) = (csk.verifying_key().to_bytes(), ssk.verifying_key());
        let (ch, cn, sid) = ([1u8; 32], [2u8; 16], [3u8; 8]);
        let m = hs_msg_client(&ch, &cpk, &sid, 1, 4, &cn, &[]);
        let sig = csk.sign(&m);
        assert!(csk.verifying_key().verify(&m, &sig).is_ok());
        for other in [
            hs_msg_client(&[9u8; 32], &cpk, &sid, 1, 4, &cn, &[]),
            hs_msg_client(&ch, &cpk, &[9u8; 8], 1, 4, &cn, &[]),
            hs_msg_client(&ch, &cpk, &sid, 2, 4, &cn, &[]),
            hs_msg_client(&ch, &cpk, &sid, 1, 4, &[9u8; 16], &[]),
        ] {
            assert!(
                csk.verifying_key().verify(&other, &sig).is_err(),
                "a signature for another challenge / session / lane / nonce must not verify"
            );
        }
        let ms = hs_msg_server(&ch, &cn, &cpk, &sid, 1, 4, 77, &[]);
        let ssig = ssk.sign(&ms);
        assert!(spk.verify(&ms, &ssig).is_ok());
        assert!(
            spk.verify(&hs_msg_server(&ch, &cn, &cpk, &sid, 1, 4, 78, &[]), &ssig)
                .is_err(),
            "the epoch is signed"
        );
        assert!(
            csk.verifying_key().verify(&ms, &ssig).is_err(),
            "another key"
        );
    }

    #[test]
    fn private_key_file_roundtrip() {
        let (sk, pubk) = keypair();
        let f = std::env::temp_dir().join("u2n-test-key");
        std::fs::write(&f, format!("{}\n", B64.encode(sk.to_bytes()))).unwrap();
        assert_eq!(
            pub_b64(
                &load_signing(f.to_str().unwrap())
                    .unwrap()
                    .verifying_key()
                    .to_bytes()
            ),
            pubk
        );
        assert!(load_signing("/nonexistent/key").is_err());
        std::fs::write(&f, "not base64!!").unwrap();
        assert!(load_signing(f.to_str().unwrap()).is_err());
    }

    #[test]
    fn lanes_flag_and_defaults() {
        let c = parse(&[
            "-lanes".into(),
            "4".into(),
            "-user-timeout".into(),
            "3000".into(),
        ]);
        assert_eq!((c.lanes, c.user_timeout), (4, 3000));
        assert_eq!(parse(&[]).user_timeout, 5000);
        assert_eq!(parse(&["-rate-total".into(), "470".into()]).rate, 470);
        assert!(parse(&[]).lane_slid_repair);
        assert!(!parse(&["-lane-slid-repair".into(), "0".into()]).lane_slid_repair);
        assert_eq!(parse(&[]).lane_probe_run, 512);
        assert_eq!(
            parse(&["-lane-probe-run".into(), "2".into()]).lane_probe_run,
            2
        );
        assert!(perr(&["-lane-probe-run", "1"]).contains("at least 2"));
        let a = parse(&[
            "-rate-auto".into(),
            "250:520".into(),
            "-loss-target".into(),
            "0.2".into(),
        ]);
        assert_eq!(
            (a.rate_auto, a.rate, a.loss_target),
            (Some((250, 520)), 520, 0.2)
        );
        let i = parse(&["-intake-delay".into(), "20".into()]);
        assert_eq!((i.intake, i.udpbuf), (Duration::from_millis(20), 4 << 20));
        assert_eq!(
            parse(&[
                "-intake-delay".into(),
                "20".into(),
                "-udpbuf".into(),
                "1048576".into()
            ])
            .udpbuf,
            1 << 20
        );
        // the help states the rule and shows the value the default intake delay gives; with the intake off the buffer is 1 MiB
        assert!(help_text().contains("-udpbuf BYTES  [4194304]"));
        assert!(help_text().contains("1 MiB with -intake-delay 0"));
        assert_eq!(parse(&["-intake-delay".into(), "0".into()]).udpbuf, 1 << 20);
        assert_eq!(parse(&["-lane-weight".into(), "16".into()]).weight, 16);
        let t = parse(&[
            "-queue-ms".into(),
            "25".into(),
            "-lowat-ms".into(),
            "4".into(),
            "-udpbuf-ms".into(),
            "20".into(),
            "-rtt-auto".into(),
            "1".into(),
        ]);
        assert_eq!(
            (t.queue_ms, t.lowat_ms, t.udpbuf_ms, t.rtt_auto, t.wait_set),
            (
                Duration::from_millis(25),
                Duration::from_millis(4),
                Duration::from_millis(20),
                true,
                false
            )
        );
        assert!(parse(&["-wait".into(), "50ms".into()]).wait_set);
        // defaults = the reference recipe (everything but -rate-total, which is specific to a line)
        let d = parse(&[]);
        assert_eq!(
            (
                d.intake,
                d.queue_ms,
                d.lowat_ms,
                d.rtt_auto,
                d.redial,
                d.lossless,
                d.lane_rest,
                d.epoch,
                d.weight
            ),
            (
                Duration::from_millis(2), // TCP / WebSocket lanes (0.0.59)
                Duration::from_millis(25),
                Duration::from_millis(4),
                true,
                true,
                true,
                true,
                true,
                16
            )
        );
        assert!(
            d.lane_redial_wait && d.lane_redial_floor && !d.lane_reorder_adapt,
            "0.0.59 defaults: re-dial wait and floor on, reorder adapt off"
        );
        assert!(!parse(&["-lane-redial-wait".into(), "0".into()]).lane_redial_wait);
        // UDP lanes keep 5 ms; an explicit -intake-delay wins over the lane-type default
        assert_eq!(
            parse(&["-connect-udp".into(), "198.51.100.1:8312".into()]).intake,
            Duration::from_millis(5)
        );
        assert_eq!(
            parse(&["-listen-udp".into(), "0.0.0.0:8312".into()]).intake,
            Duration::from_millis(5)
        );
        assert_eq!(
            parse(&["-intake-delay".into(), "5".into()]).intake,
            Duration::from_millis(5)
        );
        assert_eq!((d.rate, d.pacing, d.rate_auto), (0, 0, None));
        assert_eq!(
            (d.lanes, d.fast, d.hedge, d.batch, d.lowat),
            (4, 150, true, 32, 65536)
        );
        // every adaptive piece can be switched off again
        let o = parse(&[
            "-intake-delay".into(),
            "0".into(),
            "-queue-ms".into(),
            "0".into(),
            "-lowat-ms".into(),
            "0".into(),
            "-rtt-auto".into(),
            "0".into(),
            "-lane-redial".into(),
            "0".into(),
            "-lossless".into(),
            "0".into(),
            "-lane-rest".into(),
            "0".into(),
            "-lane-weight".into(),
            "0".into(),
        ]);
        assert_eq!(
            (
                o.intake,
                o.queue_ms,
                o.lowat_ms,
                o.rtt_auto,
                o.redial,
                o.lossless,
                o.lane_rest,
                o.epoch,
                o.weight
            ),
            (
                Duration::ZERO,
                Duration::ZERO,
                Duration::ZERO,
                false,
                false,
                false,
                false,
                true,
                0
            )
        );
    }

    // ---------------------------------------------------------------- 0.1.2-obs
    #[test]
    fn peak_window_keeps_a_peak_for_one_to_two_rolls() {
        let w = PeakWin::default();
        w.note(700);
        w.note(300);
        assert_eq!(w.get(), 700);
        assert_eq!(w.roll(), 700); // the slot ends: still shown from prev
        assert_eq!(w.get(), 700);
        w.note(200);
        assert_eq!(w.get(), 700, "max across the roll");
        assert_eq!(w.roll(), 200);
        assert_eq!(w.get(), 200, "gone after the second roll");
        w.roll();
        assert_eq!(w.get(), 0);
    }

    #[test]
    fn intake_reserve_never_exceeds_the_cap_with_two_producers() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let s = rt.block_on(async {
            let tx = UdpSocket::bind("127.0.0.1:0").await.unwrap();
            Session::new(&cfg(), 1, Arc::new(tx), true)
        });
        let cap = 100_000usize;
        std::thread::scope(|sc| {
            for _ in 0..2 {
                let s = &s;
                sc.spawn(move || {
                    for i in 0..200_000 {
                        if s.iq_reserve(1400, cap) {
                            assert!(s.iq_bytes.load(Relaxed) <= cap);
                            if i % 3 == 0 {
                                s.iq_bytes.fetch_sub(1400, Relaxed); // a dequeue
                            }
                        }
                    }
                });
            }
        });
        assert!(
            s.iq_peak.get() as usize <= cap,
            "peak {} cap {cap}",
            s.iq_peak.get()
        );
        assert!(s.iq_bytes.load(Relaxed) <= cap);
        assert!(s.iq_cap.load(Relaxed) > 0);
        s.roll_windows();
        assert!(s.iq_peak_all_now() as usize <= cap && s.iq_peak_all_now() > 0);
    }

    #[test]
    fn lane_state_mapping() {
        // (alive, dialing, resting, parked)
        assert_eq!(lane_state(false, false, false, false), 0);
        assert_eq!(lane_state(false, true, false, false), 1);
        assert_eq!(
            lane_state(false, false, true, true),
            0,
            "down wins over stale rest/park flags"
        );
        assert_eq!(
            lane_state(true, true, false, false),
            2,
            "up wins over a stale dialing flag"
        );
        assert_eq!(lane_state(true, false, true, false), 3);
        assert_eq!(lane_state(true, false, false, true), 4);
        assert_eq!(lane_state(true, false, true, true), 3);
    }

    #[test]
    fn udp_drops_parser_reads_v4_and_v6_and_keys_by_inode() {
        let v4 = "   sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode ref pointer drops\n\
  123: 0100007F:B798 00000000:0000 07 00000000:00000000 00:00000000 00000000  1000        0 4242 2 0000000000000000 17\n\
  456: 00000000:CA6C 00000000:0000 07 00000000:00000000 00:00000000 00000000     0        0 9999 2 0000000000000000 500\n";
        let v6 = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode ref pointer drops\n\
  789: 00000000000000000000000001000000:B7A2 00000000000000000000000000000000:0000 07 00000000:00000000 00:00000000 00000000  1000        0 5151 2 0000000000000000 3\n";
        let mut m = std::collections::HashMap::new();
        metrics::parse_udp_drops(v4, &mut m);
        metrics::parse_udp_drops(v6, &mut m);
        assert_eq!(m.get(&4242), Some(&17));
        assert_eq!(m.get(&5151), Some(&3));
        // a foreign socket (another process in the netns, e.g. WireGuard) is in the table but only counted if its inode is ours
        let ours = [4242u64, 5151];
        let total: u64 = ours.iter().filter_map(|i| m.get(i)).sum();
        assert_eq!(total, 20, "inode 9999 (500 drops) is not ours");
    }

    #[test]
    fn auto_threads_rule() {
        assert_eq!(auto_threads("x86_64", Some(1)), 1);
        assert_eq!(auto_threads("x86_64", Some(16)), 1);
        assert_eq!(auto_threads("aarch64", Some(1)), 1);
        assert_eq!(
            auto_threads("aarch64", Some(2)),
            1,
            "a 2-core router: WireGuard needs the other core"
        );
        assert_eq!(auto_threads("aarch64", Some(3)), 1);
        assert_eq!(auto_threads("aarch64", Some(4)), 2, "a Pi 4");
        assert_eq!(auto_threads("aarch64", Some(64)), 2, "never 3+");
        assert_eq!(auto_threads("riscv64", Some(8)), 2);
        assert_eq!(
            auto_threads("aarch64", None),
            1,
            "available_parallelism failed"
        );
    }

    #[test]
    fn thread_precedence_flag_env_auto() {
        use ThreadSource::*;
        assert_eq!(
            choose_threads(Some(3), Some("5"), "aarch64", Some(4)),
            (3, Flag)
        );
        assert_eq!(choose_threads(Some(0), None, "x86_64", Some(4)), (1, Flag));
        assert_eq!(
            choose_threads(None, Some("5"), "aarch64", Some(4)),
            (5, Env)
        );
        assert_eq!(
            choose_threads(None, Some("0"), "aarch64", Some(4)),
            (2, Auto),
            "env 0 is invalid: auto"
        );
        assert_eq!(
            choose_threads(None, Some("x"), "aarch64", Some(4)),
            (2, Auto)
        );
        assert_eq!(choose_threads(None, None, "x86_64", Some(8)), (1, Auto));
        assert_eq!(choose_threads(None, None, "aarch64", None), (1, Auto));
    }

    /// a minimal ELF64 LE image: header, one PT_DYNAMIC program header, a dynamic section with the given tags
    fn elf_with_dyn(tags: &[u64]) -> Vec<u8> {
        let mut b = vec![0u8; 64 + 56];
        b[..4].copy_from_slice(b"\x7fELF");
        b[4] = 2;
        b[5] = 1;
        b[0x20..0x28].copy_from_slice(&64u64.to_le_bytes()); // e_phoff
        b[0x36..0x38].copy_from_slice(&56u16.to_le_bytes()); // e_phentsize
        b[0x38..0x3a].copy_from_slice(&1u16.to_le_bytes()); // e_phnum
        let off = b.len() as u64;
        b[64..68].copy_from_slice(&2u32.to_le_bytes()); // PT_DYNAMIC
        b[64 + 8..64 + 16].copy_from_slice(&off.to_le_bytes());
        b[64 + 0x20..64 + 0x28].copy_from_slice(&((tags.len() as u64 + 1) * 16).to_le_bytes());
        for t in tags.iter().chain(std::iter::once(&0u64)) {
            b.extend_from_slice(&t.to_le_bytes());
            b.extend_from_slice(&0u64.to_le_bytes());
        }
        b
    }

    #[test]
    fn vdso_hash_detection_on_crafted_images() {
        fn rd(img: &[u8]) -> Option<bool> {
            elf_dyn_has_hash(|o, l| img.get(o..o.checked_add(l)?))
        }
        // both tables (x86, OpenWrt): fine; GNU_HASH only (Ubuntu raspi): the warning case
        assert_eq!(rd(&elf_with_dyn(&[0x6ffffef5, 4, 5, 6])), Some(true));
        assert_eq!(rd(&elf_with_dyn(&[0x6ffffef5, 5, 6])), Some(false));
        // a DT_HASH after DT_NULL does not count; garbage is not judged
        let mut img = elf_with_dyn(&[5]);
        img.extend_from_slice(&4u64.to_le_bytes());
        assert_eq!(rd(&img), Some(false));
        assert_eq!(rd(&[0u8; 200]), None);
        assert_eq!(rd(&elf_with_dyn(&[4])[..100]), None, "truncated");
    }

    #[test]
    fn vdso_reads_stay_inside_the_mapping() {
        let maps = "7ffd1000-7ffd3000 r--p 00000000 00:00 0                          [vvar]\n\
7ffd3000-7ffd5000 r-xp 00000000 00:00 0                          [vdso]\n";
        assert_eq!(vdso_len(maps, 0x7ffd3000), Some(0x2000));
        assert_eq!(
            vdso_len(maps, 0x7ffd1000),
            None,
            "base is not the vdso start"
        );
        assert_eq!(
            vdso_len("00400000-00401000 r-xp 0 0:0 0 /bin/x\n", 0x400000),
            None
        );
        assert!(in_image(0x2000, 0x1ff0, 16));
        assert!(!in_image(0x2000, 0x1ff1, 16));
        assert!(!in_image(0x2000, usize::MAX, 2), "no overflow");
        // a crafted image whose PT_DYNAMIC points past the bound: refused (None), never read
        let mut img = elf_with_dyn(&[0x6ffffef5, 5]);
        img[64 + 8..64 + 16].copy_from_slice(&0x10_0000u64.to_le_bytes());
        let len = img.len();
        assert_eq!(
            elf_dyn_has_hash(|o, n| in_image(len, o, n).then(|| &img[o..o + n])),
            None
        );
        // a phdr table past the bound: refused too
        let mut img = elf_with_dyn(&[4]);
        img[0x20..0x28].copy_from_slice(&0x8000u64.to_le_bytes());
        let len = img.len();
        assert_eq!(
            elf_dyn_has_hash(|o, n| in_image(len, o, n).then(|| &img[o..o + n])),
            None
        );
    }

    #[test]
    fn vdso_of_this_host_parses() {
        let base = unsafe { libc::getauxval(libc::AT_SYSINFO_EHDR) } as usize;
        if base == 0 {
            return;
        }
        let maps = std::fs::read_to_string("/proc/self/maps").unwrap();
        let len = vdso_len(&maps, base).expect("[vdso] in /proc/self/maps at AT_SYSINFO_EHDR");
        let r = elf_dyn_has_hash(|o, n| {
            in_image(len, o, n)
                .then(|| unsafe { std::slice::from_raw_parts((base + o) as *const u8, n) })
        });
        assert!(
            r.is_some(),
            "the live vDSO is an ELF64 LE image with PT_DYNAMIC"
        );
    }

    #[tokio::test]
    async fn metrics_render_matches_the_golden_list() {
        let tx = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let s = Session::new(&cfg(), 4, Arc::new(tx), true);
        let _ = s.fb.set(Arc::new(Fb::new(3, 60)));
        let out = metrics::render(&[("session=\"client\"".to_string(), s)], None);
        let got: Vec<String> = out
            .lines()
            .filter_map(|l| l.strip_prefix("# TYPE "))
            .map(|l| l.to_string())
            .collect();
        if std::env::var("U2N_BLESS").is_ok() {
            let head = "# metrics_render_matches_the_golden_list: \"# TYPE\" lines for a client session without UDP lane state, in render order\n";
            std::fs::write(
                concat!(env!("CARGO_MANIFEST_DIR"), "/tests/unit/metrics_golden.txt"),
                head.to_string() + &got.join("\n") + "\n",
            )
            .unwrap();
            return;
        }
        let want: Vec<String> = include_str!("../tests/unit/metrics_golden.txt")
            .lines()
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(|l| l.to_string())
            .collect();
        assert_eq!(got, want, "a metric family was added, renamed or retyped: update tests/unit/metrics_golden.txt on purpose");
        let mut seen = std::collections::HashSet::new();
        assert!(
            got.iter().all(|f| seen.insert(f.clone())),
            "a family is emitted twice"
        );
    }
}
