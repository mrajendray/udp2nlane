//! UDP lane, step 2 of .agent/kb/UDPLANE.md: one lane carried in UDP datagrams, WITHOUT repair (no retransmission, no FEC, no congestion rule, no header tag, no migration).
//! The point of this step is the CPU gate (UDPLANE section 14 f): what a datagram lane costs per Mbit against plain WireGuard. A lost datagram is a lost frame; the session
//! reorder buffer skips it after its wait, exactly like plain WireGuard over a lossy line.
//!
//! Datagram: type(1) | token(8, LE) | pn(4, LE) | flags(1) | [ack block 16] | frames...      (DHDR = 14)
//!   flags bit 0: an ack block follows; bit 1: ack-eliciting without frames (keepalive).
//!   ack block: largest pn (4) | ack delay in us (4) | window (128): bit k = pn (largest - k) was received (1024 pns; 64 was too few at 200 Mbit, 256 too few for the ack gaps of a fibre line at 9 thousand datagrams per lane per second: acks come once per receive batch).
//! Handshake (UDP, the U2N4 messages): HELLO (client, >= 40 bytes so the answer is never bigger than the question) -> CHAL (server: magic + challenge, kept per source address
//! for 10 s) -> AUTH (client: the 122-byte signed message) -> ACCEPT (server: the lane token + the 73-byte signed answer). Both client messages are retransmitted by a timer.
use super::*;
use curve25519_dalek::{constants::X25519_BASEPOINT, montgomery::MontgomeryPoint};
use hmac::{Hmac, Mac};
use sha2::Sha256;
use std::net::IpAddr;
use std::time::{SystemTime, UNIX_EPOCH};

const TAGL: usize = 8; // SipHash-2-4 tag over the datagram header (type, token, pn, flags, ack block), after the ack block
const COOKIE: usize = 16;

fn hmac256(key: &[u8], parts: &[&[u8]]) -> [u8; 32] {
    let mut m = <Hmac<Sha256> as Mac>::new_from_slice(key).expect("hmac key");
    for p in parts {
        m.update(p);
    }
    m.finalize().into_bytes().into()
}

/// SipHash-2-4 (Aumasson, Bernstein): a 64-bit keyed tag; the datagram header is authenticated with it (the payload is WireGuard ciphertext under its own AEAD)
pub fn siphash24(k0: u64, k1: u64, data: &[u8]) -> u64 {
    let (mut v0, mut v1, mut v2, mut v3) = (
        0x736f6d6570736575u64 ^ k0,
        0x646f72616e646f6du64 ^ k1,
        0x6c7967656e657261u64 ^ k0,
        0x7465646279746573u64 ^ k1,
    );
    macro_rules! round {
        () => {
            v0 = v0.wrapping_add(v1);
            v1 = v1.rotate_left(13);
            v1 ^= v0;
            v0 = v0.rotate_left(32);
            v2 = v2.wrapping_add(v3);
            v3 = v3.rotate_left(16);
            v3 ^= v2;
            v0 = v0.wrapping_add(v3);
            v3 = v3.rotate_left(21);
            v3 ^= v0;
            v2 = v2.wrapping_add(v1);
            v1 = v1.rotate_left(17);
            v1 ^= v2;
            v2 = v2.rotate_left(32);
        };
    }
    let len = data.len();
    let mut i = 0;
    while i + 8 <= len {
        let m = u64::from_le_bytes(data[i..i + 8].try_into().unwrap());
        v3 ^= m;
        round!();
        round!();
        v0 ^= m;
        i += 8;
    }
    let mut b: u64 = (len as u64) << 56;
    for (j, &x) in data[i..].iter().enumerate() {
        b |= (x as u64) << (8 * j);
    }
    v3 ^= b;
    round!();
    round!();
    v0 ^= b;
    v2 ^= 0xff;
    round!();
    round!();
    round!();
    round!();
    v0 ^ v1 ^ v2 ^ v3
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn x25519_pub(sk: &[u8; 32]) -> [u8; 32] {
    X25519_BASEPOINT.mul_clamped(*sk).to_bytes()
}

/// the X25519 shared secret; None for a low-order peer key (all-zero result)
fn x25519_shared(sk: &[u8; 32], peer: &[u8; 32]) -> Option<[u8; 32]> {
    let s = MontgomeryPoint(*peer).mul_clamped(*sk).to_bytes();
    if s.iter().all(|&b| b == 0) {
        None
    } else {
        Some(s)
    }
}

/// the lane's tag key (two SipHash words) from the ephemeral shared secret and the whole exchange
fn lane_key(
    shared: &[u8; 32],
    token: u64,
    challenge: &[u8; 32],
    cpk: &[u8; 32],
    spk: &[u8; 32],
) -> (u64, u64) {
    let k = hmac256(
        shared,
        &[b"u2nl-tag-v1", &token.to_le_bytes(), challenge, cpk, spk],
    );
    (
        u64::from_le_bytes(k[..8].try_into().unwrap()),
        u64::from_le_bytes(k[8..16].try_into().unwrap()),
    )
}

/// the stateless challenge (the cookie): bound to the source address and a 10 s slot, recomputed at AUTH instead of stored at HELLO. SipHash-2-4 under a 128-bit process secret
/// (a PRF for short inputs, ~0.2 us for the 32 bytes against ~1.2 us for HMAC-SHA256: a flood of AUTH guesses must stay cheap to drop); four 64-bit words, the first two are the cookie.
fn cookie_words(secret: &[u8; 32], from: &SocketAddr, slot: u64, words: usize) -> [u8; 32] {
    let (k0, k1) = (
        u64::from_le_bytes(secret[..8].try_into().unwrap()),
        u64::from_le_bytes(secret[8..16].try_into().unwrap()),
    );
    let mut m = [0u8; 28];
    let n = match from.ip() {
        IpAddr::V4(v) => {
            m[1..5].copy_from_slice(&v.octets());
            5
        }
        IpAddr::V6(v) => {
            // a v6 source: fold the 16 bytes into the key stream by a first hash (lanes are IPv4 in this version)
            let h = siphash24(k0, k1, &v.octets());
            m[1..9].copy_from_slice(&h.to_le_bytes());
            9
        }
    };
    m[n..n + 2].copy_from_slice(&from.port().to_le_bytes());
    m[n + 2..n + 10].copy_from_slice(&slot.to_le_bytes());
    let len = n + 10;
    let mut out = [0u8; 32];
    for w in 0..words {
        m[0] = w as u8;
        out[8 * w..8 * w + 8].copy_from_slice(&siphash24(k0, k1, &m[..len]).to_le_bytes());
    }
    out
}

fn cookie_challenge(secret: &[u8; 32], from: &SocketAddr, slot: u64) -> [u8; 32] {
    cookie_words(secret, from, slot, 4)
}

/// the cookie check at AUTH: only the two cookie words are computed, and the previous slot only if the current one does not match
fn cookie_ok(secret: &[u8; 32], from: &SocketAddr, slot: u64, cookie: &[u8]) -> Option<[u8; 32]> {
    for sl in [slot, slot.wrapping_sub(1)] {
        let c = cookie_words(secret, from, sl, 2);
        if ct_eq(cookie, &c[..COOKIE]) {
            return Some(cookie_challenge(secret, from, sl));
        }
    }
    None
}

fn slot_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() / 10)
        .unwrap_or(0)
}

pub const T_HELLO: u8 = 1;
pub const T_CHAL: u8 = 2;
pub const T_AUTH: u8 = 3;
pub const T_ACCEPT: u8 = 4;
pub const T_DATA: u8 = 5;
pub const T_REFUSE: u8 = 7; // server -> client: the HELLO names a wire version this server does not speak (T_REFUSE | MAGIC4 | the server's version, 2 bytes LE: 7 bytes, never bigger than the HELLO)
/// the wire version of the UDP lane: one number for the datagram layout and the handshake. It goes in bytes 1-2 of the HELLO (the rest of the HELLO is padding) and into the signed
/// handshake transcripts, so two builds that disagree refuse each other at the first datagram with a clear message instead of failing the tag check on every ack. Bump it with any change
/// of the datagram, the ack block or the handshake. 1 = the 1024-pn ack window.
pub const WIRE_VERSION: u16 = 1;
pub const T_RESET: u8 = 6; // server -> client: data for a token the server does not know (it restarted): re-dial now. Unauthenticated in step 2 (the server has lost the lane key by then: the token, a secret 64-bit value, is its only check).
const DHDR: usize = 14;
const WINW: usize = 16; // 64-bit words of the ack window
const WINBITS: u32 = 64 * WINW as u32; // 1024 pn: at 9 thousand datagrams per lane per second about 117 ms of ack gap (256 pn were 29 ms: the slid rule fired on every longer gap)
const ACKB: usize = 8 + 8 * WINW; // largest pn (4) | ack delay us (4) | window (WINBITS bits)
type Win = [u64; WINW];

fn win_bit(w: &Win, d: u32) -> bool {
    d < WINBITS && (w[(d / 64) as usize] >> (d % 64)) & 1 == 1
}

/// shift the window towards older pns by d (a newer largest arrived)
fn win_shift(w: &mut Win, d: u32) {
    if d >= WINBITS {
        *w = [0; WINW];
        return;
    }
    let (ws, bs) = ((d / 64) as usize, d % 64);
    let mut n = [0u64; WINW];
    for i in (0..WINW).rev() {
        if i >= ws {
            let mut v = w[i - ws] << bs;
            if bs > 0 && i > ws {
                v |= w[i - ws - 1] >> (64 - bs);
            }
            n[i] = v;
        }
    }
    *w = n;
}

/// packet numbers are u32 and wrap after 2^32 datagrams on one lane connection (about 5.5 days at 9 thousand a second): order them as serial numbers
/// (RFC 1982): `a` is after `b` when it is less than 2^31 ahead of it, modulo 2^32. Identical to `a > b` while both are below 2^31 apart without a wrap.
fn pn_after(a: u32, b: u32) -> bool {
    (a.wrapping_sub(b) as i32) > 0
}

/// the pns an ack of `largest` judges for the acked/lost counters: those at least 3 behind it, after `scanned` (the last one judged), and within the
/// window (WINBITS - 1 behind); (first pn, count), counted modulo 2^32. None when nothing new is 3 behind.
fn scan_span(largest: u32, scanned: u32) -> Option<(u32, u32)> {
    let to = largest.wrapping_sub(3);
    if !pn_after(to, scanned) {
        return None;
    }
    let n = to.wrapping_sub(scanned).min(WINBITS - 3);
    Some((to.wrapping_sub(n - 1), n))
}

fn win_set(w: &mut Win, d: u32) {
    if d < WINBITS {
        w[(d / 64) as usize] |= 1u64 << (d % 64);
    }
}
pub const MTU: usize = 1450;
const ACK_EVERY: u32 = 8;
const ACK_DELAY_NS: i64 = 2_000_000; // was 5 ms: the design's 2 ms; a gap in the pn sequence is acknowledged at once (see rx_note)
const KEEPALIVE: Duration = Duration::from_secs(15);
const DEAD_NO_ACK_NS: i64 = 2_000_000_000; // ack-eliciting datagrams out and nothing acknowledged for this long: the lane is dead
const DEAD_SILENCE_NS: i64 = 20_000_000_000; // nothing received at all (a live peer sends a keepalive every 15 s)
const GATHER_OFF_PPS: u64 = 16_000;
static WAIT_WARNED: AtomicBool = AtomicBool::new(false);
static LAST_WIRE_LOG: AtomicI64 = AtomicI64::new(0); // the last wire-version mismatch line a server printed (at most one per 10 s)
const RING: usize = 4096;
const BATCH: usize = 32; // datagrams per sendmmsg

struct Rx {
    any: bool,
    largest: u32,
    win: Win,
    largest_ns: i64,
    pending: bool,
    first_ns: i64,
    count: u32,
    last_tx_ns: i64, // when the previous standalone ack was taken (0 = none yet): the receiver's ack-send gap
    force: bool, // a gap was seen: acknowledge now (and the next 3 eliciting datagrams too, so the sender gets pn+3 acknowledged without waiting for the timer)
    fast: u8,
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
    first_out_ns: AtomicI64, // when the first of them went out (the ack gap histogram counts from there, so idle time before it is not a gap)
    last_probe_ns: AtomicI64, // when the last probe timeout fired (probe on evidence: the run is judged only if no ack advanced since)
    srtt_us: AtomicU32,
    pub dg_tx: AtomicU64,
    pub dg_rx: AtomicU64,
    pub acks_tx: AtomicU64,
    pub acked: AtomicU64, // datagrams the peer confirmed (judged 3 behind its largest ack)
    pub lost: AtomicU64,  // datagrams that were not in the peer's window when judged
    pub srtt_us_pub: AtomicU32,
    inflight: Mutex<InFl>, // step 3 (a): frames of the datagrams that are not yet judged, until the ack frees them
    k0: u64, // lane tag key (SipHash-2-4), from the ephemeral X25519 exchange of the handshake
    k1: u64,
    tx_dir: u8, // 0 = client -> server, 1 = server -> client: the direction is part of every tag (no reflection)
    pub inflight_n: AtomicU32, // datagrams in the store (gauge)
    pub inflight_evicted: AtomicU64, // datagrams pushed out of a full store (never judged)
    pub pace_waits: AtomicU64, // writer pacing: runs that waited for the pacer
    pub pace_wait_ns: AtomicU64, // writer pacing: time spent waiting (ns)
    pub pace_coarse: AtomicU64, // writer pacing: waits taken on tokio's 1 ms timer because no timerfd could be made
    pub pace_run_max: AtomicU32, // the longest run (datagrams in one send) in the last second (gauge)
    pub retx_frames: AtomicU64,  // frames retransmitted after a loss judgement
    pub retx_bytes: AtomicU64,
    pub retx_aged: AtomicU64, // lost frames not retransmitted: older than wait_ns / 2
    pub retx_giveup: AtomicU64, // lost frames not retransmitted: two attempts used
    pub retx_hedged: AtomicU64, // lost fast-path frames not retransmitted: -hedge 1 sent a twin
    pub retx_spurious_judged: AtomicU64, // datagrams judged lost whose ORIGINAL was acked afterwards (the retransmit was spurious): counted from the ack window
    pub spur_bytes: AtomicU64,
    lostpn: Mutex<VecDeque<(u32, u32, u8)>>, // (pn, frame bytes, rule) of datagrams judged lost, until their pn shows up acked (spurious) or leaves the ack window
    pub ack_rx: AtomicU64,                   // acks that advanced the largest pn
    pub ack_jump: [AtomicU64; 5], // by how many pn they advanced: <= 8, <= 16, <= 32, <= 64, > 64
    pub pto_count: AtomicU32,     // probe timeouts fired since the last ack that advanced
    pub pto_total: AtomicU64,
    pub judged_dg: AtomicU64, // datagrams judged lost (ack sweep and probe), the denominator of the spurious share
    pub reorder_extra_ns: AtomicI64, // -lane-reorder-adapt: added to the time threshold while the lane's losses prove spurious
    pub pkt_extra: AtomicU32,        // ... and to the packet threshold
    rw_t: AtomicI64,                 // start of the current adaptation window
    rw_judged: AtomicU64,
    rw_spur: AtomicU64,
    rw_quiet: AtomicU32,           // consecutive windows without a judged loss
    pub handed_over: AtomicU64,    // frames of a dead connection's store given to the other lanes
    pub slid: AtomicU64, // frames whose datagram slid out of the ack window unjudged (not repaired)
    pub jdg_dg: [AtomicU64; 5], // datagrams judged lost, by rule (R_PKT .. R_SLID)
    pub jdg_fr: [AtomicU64; 5], // the frames of those datagrams
    pub retx_rule: [AtomicU64; 5], // frames actually retransmitted, by the rule that judged them (after the age and attempt limits)
    pub spur_rule: [AtomicU64; 4], // judged datagrams later seen acked, by rule (a slid pn is never seen again: no count for R_SLID)
    pub ackgap_rx: [AtomicU64; 9], // sender side: time between acks that advanced the largest pn (buckets of gap_bucket)
    pub ackgap_tx: [AtomicU64; 9], // receiver side: time between the standalone acks this end emitted
}

/// the inflight store: datagram (pn, number of frames) in send order, and the frames of all of them flat in the same order (one allocation-free push per frame)
struct InFl {
    ents: VecDeque<Ent>,
    frames: VecDeque<Vec<u8>>,
    tmp_e: Vec<Ent>, // scratch of sweep()
    tmp_f: Vec<Vec<u8>>,
}

#[derive(Clone, Copy, Debug)]
struct Ent {
    pn: u32,
    n: u16,
    sent_ns: i64,
}

#[derive(Debug, PartialEq, Clone, Copy)]
enum Verdict {
    Acked,
    Lost,
    Keep,
    Slid, // fell out of the 64-bit ack window without being seen acked: unknown (acks are sparse at high rate), freed, not retransmitted
}

/// the rule that judged a datagram lost (attribution counters; the spurious-fix work): packet threshold, time threshold, the first two of a probe,
/// the rest of a probe's run (tail repair), a datagram that slid out of the ack window (tail repair)
const R_PKT: u8 = 0;
const R_TIME: u8 = 1;
const R_PROBE2: u8 = 2;
const R_PROBE_RUN: u8 = 3;
const R_SLID: u8 = 4;
const R_NONE: u8 = 255; // not a judgement (the store of an ended connection handed over)

/// ack gap buckets in ms: < 2, 5, 10, 20, 30, 50, 100, 200, and 200 or more
fn gap_bucket(ns: i64) -> usize {
    const B: [i64; 8] = [2, 5, 10, 20, 30, 50, 100, 200];
    let ms = ns / 1_000_000;
    B.iter().position(|&b| ms < b).unwrap_or(8)
}

/// the sender's ack gap: only while ack-eliciting datagrams were outstanding (`eliciting_out` > 0), counted from the later of the last ack and the first datagram sent after it,
/// so idle time before traffic is not a gap
fn ack_gap_ns(now: i64, last_ack_ns: i64, first_out_ns: i64, eliciting_out: u32) -> Option<i64> {
    (eliciting_out > 0).then(|| now - last_ack_ns.max(first_out_ns))
}

/// the no-ack death rule: ack-eliciting datagrams are outstanding and nothing was acknowledged for `DEAD_NO_ACK_NS`, counted like the ack gap from the later of the last ack
/// and the first datagram sent after it, so a lane that was idle (fully acknowledged) for longer than that is not declared dead on its first send
fn dead_no_ack(now: i64, last_ack_ns: i64, first_out_ns: i64, eliciting_out: u32) -> bool {
    ack_gap_ns(now, last_ack_ns, first_out_ns, eliciting_out).is_some_and(|g| g > DEAD_NO_ACK_NS)
}

/// probe on evidence: how long after a probe the next one is due. The first wait after a probe is the evidence interval (srtt x 9/8 + 5 ms, at least 10 ms): if an ack that
/// advanced arrives in it, the count resets and the sweep judges what is left by the packet and time thresholds; if not, the path is silent and the run is judged. Later probes back off.
fn probe_wait(cnt: u32, srtt_ns: i64, base_ns: i64) -> i64 {
    if cnt <= 1 {
        (srtt_ns * 9 / 8 + 5_000_000).max(10_000_000)
    } else {
        (base_ns << (cnt - 1).min(4)).max(10_000_000)
    }
}

/// how many stored datagrams a probe may judge lost: its two oldest, and with the tail repair, from the second probe of a silence on (cnt = probes already fired since the last
/// advancing ack), the whole run older than the time threshold up to `run_max`
fn probe_limit(tail: bool, cnt: u32, run_max: usize) -> usize {
    if tail && cnt >= 1 {
        run_max.max(2)
    } else {
        2
    }
}

const PKT_THRESHOLD: u32 = 3;
const PKT_EXTRA_MAX: u32 = 192; // 3 + 192 stays inside the 1024-bit ack window

/// the loss judgement of one stored datagram against an ack (RFC 9002 section 6.1, pn arithmetic modulo 2^32): None = newer than the largest acked (not judgeable yet).
/// `d` = largest - pn, `win` bit k = pn (largest - k) was received, `largest_sent` = send time of the largest acked datagram, `thr_ns` = the time threshold.
#[cfg(test)]
fn judge_one(d: u32, acked: bool, sent_ns: i64, largest_sent: i64, thr_ns: i64) -> Option<Verdict> {
    judge_one_pkt(d, acked, sent_ns, largest_sent, thr_ns, PKT_THRESHOLD)
}

fn judge_one_pkt(
    d: u32,
    acked: bool,
    sent_ns: i64,
    largest_sent: i64,
    thr_ns: i64,
    pkt: u32,
) -> Option<Verdict> {
    if (d as i32) < 0 {
        return None;
    }
    if d < WINBITS {
        if acked {
            return Some(Verdict::Acked);
        }
        if d >= pkt || (largest_sent > 0 && largest_sent - sent_ns >= thr_ns) {
            return Some(Verdict::Lost);
        }
        return Some(Verdict::Keep);
    }
    Some(Verdict::Slid)
}

impl UState {
    /// a new connection of the same lane starts its counters where the previous one ended: the lane's counters stay monotonic across re-dials (Prometheus counters, lab deltas)
    pub fn inherit(&self, p: &UState) {
        for (a, b) in [
            (&self.dg_tx, &p.dg_tx),
            (&self.dg_rx, &p.dg_rx),
            (&self.acks_tx, &p.acks_tx),
            (&self.acked, &p.acked),
            (&self.lost, &p.lost),
            (&self.inflight_evicted, &p.inflight_evicted),
            (&self.pace_waits, &p.pace_waits),
            (&self.pace_wait_ns, &p.pace_wait_ns),
            (&self.pace_coarse, &p.pace_coarse),
            (&self.retx_frames, &p.retx_frames),
            (&self.retx_bytes, &p.retx_bytes),
            (&self.retx_aged, &p.retx_aged),
            (&self.retx_giveup, &p.retx_giveup),
            (&self.retx_hedged, &p.retx_hedged),
            (&self.retx_spurious_judged, &p.retx_spurious_judged),
            (&self.spur_bytes, &p.spur_bytes),
            (&self.slid, &p.slid),
            (&self.ack_rx, &p.ack_rx),
            (&self.pto_total, &p.pto_total),
            (&self.judged_dg, &p.judged_dg),
            (&self.handed_over, &p.handed_over),
        ] {
            a.store(b.load(Relaxed), Relaxed);
        }
        for k in 0..5 {
            self.ack_jump[k].store(p.ack_jump[k].load(Relaxed), Relaxed);
            self.jdg_dg[k].store(p.jdg_dg[k].load(Relaxed), Relaxed);
            self.jdg_fr[k].store(p.jdg_fr[k].load(Relaxed), Relaxed);
            self.retx_rule[k].store(p.retx_rule[k].load(Relaxed), Relaxed);
        }
        for k in 0..4 {
            self.spur_rule[k].store(p.spur_rule[k].load(Relaxed), Relaxed);
        }
        for k in 0..9 {
            self.ackgap_rx[k].store(p.ackgap_rx[k].load(Relaxed), Relaxed);
            self.ackgap_tx[k].store(p.ackgap_tx[k].load(Relaxed), Relaxed);
        }
    }

    pub fn keyed(mut self, k: (u64, u64), client: bool) -> UState {
        self.k0 = k.0;
        self.k1 = k.1;
        self.tx_dir = if client { 0 } else { 1 };
        self
    }

    fn tag(&self, dir: u8, covered: &[u8]) -> [u8; TAGL] {
        let mut b = [0u8; 64];
        b[0] = dir;
        let n = covered.len().min(63);
        b[1..1 + n].copy_from_slice(&covered[..n]);
        siphash24(self.k0, self.k1, &b[..1 + n]).to_le_bytes()
    }

    /// append the tag of buf[start..] (header + ack block) in the sending direction
    fn seal(&self, buf: &mut Vec<u8>, start: usize) {
        let t = self.tag(self.tx_dir, &buf[start..]);
        buf.extend_from_slice(&t);
    }

    pub fn new(token: u64) -> UState {
        let now = mono_ns();
        UState {
            token,
            pn_tx: AtomicU32::new(0),
            sent_ns: (0..RING).map(|_| AtomicI64::new(0)).collect(),
            have_ack: AtomicBool::new(false),
            acked_largest: AtomicU32::new(0),
            scanned: AtomicU32::new(0),
            rx: Mutex::new(Rx {
                any: false,
                largest: 0,
                win: [0; WINW],
                largest_ns: 0,
                pending: false,
                first_ns: 0,
                count: 0,
                last_tx_ns: 0,
                force: false,
                fast: 0,
            }),
            ack_now: Notify::new(),
            last_rx_ns: AtomicI64::new(now),
            last_ack_ns: AtomicI64::new(now),
            eliciting_out: AtomicU32::new(0),
            first_out_ns: AtomicI64::new(0),
            last_probe_ns: AtomicI64::new(0),
            srtt_us: AtomicU32::new(0),
            dg_tx: AtomicU64::new(0),
            dg_rx: AtomicU64::new(0),
            acks_tx: AtomicU64::new(0),
            acked: AtomicU64::new(0),
            lost: AtomicU64::new(0),
            srtt_us_pub: AtomicU32::new(0),
            inflight: Mutex::new(InFl {
                ents: VecDeque::with_capacity(RING),
                frames: VecDeque::with_capacity(RING),
                tmp_e: Vec::new(),
                tmp_f: Vec::new(),
            }),
            retx_frames: AtomicU64::new(0),
            retx_bytes: AtomicU64::new(0),
            retx_aged: AtomicU64::new(0),
            retx_giveup: AtomicU64::new(0),
            retx_hedged: AtomicU64::new(0),
            retx_spurious_judged: AtomicU64::new(0),
            spur_bytes: AtomicU64::new(0),
            lostpn: Mutex::new(VecDeque::new()),
            slid: AtomicU64::new(0),
            jdg_dg: Default::default(),
            jdg_fr: Default::default(),
            retx_rule: Default::default(),
            spur_rule: Default::default(),
            ackgap_rx: Default::default(),
            ackgap_tx: Default::default(),
            pto_count: AtomicU32::new(0),
            pto_total: AtomicU64::new(0),
            judged_dg: AtomicU64::new(0),
            reorder_extra_ns: AtomicI64::new(0),
            pkt_extra: AtomicU32::new(0),
            rw_t: AtomicI64::new(0),
            rw_judged: AtomicU64::new(0),
            rw_spur: AtomicU64::new(0),
            rw_quiet: AtomicU32::new(0),
            handed_over: AtomicU64::new(0),
            ack_rx: AtomicU64::new(0),
            ack_jump: [
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
                AtomicU64::new(0),
            ],
            k0: 0,
            k1: 0,
            tx_dir: 0,
            inflight_n: AtomicU32::new(0),
            inflight_evicted: AtomicU64::new(0),
            pace_waits: AtomicU64::new(0),
            pace_wait_ns: AtomicU64::new(0),
            pace_coarse: AtomicU64::new(0),
            pace_run_max: AtomicU32::new(0),
        }
    }

    fn rx_note(&self, pn: u32, eliciting: bool, now: i64) {
        let mut wake = false;
        {
            let mut r = self.rx.lock().unwrap();
            if !r.any {
                r.any = true;
                r.largest = pn;
                r.win = [0; WINW];
                r.win[0] = 1;
                r.largest_ns = now;
            } else if pn_after(pn, r.largest) {
                let d = pn.wrapping_sub(r.largest);
                if d > 1 {
                    r.fast = 4; // a hole opened
                }
                win_shift(&mut r.win, d);
                win_set(&mut r.win, 0);
                r.largest = pn;
                r.largest_ns = now;
            } else {
                let back = r.largest.wrapping_sub(pn);
                win_set(&mut r.win, back);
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
                if r.fast > 0 {
                    r.fast -= 1;
                    r.force = true;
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
        (
            r.count >= ACK_EVERY || r.force || left <= 0,
            true,
            left.max(0),
        )
    }

    fn take_ack(&self, now: i64) -> Option<[u8; ACKB]> {
        let mut r = self.rx.lock().unwrap();
        if !r.pending {
            return None;
        }
        r.pending = false;
        r.count = 0;
        r.force = false;
        if r.last_tx_ns > 0 {
            self.ackgap_tx[gap_bucket(now - r.last_tx_ns)].fetch_add(1, Relaxed);
        }
        r.last_tx_ns = now;
        let mut b = [0u8; ACKB];
        b[..4].copy_from_slice(&r.largest.to_le_bytes());
        b[4..8].copy_from_slice(
            &(((now - r.largest_ns) / 1000).clamp(0, u32::MAX as i64) as u32).to_le_bytes(),
        );
        for k in 0..WINW {
            b[8 + 8 * k..16 + 8 * k].copy_from_slice(&r.win[k].to_le_bytes());
        }
        Some(b)
    }

    fn on_ack(&self, s: &Session, l: &Lane, b: &[u8], now: i64) {
        let largest = u32::from_le_bytes(b[..4].try_into().unwrap());
        let delay_us = u32::from_le_bytes(b[4..8].try_into().unwrap()) as i64;
        let mut win: Win = [0; WINW];
        for k in 0..WINW {
            win[k] = u64::from_le_bytes(b[8 + 8 * k..16 + 8 * k].try_into().unwrap());
        }
        let first = !self.have_ack.swap(true, Relaxed);
        if !first && !pn_after(largest, self.acked_largest.load(Relaxed)) {
            return; // an old ack, or one that tells nothing new
        }
        if !first {
            let j = largest.wrapping_sub(self.acked_largest.load(Relaxed));
            self.ack_rx.fetch_add(1, Relaxed);
            if let Some(g) = ack_gap_ns(
                now,
                self.last_ack_ns.load(Relaxed),
                self.first_out_ns.load(Relaxed),
                self.eliciting_out.load(Relaxed),
            ) {
                self.ackgap_rx[gap_bucket(g)].fetch_add(1, Relaxed);
            }
            self.ack_jump[if j <= 8 {
                0
            } else if j <= 16 {
                1
            } else if j <= 32 {
                2
            } else if j <= 64 {
                3
            } else {
                4
            }]
            .fetch_add(1, Relaxed);
        }
        self.acked_largest.store(largest, Relaxed);
        self.pto_count.store(0, Relaxed);
        self.last_ack_ns.store(now, Relaxed);
        self.eliciting_out.store(0, Relaxed);
        let sent = self.sent_ns[largest as usize % RING].load(Relaxed);
        if sent > 0 {
            let rtt = ((now - sent) / 1000 - delay_us).max(1) as u32;
            l.rtt_min_slot.fetch_min(rtt, Relaxed);
            l.rtt_raw.store(rtt, Relaxed);
            l.probe_min.fetch_min(rtt, Relaxed);
            l.probe_max.fetch_max(rtt, Relaxed);
            let old = self.srtt_us.load(Relaxed);
            let srtt = if old == 0 {
                rtt
            } else {
                old - old / 8 + rtt / 8
            };
            self.srtt_us.store(srtt, Relaxed);
            self.srtt_us_pub.store(srtt, Relaxed);
            l.rtt_us.store(srtt, Relaxed);
        }
        // judge every datagram at least 3 behind the largest: in the peer's window = acknowledged, not in it = lost
        let (mut ok, mut bad) = (0u64, 0u64);
        if let Some((from, cnt)) = scan_span(largest, self.scanned.load(Relaxed)) {
            for k in 0..cnt {
                if win_bit(&win, largest.wrapping_sub(from.wrapping_add(k))) {
                    ok += 1;
                } else {
                    bad += 1;
                }
            }
            self.scanned.store(largest.wrapping_sub(3), Relaxed);
        }
        self.acked.fetch_add(ok, Relaxed);
        self.lost.fetch_add(bad, Relaxed);
        // step 3 (b): judge the store against this ack: acked entries free their buffers, lost ones go to repair()
        let latest_rtt_us = if sent > 0 {
            ((now - sent) / 1000 - delay_us).max(1)
        } else {
            0
        };
        let thr_ns = (self.srtt_us.load(Relaxed) as i64).max(latest_rtt_us) * 1000 * 9 / 8
            + self.reorder_extra_ns.load(Relaxed);
        let (freed, lost) = self.sweep(largest, &win, sent, thr_ns);
        if !freed.is_empty() {
            l.d_back
                .fetch_add(freed.iter().map(|f| f.len() as u64).sum::<u64>(), Relaxed);
        }
        if !lost.is_empty() {
            l.d_bretx
                .fetch_add(lost.iter().map(|f| f.0.len() as u64).sum::<u64>(), Relaxed);
            // lost bytes = the 'retransmitted share' of a TCP lane
        }
        if !freed.is_empty() {
            let mut pool = l.fpool.lock().unwrap();
            for fr in freed {
                if pool.len() < 8192 {
                    pool.push(fr);
                }
            }
        }
        // spurious retransmits: a datagram judged lost earlier whose pn is acked now (it arrived, only late: a standing queue, reordering) cost a retransmit for nothing
        {
            let mut lp = self.lostpn.lock().unwrap();
            if !lp.is_empty() {
                let (mut n_sp, mut b_sp) = (0u64, 0u64);
                lp.retain(|&(pn, bytes, rule)| {
                    let dd = largest.wrapping_sub(pn);
                    if (dd as i32) < 0 {
                        return true; // newer than this ack
                    }
                    if (dd as u64) >= WINBITS as u64 {
                        return false; // left the window unseen: never counted
                    }
                    if win_bit(&win, dd) {
                        n_sp += 1;
                        b_sp += bytes as u64;
                        if let Some(c) = self.spur_rule.get(rule as usize) {
                            c.fetch_add(1, Relaxed);
                        }
                        return false;
                    }
                    true
                });
                if n_sp > 0 {
                    self.retx_spurious_judged.fetch_add(n_sp, Relaxed);
                    self.spur_bytes.fetch_add(b_sp, Relaxed);
                    l.d_bspur.fetch_add(b_sp, Relaxed);
                }
            }
        }
        self.adapt_reorder(now);
        if !lost.is_empty() {
            self.repair(s, l, lost, now);
        }
    }

    /// -lane-reorder-adapt: every 2 s compare the datagrams judged lost with those of them that turned out to have arrived: above 20 % spurious (from 4 judged)
    /// the time threshold grows by srtt/4 (up to +1 x srtt) and the packet threshold by 1 (up to +13); in a quiet window both halve
    fn adapt_reorder(&self, now: i64) {
        if !crate::REORDER_ADAPT.load(Relaxed) {
            return;
        }
        let t0 = self.rw_t.load(Relaxed);
        if t0 == 0 {
            self.rw_t.store(now, Relaxed);
            self.rw_judged.store(self.judged_dg.load(Relaxed), Relaxed);
            self.rw_spur
                .store(self.retx_spurious_judged.load(Relaxed), Relaxed);
            return;
        }
        if now - t0 < 2_000_000_000 {
            return;
        }
        let (j, sp) = (
            self.judged_dg.load(Relaxed),
            self.retx_spurious_judged.load(Relaxed),
        );
        let (dj, ds) = (
            j.saturating_sub(self.rw_judged.load(Relaxed)),
            sp.saturating_sub(self.rw_spur.load(Relaxed)),
        );
        self.rw_t.store(now, Relaxed);
        self.rw_judged.store(j, Relaxed);
        self.rw_spur.store(sp, Relaxed);
        let srtt = self.srtt_us.load(Relaxed) as i64 * 1000;
        let (ex, pk) = (
            self.reorder_extra_ns.load(Relaxed),
            self.pkt_extra.load(Relaxed),
        );
        if dj >= 4 && ds * 5 > dj {
            self.rw_quiet.store(0, Relaxed);
            self.reorder_extra_ns
                .store((ex + srtt / 4).min(srtt.max(5_000_000)), Relaxed);
            self.pkt_extra
                .store((pk * 2 + 1).min(PKT_EXTRA_MAX), Relaxed); // doubles: a path that reorders by 80 datagrams (10 ms at 8k pps) needs far more than +13
        } else if (dj >= 4 && ds * 10 <= dj)
            || (dj == 0 && self.rw_quiet.fetch_add(1, Relaxed) >= 2)
        {
            // clean evidence (a low spurious share) or three silent windows in a row: both allowances halve
            self.reorder_extra_ns.store(ex / 2, Relaxed);
            self.pkt_extra.store(pk / 2, Relaxed);
        }
    }

    /// ns until the next probe timeout is due (negative or 0 = due now); None = nothing in flight. The first probe: the oldest stored datagram is older than
    /// (2 x srtt + 5 ms), at least 10 ms. With the tail repair the next probes are timed from the previous probe (probe on evidence, `probe_wait`): an ack that advanced in between resets the count.
    fn pto_due(&self, now: i64) -> Option<i64> {
        let g = self.inflight.lock().unwrap();
        let e = g.ents.front()?;
        let srtt = self.srtt_us.load(Relaxed) as i64 * 1000;
        let base = if srtt == 0 {
            100_000_000
        } else {
            srtt * 2 + 5_000_000
        };
        let cnt = self.pto_count.load(Relaxed);
        if cnt >= 1 && crate::TAIL_REPAIR.load(Relaxed) {
            return Some(self.last_probe_ns.load(Relaxed) + probe_wait(cnt, srtt, base) - now);
        }
        let pto = (base << cnt.min(4)).max(10_000_000);
        Some(e.sent_ns + pto - now)
    }

    /// the probe: the two oldest stored datagrams are treated as lost (tail loss: no later datagram will ever make the packet threshold fire)
    fn pto_fire(&self, s: &Session, l: &Lane, now: i64) {
        let mut lost: Vec<(Vec<u8>, i64, u8)> = Vec::new();
        {
            let mut g = self.inflight.lock().unwrap();
            let mut lp = self.lostpn.lock().unwrap();
            // -lane-tail-repair (0.0.58 dev): every stored datagram older than the time threshold (srtt x 9/8 + 5 ms) is judged lost together, at most -lane-probe-run (512) per probe,
            // so a burst that ends the traffic is repaired at once instead of two datagrams per probe. Probe on evidence (0.0.60 dev): the first probe of a silence judges only its two
            // oldest; the run waits one evidence interval (`probe_wait`) for an ack that advanced, which resets the count; the repair() age and attempt limits and the session bucket still apply
            let tail = crate::TAIL_REPAIR.load(Relaxed);
            let thr = self.srtt_us.load(Relaxed) as i64 * 1000 * 9 / 8
                + 5_000_000
                + self.reorder_extra_ns.load(Relaxed);
            let limit = probe_limit(
                tail,
                self.pto_count.load(Relaxed),
                crate::PROBE_RUN.load(Relaxed),
            ); // -lane-probe-run (attribution switch, default 512)
            let mut n_lost = 0usize;
            loop {
                let more = n_lost < 2
                    || (n_lost < limit && g.ents.front().is_some_and(|e| now - e.sent_ns >= thr));
                if !more {
                    break;
                }
                let rule = if n_lost < 2 { R_PROBE2 } else { R_PROBE_RUN };
                n_lost += 1;
                let Some(e) = g.ents.pop_front() else { break };
                let mut eb = 0u32;
                for _ in 0..e.n {
                    if let Some(f) = g.frames.pop_front() {
                        eb += f.len() as u32;
                        lost.push((f, e.sent_ns, rule));
                        self.jdg_fr[rule as usize].fetch_add(1, Relaxed);
                    }
                }
                self.jdg_dg[rule as usize].fetch_add(1, Relaxed);
                lp.push_back((e.pn, eb, rule));
            }
            self.judged_dg.fetch_add(n_lost as u64, Relaxed);
            while lp.len() > 4096 {
                lp.pop_front();
            }
            self.inflight_n.store(g.ents.len() as u32, Relaxed);
        }
        self.adapt_reorder(now);
        self.last_probe_ns.store(now, Relaxed);
        self.pto_count.fetch_add(1, Relaxed);
        self.pto_total.fetch_add(1, Relaxed);
        l.d_bretx
            .fetch_add(lost.iter().map(|f| f.0.len() as u64).sum::<u64>(), Relaxed);
        self.repair(s, l, lost, now);
    }

    /// the connection of this lane ended: what is still in the store goes to the other lanes (the age cutoff and the attempt limit of repair() apply)
    fn handover(&self, s: &Session, l: &Lane, now: i64) {
        let mut lost: Vec<(Vec<u8>, i64, u8)> = Vec::new();
        {
            let mut g = self.inflight.lock().unwrap();
            while let Some(e) = g.ents.pop_front() {
                for _ in 0..e.n {
                    if let Some(f) = g.frames.pop_front() {
                        lost.push((f, e.sent_ns, R_NONE));
                    }
                }
            }
            self.inflight_n.store(0, Relaxed);
        }
        self.handed_over.fetch_add(lost.len() as u64, Relaxed);
        self.repair(s, l, lost, now);
    }

    /// judge the stored datagrams with pn <= largest against the ack; returns (frames of acked datagrams, (frame, datagram send time) of lost ones). Entries still in doubt stay in the store.
    fn sweep(
        &self,
        largest: u32,
        win: &Win,
        largest_sent: i64,
        thr_ns: i64,
    ) -> (Vec<Vec<u8>>, Vec<(Vec<u8>, i64, u8)>) {
        let mut g = self.inflight.lock().unwrap();
        let mut tmp_e = std::mem::take(&mut g.tmp_e);
        let mut tmp_f = std::mem::take(&mut g.tmp_f);
        tmp_e.clear();
        tmp_f.clear();
        let pkt = PKT_THRESHOLD + self.pkt_extra.load(Relaxed);
        while let Some(&e) = g.ents.front() {
            if (largest.wrapping_sub(e.pn) as i32) < 0 {
                break;
            }
            g.ents.pop_front();
            for _ in 0..e.n {
                if let Some(f) = g.frames.pop_front() {
                    tmp_f.push(f);
                }
            }
            tmp_e.push(e);
        }
        let (mut freed, mut lost) = (Vec::new(), Vec::new());
        let mut lost_pn: Vec<(u32, u32, u8)> = Vec::new();
        let (mut keep_e, mut keep_f): (Vec<Ent>, Vec<Vec<u8>>) = (Vec::new(), Vec::new());
        let mut it = tmp_f.drain(..);
        for e in tmp_e.iter() {
            let dd = largest.wrapping_sub(e.pn);
            let v = judge_one_pkt(dd, win_bit(win, dd), e.sent_ns, largest_sent, thr_ns, pkt)
                .unwrap_or(Verdict::Keep);
            let mut eb = 0u32;
            let slid_lost = v == Verdict::Slid
                && crate::TAIL_REPAIR.load(Relaxed)
                && crate::SLID_REPAIR.load(Relaxed);
            let rule = if v == Verdict::Lost {
                if dd >= pkt {
                    R_PKT
                } else {
                    R_TIME
                }
            } else {
                R_SLID
            };
            for _ in 0..e.n {
                let Some(f) = it.next() else { break };
                eb += f.len() as u32;
                match v {
                    Verdict::Acked => freed.push(f),
                    Verdict::Slid => {
                        self.slid.fetch_add(1, Relaxed);
                        if slid_lost {
                            self.jdg_fr[R_SLID as usize].fetch_add(1, Relaxed);
                            lost.push((f, e.sent_ns, R_SLID)) // 0.0.58 dev: judged lost at the slide, repaired like any lost frame
                        } else {
                            freed.push(f)
                        }
                    }
                    Verdict::Lost => {
                        self.jdg_fr[rule as usize].fetch_add(1, Relaxed);
                        lost.push((f, e.sent_ns, rule))
                    }
                    Verdict::Keep => keep_f.push(f),
                }
            }
            if v == Verdict::Keep {
                keep_e.push(*e);
            }
            if v == Verdict::Lost || slid_lost {
                self.jdg_dg[rule as usize].fetch_add(1, Relaxed);
                lost_pn.push((e.pn, eb, rule));
            }
        }
        drop(it);
        for e in keep_e.into_iter().rev() {
            g.ents.push_front(e);
        }
        for f in keep_f.into_iter().rev() {
            g.frames.push_front(f);
        }
        if !lost_pn.is_empty() {
            self.judged_dg.fetch_add(lost_pn.len() as u64, Relaxed);
            let mut lp = self.lostpn.lock().unwrap();
            lp.extend(lost_pn);
            while lp.len() > 4096 {
                lp.pop_front();
            }
        }
        tmp_e.clear();
        g.tmp_e = tmp_e;
        g.tmp_f = tmp_f;
        self.inflight_n.store(g.ents.len() as u32, Relaxed);
        (freed, lost)
    }

    /// loss repair (UDPLANE repair design, decisions A-G): the frames of lost datagrams go to the front of the best other lane, charged to the session bucket
    fn repair(&self, s: &Session, l: &Lane, lost: Vec<(Vec<u8>, i64, u8)>, now: i64) {
        let wait_ns = s.wait_ns.load(Relaxed) as i64;
        let srtt_ns = self.srtt_us.load(Relaxed) as i64 * 1000;
        if wait_ns < srtt_ns * 5 / 2 + 5_000_000 && !WAIT_WARNED.swap(true, Relaxed) {
            eprintln!("udp2nlane: the reorder wait ({} ms) is below 2.5 x the lane RTT + 5 ms ({} ms): a retransmitted frame may arrive after the receiver skipped it", wait_ns / 1_000_000, (srtt_ns * 5 / 2 + 5_000_000) / 1_000_000);
        }
        let mut gave_up: Vec<u32> = Vec::new();
        let mut pool = l.fpool.lock().unwrap();
        for (fr, sent_ns, rule) in lost {
            if fr.len() < HDR {
                continue;
            }
            let raw = u16::from_be_bytes([fr[0], fr[1]]);
            let fast = raw & FLAG_FAST != 0;
            if fast && s.cfg.hedge {
                self.retx_hedged.fetch_add(1, Relaxed); // the twin on the other lane is its repair
                continue;
            }
            let seq = u32::from_be_bytes([fr[2], fr[3], fr[4], fr[5]]);
            let (mut born, mut attempts) = (sent_ns, 0u8);
            if !fast {
                if let Some(&(b, a)) = s.retx_meta.lock().unwrap().get(&seq) {
                    born = b;
                    attempts = a;
                }
            }
            if now - born >= wait_ns / 2 {
                self.retx_aged.fetch_add(1, Relaxed);
                if !fast {
                    gave_up.push(seq);
                }
            } else if attempts >= 2 {
                self.retx_giveup.fetch_add(1, Relaxed);
                if !fast {
                    gave_up.push(seq);
                }
            } else {
                self.retx_frames.fetch_add(1, Relaxed);
                if let Some(c) = self.retx_rule.get(rule as usize) {
                    c.fetch_add(1, Relaxed);
                }
                self.retx_bytes.fetch_add(fr.len() as u64, Relaxed);
                if !fast {
                    let mut mm = s.retx_meta.lock().unwrap();
                    if mm.len() > 4096 {
                        mm.retain(|_, v| now - v.0 < wait_ns);
                    }
                    mm.insert(seq, (born, attempts + 1));
                }
                s.bucket_take(fr.len(), true); // charged: new data waits instead of the wire going above -rate-total
                let target = match s.pick(Some(l.idx), true) {
                    Some(o) => o,
                    None => l,
                };
                Session::enqueue(target, fr, true);
                continue;
            }
            if pool.len() < 8192 {
                pool.push(fr);
            }
        }
        drop(pool);
        if !gave_up.is_empty() {
            s.send_skip(l, &gave_up);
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
fn send_batch(
    fd: i32,
    peer: Option<SocketAddr>,
    big: &[u8],
    sizes: &[usize],
    gso: bool,
) -> std::io::Result<usize> {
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
            SocketAddr::V6(_) => {
                return Err(std::io::Error::other(
                    "ipv6 peers are not supported by the step-2 batch path",
                ))
            }
        }
    }
    let mut iov: Vec<libc::iovec> = Vec::with_capacity(sizes.len());
    let mut off = 0usize;
    for &sz in sizes {
        iov.push(libc::iovec {
            iov_base: big[off..].as_ptr() as *mut libc::c_void,
            iov_len: sz,
        });
        off += sz;
    }
    // runs: (first, count)
    let mut runs: Vec<(usize, usize)> = Vec::with_capacity(sizes.len());
    let mut i = 0;
    while i < sizes.len() {
        let mut j = i + 1;
        if gso {
            while j < sizes.len()
                && sizes[j] == sizes[i]
                && j - i < 64
                && (j - i + 1) * sizes[i] <= 60_000
            {
                j += 1;
            }
        }
        runs.push((i, j - i));
        i = j;
    }
    let space = unsafe { libc::CMSG_SPACE(2) } as usize;
    let words = space / 8 + 1;
    let mut ctrl: Vec<u64> = if gso {
        vec![0u64; words * runs.len()]
    } else {
        Vec::new()
    };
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
pub async fn on_data(s: &Session, l: &Lane, u: &UState, d: &[u8], clk: &mut crate::Clk) -> bool {
    if d.len() < DHDR + TAGL {
        return true;
    }
    let flags = d[13];
    let hl = DHDR + if flags & 1 != 0 { ACKB } else { 0 };
    if d.len() < hl + TAGL || !ct_eq(&u.tag(1 - u.tx_dir, &d[..hl]), &d[hl..hl + TAGL]) {
        crate::BAD_TAG.fetch_add(1, Relaxed); // forged or damaged: dropped before anything is parsed or any liveness / ack state is touched
        return true;
    }
    let now = clk.ns(); // one read per receive batch (made stale if a hand-over to the reorder task waited)
    u.last_rx_ns.store(now, Relaxed);
    let pn = u32::from_le_bytes(d[9..13].try_into().unwrap());
    if flags & 1 != 0 {
        u.on_ack(s, l, &d[DHDR..DHDR + ACKB], now);
    }
    let off = hl + TAGL;
    u.dg_rx.fetch_add(1, Relaxed);
    u.rx_note(pn, off < d.len() || flags & 2 != 0, now);
    if off < d.len() && consume_frames(s, l, d, off, d.len(), clk).await.is_none() {
        return false;
    }
    true
}

/// frames of the lane queues into datagrams (and acks, keepalives); returns when the lane is dead
/// writer pacing (0.1.2 dev, `.agent/release/udp-pacing.md`): the lane writer sends runs of at most N datagrams (U2N_PACE, default 8) spaced at
/// PACE_GAIN x the lane cap, instead of draining its queue in back-to-back trains of 32 (one GSO skb at line rate). Waits below PACE_SLACK_NS are not
/// taken (the debt carries to the next run).
const PACE_GAIN: f64 = 1.25;
const PACE_SLACK_NS: i64 = 50_000;

/// a debt-form token bucket: `next_ns` is when the next run may start. An idle pacer does not save up, so at most one run leaves at once.
#[derive(Default, Clone, Copy)]
struct Pace {
    next_ns: i64,
}

impl Pace {
    /// ns a run must wait at `now` (0 = go). Urgent runs (a fast-path frame, an ack, a keepalive) never wait; they are charged all the same.
    fn wait_ns(&self, now: i64, urgent: bool) -> i64 {
        let w = self.next_ns - now;
        if urgent || w <= PACE_SLACK_NS {
            0
        } else {
            w
        }
    }

    /// a run of `bytes` left at `now`: the next may start bytes / rate after this one's start (rate in bytes per second; 0 = no pacing)
    fn charge(&mut self, now: i64, bytes: usize, rate: f64) {
        if rate <= 0.0 {
            return;
        }
        let start = self.next_ns.max(now);
        self.next_ns = start + (bytes as f64 * 1e9 / rate) as i64;
    }
}

/// the pacing rate (bytes per second) of a lane: PACE_GAIN x its cap while the cap rule runs, else 0 (no pacing: no rate to pace at). The cap can sit
/// above the lane's real share (at the ceiling); that is accepted: what the pacer must do is cut the trains into spaced runs. The session bucket
/// (-rate-total) still bounds the aggregate, and the cap's allowance still bounds what the lane takes.
fn pace_rate(cap_kbit: u64, cap_on: bool) -> f64 {
    if !cap_on || cap_kbit == 0 {
        0.0
    } else {
        cap_kbit as f64 * 125.0 * PACE_GAIN
    }
}

/// datagrams one send may carry: BATCH without pacing; with it N, one fewer when an ack may need a datagram of its own at the end, and one for an
/// urgent run that jumps the pacer (a fast-path frame)
fn pace_run_limit(n: usize, pacing: bool, ack_pending: bool, urgent_jump: bool) -> usize {
    if !pacing {
        BATCH
    } else if urgent_jump {
        1
    } else {
        n.saturating_sub(ack_pending as usize).clamp(1, BATCH)
    }
}

/// U2N_PACE (lab only): the run length N, 1-32, default 8
fn pace_n() -> usize {
    std::env::var("U2N_PACE")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .unwrap_or(8)
        .clamp(1, BATCH)
}

/// a frame of the fast path (small datagrams: pings, TCP acks inside the tunnel)
fn is_fast(f: &[u8]) -> bool {
    f.len() >= 2 && u16::from_be_bytes([f[0], f[1]]) & FLAG_FAST != 0
}

/// a sub-millisecond sleep: a timerfd (hrtimer, CLOCK_MONOTONIC) woken through tokio's reactor; tokio's own timer rounds up to 1 ms
struct HrTimer {
    fd: tokio::io::unix::AsyncFd<std::os::fd::OwnedFd>,
}

impl HrTimer {
    fn new() -> Option<HrTimer> {
        use std::os::fd::FromRawFd;
        let fd = unsafe {
            libc::timerfd_create(
                libc::CLOCK_MONOTONIC,
                libc::TFD_NONBLOCK | libc::TFD_CLOEXEC,
            )
        };
        if fd < 0 {
            return None;
        }
        let owned = unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) };
        // SAFETY: the timerfd is owned by this AsyncFd alone and lives as long as it (OwnedFd closes it on drop, after the deregistration)
        unsafe { tokio::io::unix::AsyncFd::register_with_interest(owned, Interest::READABLE) }
            .ok()
            .map(|fd| HrTimer { fd })
    }

    async fn sleep_ns(&self, ns: i64) {
        let raw = self.fd.as_raw_fd();
        let ns = ns.max(1);
        let spec = libc::itimerspec {
            it_interval: libc::timespec {
                tv_sec: 0,
                tv_nsec: 0,
            },
            it_value: libc::timespec {
                tv_sec: (ns / 1_000_000_000) as _, // time_t: 32 or 64 bits by libc and target
                tv_nsec: (ns % 1_000_000_000) as _,
            },
        };
        // re-arming resets the expiry count, so a timer left armed by a cancelled sleep cannot end this one early
        if unsafe { libc::timerfd_settime(raw, 0, &spec, std::ptr::null_mut()) } != 0 {
            sleep(Duration::from_nanos(ns as u64)).await;
            return;
        }
        loop {
            let Ok(mut g) = self.fd.readable().await else {
                return;
            };
            let mut b = [0u8; 8];
            if unsafe { libc::read(raw, b.as_mut_ptr() as *mut libc::c_void, 8) } == 8 {
                return;
            }
            g.clear_ready();
        }
    }
}

/// wait `ns` for the pacer: on the timerfd, or on tokio's timer (counted as coarse) when there is none
async fn pace_sleep(t: &Option<HrTimer>, ns: i64, u: &UState) {
    match t {
        Some(t) => t.sleep_ns(ns).await,
        None => {
            u.pace_coarse.fetch_add(1, Relaxed);
            sleep(Duration::from_nanos(ns.max(1) as u64)).await
        }
    }
}

/// a standalone ack datagram, if one is pending; returns its size (0 = none)
async fn send_ack_alone(u: &UState, tx: &USock, buf: &mut Vec<u8>, now: i64) -> usize {
    let Some(a) = u.take_ack(now) else {
        return 0;
    };
    let pn = u.pn_tx.fetch_add(1, Relaxed);
    u.sent_ns[pn as usize % RING].store(now, Relaxed);
    header(buf, u.token, pn, 1);
    buf.extend_from_slice(&a);
    u.seal(buf, 0);
    let _ = tx.send(buf).await;
    u.dg_tx.fetch_add(1, Relaxed);
    u.acks_tx.fetch_add(1, Relaxed);
    buf.len()
}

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
    let gmax = Duration::from_micros(s.cfg.gather_us); // -lane-gather-us: the longest wait; the actual wait is min(gmax, 7 datagrams at this lane's current rate)
    let mut gather = Duration::ZERO;
    let (mut pps_t0, mut pps_n, mut lane_pps) = (Instant::now(), 0u64, 0u64);
    let mut done: Vec<Vec<u8>> = Vec::with_capacity(16);
    let mut dgs: Vec<Ent> = Vec::with_capacity(BATCH);
    // writer pacing: opt-in with -lane-pace 1 (off by default: on a real path it gained nothing, and it costs sender CPU)
    let pace_on = s.cfg.lane_pace;
    let pace_n = pace_n();
    let timer = if pace_on { HrTimer::new() } else { None };
    let mut pace = Pace::default();
    let mut stash: VecDeque<Vec<u8>> = VecDeque::new(); // front-queue frames (repairs) taken while the pacer waited
    let (mut run_max, mut run_t0) = (0usize, Instant::now());
    loop {
        // the first frame (the one that did not fit last time, or the next queued), or a timer
        let first: Option<Vec<u8>> = if let Some(c) = carry.take() {
            Some(c)
        } else if let Some(f) = stash.pop_front() {
            Some(f)
        } else if let Ok(f) = frx.try_recv() {
            Some(f)
        } else if let Ok(f) = nrx.try_recv() {
            Some(f)
        } else {
            let now = mono_ns();
            let (_, pending, left) = u.ack_state(now);
            let mut wait = Duration::from_millis(500);
            if pending {
                wait = wait.min(Duration::from_nanos(left.max(100_000) as u64));
            }
            wait = wait.min(
                KEEPALIVE
                    .saturating_sub(last_tx.elapsed())
                    .max(Duration::from_millis(1)),
            );
            if let Some(d) = u.pto_due(now) {
                wait = wait.min(Duration::from_nanos(d.max(1_000_000) as u64));
            }
            tokio::select! {
                biased;
                f = frx.recv() => match f { Some(f) => Some(f), None => return },
                n = nrx.recv() => match n { Some(n) => Some(n), None => return },
                _ = u.ack_now.notified() => None,
                _ = sleep(wait) => None,
            }
        };
        let now = mono_ns();
        // death: ack-eliciting datagrams went out and nothing was acknowledged for 2 s since the first of them, or nothing at all arrived for 20 s
        if dead_no_ack(
            now,
            u.last_ack_ns.load(Relaxed),
            u.first_out_ns.load(Relaxed),
            u.eliciting_out.load(Relaxed),
        ) || now - u.last_rx_ns.load(Relaxed) > DEAD_SILENCE_NS
        {
            if let Some(f) = first {
                let _ = l.ntx.send(f); // back into the lane queue: requeue moves it to the other lanes with the rest
            }
            return;
        }
        let Some(first) = first else {
            // a timer: an ack that is due, or a keepalive
            if u.pto_due(now).is_some_and(|d| d <= 0) {
                u.pto_fire(&s, &l, now);
            }
            let rate = if pace_on {
                pace_rate(l.cap_kbit.load(Relaxed), s.cap_on.load(Relaxed))
            } else {
                0.0
            };
            if u.ack_state(now).0 {
                let b = send_ack_alone(&u, &tx, &mut buf, now).await;
                if b > 0 {
                    pace.charge(now, b, rate); // charged, never waits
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
                u.seal(&mut buf, 0);
                if u.eliciting_out.fetch_add(1, Relaxed) == 0 {
                    u.first_out_ns.store(now, Relaxed);
                }
                let _ = tx.send(&buf).await;
                u.dg_tx.fetch_add(1, Relaxed);
                pace.charge(now, buf.len(), rate);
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
            n += stash.len();
            stash.clear();
            let _ = l
                .qlen
                .try_update(Relaxed, Relaxed, |v| Some(v.saturating_sub(n)));
            l.room.notify_waiters();
            continue;
        }
        // writer pacing: wait until the pacer lets the next run go. Nothing of the run is built or stamped yet, so the RTT samples, the loss
        // judgement and the probe timer never count time spent here. While waiting: an ack that falls due goes out alone (charged), a probe that
        // falls due fires, a fast-path frame ends the wait (it goes alone, charged), and other front-queue frames (repairs) are kept for the run.
        let mut first = first;
        let rate = if pace_on {
            pace_rate(l.cap_kbit.load(Relaxed), s.cap_on.load(Relaxed))
        } else {
            0.0
        };
        let mut urgent = is_fast(&first);
        let mut jumped = false;
        if rate > 0.0 {
            jumped = urgent && pace.wait_ns(mono_ns(), false) > 0;
            loop {
                let t = mono_ns();
                let w = pace.wait_ns(t, urgent);
                if w == 0 {
                    break;
                }
                let (_, pending, left) = u.ack_state(t);
                let mut w2 = w;
                if pending {
                    w2 = w2.min(left.max(PACE_SLACK_NS));
                }
                if let Some(d) = u.pto_due(t) {
                    w2 = w2.min(d.max(PACE_SLACK_NS));
                }
                u.pace_waits.fetch_add(1, Relaxed);
                let got = tokio::select! {
                    biased;
                    f = frx.recv() => Some(f),
                    _ = u.ack_now.notified() => None,
                    _ = pace_sleep(&timer, w2, &u) => None,
                };
                let t2 = mono_ns();
                u.pace_wait_ns.fetch_add((t2 - t).max(0) as u64, Relaxed);
                match got {
                    Some(None) => return,
                    Some(Some(f)) => {
                        if is_fast(&f) {
                            stash.push_front(std::mem::replace(&mut first, f));
                            urgent = true;
                            jumped = true;
                        } else {
                            stash.push_back(f);
                        }
                    }
                    None => {
                        if u.pto_due(t2).is_some_and(|d| d <= 0) {
                            u.pto_fire(&s, &l, t2);
                        }
                        if u.ack_state(t2).0 {
                            let b = send_ack_alone(&u, &tx, &mut buf, t2).await;
                            if b > 0 {
                                pace.charge(t2, b, rate);
                                last_tx = Instant::now();
                            }
                        }
                    }
                }
            }
        }
        // after the pacer: the run's stamps and its ack delay start here (no pacer: nothing waited since `now` was read)
        let now = if rate > 0.0 { mono_ns() } else { now };
        // up to BATCH datagrams (with pacing: a run of at most N) from what is queued now (no waiting for more): each = header, (an ack in the first one), frames until the next does not fit
        big.clear();
        sizes.clear();
        done.clear();
        dgs.clear();
        let mut ack_pending = u.ack_state(now).1; // taken only when it fits next to a frame (the 40-byte block does not fit next to a full-size WireGuard frame)
        let lim = pace_run_limit(pace_n, rate > 0.0, ack_pending, jumped);
        if !gmax.is_zero() {
            // adaptive: aim at about 7 datagrams per batch; at a high rate the wait vanishes (7 / 150 kpps = 47 us), at a low one the cap applies
            // off above GATHER_OFF_PPS per lane: x86 at 26 kpps per lane the gain was 3 % of tool CPU (under the 5 % bar), at the router's ~10 kpps per lane 8 %
            gather = if lane_pps == 0 || lane_pps > GATHER_OFF_PPS {
                Duration::ZERO
            } else {
                gmax.min(Duration::from_nanos(7_000_000_000 / lane_pps))
            };
        }
        // the gather wait's clock: read at the batch start and again after each frame the wait brought (only while gathering)
        let t_batch = if gather.is_zero() {
            last_batch
        } else {
            Instant::now()
        };
        let mut t_gather = t_batch;
        let mut next = Some(first);
        while sizes.len() < lim {
            let f0 = match next.take() {
                Some(f) => f,
                None => {
                    if let Some(c) = carry.take() {
                        c
                    } else if let Some(f) = stash.pop_front() {
                        f
                    } else if let Ok(f) = frx.try_recv() {
                        f
                    } else if let Ok(f) = nrx.try_recv() {
                        f
                    } else if !gather.is_zero()
                        && sizes.len() < 8
                        && t_gather.saturating_duration_since(last_batch)
                            < gather * 2 + Duration::from_micros(500)
                        && t_gather.saturating_duration_since(t_batch) < gather
                    {
                        // traffic is flowing but thin: wait a little (at most `gather` after the first frame) so the sendmmsg carries more than one datagram
                        let dl = tokio::time::Instant::from_std(t_batch + gather);
                        let got = tokio::select! {
                            biased;
                            f = frx.recv() => f,
                            n = nrx.recv() => n,
                            _ = tokio::time::sleep_until(dl) => None,
                        };
                        match got {
                            Some(f) => {
                                t_gather = Instant::now();
                                f
                            }
                            None => break,
                        }
                    } else {
                        break;
                    }
                }
            };
            if DHDR + TAGL + f0.len() > MTU {
                // cannot ever fit (the lane MTU is below the frame): count and drop
                s.oversize.fetch_add(1, Relaxed);
                let _ = l
                    .qlen
                    .try_update(Relaxed, Relaxed, |v| Some(v.saturating_sub(1)));
                continue;
            }
            let start = big.len();
            let pn = u.pn_tx.fetch_add(1, Relaxed);
            let with_ack =
                if sizes.is_empty() && ack_pending && DHDR + ACKB + TAGL + f0.len() <= MTU {
                    ack_pending = false;
                    u.take_ack(now)
                } else {
                    None
                };
            header_into(&mut big, u.token, pn, with_ack.is_some() as u8);
            if let Some(a) = with_ack {
                big.extend_from_slice(&a);
            }
            u.seal(&mut big, start);
            let nb = done.len();
            big.extend_from_slice(&f0);
            done.push(f0);
            loop {
                let f = if let Some(f) = stash.pop_front() {
                    f
                } else if let Ok(f) = frx.try_recv() {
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
            dgs.push(Ent {
                pn,
                n: (done.len() - nb) as u16,
                sent_ns: now,
            });
            sizes.push(big.len() - start);
        }
        let data_dgs = sizes.len();
        let done_n = done.len();
        if ack_pending && u.ack_state(now).0 {
            // the ack did not fit next to a frame: a datagram of its own at the end of the batch (it cannot wait for an idle moment under bulk traffic)
            if let Some(a) = u.take_ack(now) {
                let start = big.len();
                let pn = u.pn_tx.fetch_add(1, Relaxed);
                u.sent_ns[pn as usize % RING].store(now, Relaxed);
                header_into(&mut big, u.token, pn, 1);
                big.extend_from_slice(&a);
                u.seal(&mut big, start);
                sizes.push(big.len() - start);
                u.acks_tx.fetch_add(1, Relaxed);
            }
        }
        if sizes.is_empty() {
            continue;
        }
        last_batch = Instant::now(); // one read serves the gather clock and the rate estimate
        pps_n += done_n as u64;
        let pps_e = last_batch.saturating_duration_since(pps_t0);
        if pps_e >= Duration::from_millis(100) {
            lane_pps = pps_n * 1_000_000_000 / (pps_e.as_nanos() as u64).max(1);
            pps_t0 = last_batch;
            pps_n = 0;
        }
        if u.eliciting_out.fetch_add(data_dgs as u32, Relaxed) == 0 {
            u.first_out_ns.store(now, Relaxed);
        }
        let count = done.len();
        {
            // the store is filled BEFORE the datagrams leave, so an ack can never find its entry missing
            let mut g = u.inflight.lock().unwrap();
            for &e in dgs.iter() {
                g.ents.push_back(e);
            }
            for fr in done.drain(..) {
                g.frames.push_back(fr);
            }
            if g.ents.len() > RING {
                let mut pool = l.fpool.lock().unwrap();
                while g.ents.len() > RING {
                    let n = g.ents.pop_front().unwrap().n;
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
            let r = tx.sock.try_io(Interest::WRITABLE, || {
                send_batch(fd, tx.peer, &big[off..], &sizes[sent..], gso)
            });
            match r {
                Ok(k) if k > 0 => {
                    off += sizes[sent..sent + k].iter().sum::<usize>();
                    sent += k;
                    if sent < sizes.len() {
                        crate::TX_SHORT.fetch_add(1, Relaxed);
                    }
                }
                Ok(_) => {
                    crate::TX_ERR.fetch_add(1, Relaxed);
                    break;
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    crate::TX_EAGAIN.fetch_add(1, Relaxed);
                    if tx.sock.writable().await.is_err() {
                        break;
                    }
                }
                Err(e)
                    if gso
                        && matches!(
                            e.raw_os_error(),
                            Some(libc::EIO)
                                | Some(libc::EOPNOTSUPP)
                                | Some(libc::EINVAL)
                                | Some(libc::ENOPROTOOPT)
                        ) =>
                {
                    gso = false; // retry the same datagrams without GSO
                }
                Err(_) => {
                    crate::TX_ERR.fetch_add(1, Relaxed);
                    break;
                }
            }
        }
        u.dg_tx.fetch_add(sizes.len() as u64, Relaxed);
        if rate > 0.0 {
            pace.charge(mono_ns(), big.len(), rate); // (without a rate the pacer ignores the time)
        }
        let t_sent = Instant::now(); // one read for the run gauge and the keepalive clock
        run_max = run_max.max(sizes.len());
        u.pace_run_max.fetch_max(sizes.len() as u32, Relaxed);
        if t_sent.saturating_duration_since(run_t0) >= Duration::from_secs(1) {
            u.pace_run_max.store(run_max as u32, Relaxed);
            run_max = 0;
            run_t0 = t_sent;
        }
        last_tx = t_sent;
        l.qlen.fetch_sub(count, Relaxed);
        l.tx_pk.fetch_add(count as u64, Relaxed);
        l.wr.fetch_add(1, Relaxed);
        l.wb.fetch_add(big.len() as u64, Relaxed);
        l.d_bsent.fetch_add(big.len() as u64, Relaxed); // the counters the TCP-lane controllers read (weight, re-dial, rate law): see UDP2NLANE-STEP4-DESIGN.md
        l.room.notify_waiters();
    }
}

/// the client's receive loop of one lane: recvmmsg batches
async fn client_reader(s: Arc<Session>, l: Arc<Lane>, u: Arc<UState>, sock: Arc<UdpSocket>) {
    let mut rb = RecvBatch::with_gro(
        BATCH,
        if s.cfg.lane_gro {
            Some(sock.as_raw_fd())
        } else {
            None
        },
    );
    loop {
        match read_batch(&sock, &mut rb).await {
            Ok(n) => {
                let mut clk = crate::Clk::default();
                for i in 0..n {
                    for d in rb.segs(i) {
                        if d.is_empty() {
                            continue;
                        }
                        if d[0] == T_DATA {
                            if !on_data(&s, &l, &u, d, &mut clk).await {
                                return;
                            }
                        } else if d[0] == T_RESET
                            && d.len() >= 9
                            && u64::from_le_bytes(d[1..9].try_into().unwrap()) == u.token
                        {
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
pub async fn run(
    s: Arc<Session>,
    l: Arc<Lane>,
    u: Arc<UState>,
    tx: Arc<USock>,
    lport: u64,
    rd: Option<Arc<UdpSocket>>,
) {
    l.kick.notify_waiters(); // end a previous connection of this lane
    let my = l.gen.fetch_add(1, Relaxed) + 1;
    s.requeue(&l).await;
    l.woff.store(0, Relaxed);
    l.alive.store(true, Relaxed);
    l.room.notify_waiters();
    l.fd.store(-1, Relaxed); // no tcp_info for this lane
    l.lport.store(lport, Relaxed);
    *l.remote.lock().unwrap() = tx.peer.or_else(|| tx.sock.peer_addr().ok());
    l.ufd.store(
        if rd.is_some() {
            tx.sock.as_raw_fd()
        } else {
            -1
        },
        Relaxed,
    ); // a client lane's own socket; a server lane shares the listen socket (counted as socket="listen")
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
        l.ufd.store(-1, Relaxed); // the socket closes with this connection: its fd number may be reused
        u.handover(&s, &l, mono_ns());
        s.requeue(&l).await;
    }
}

// ------------------------------------------------------------------ client
/// one UDP connection of a client lane: handshake over datagrams, then run. Err = it never got to run.
/// one probe of the UDP transport (the auto fallback's way back): HELLO, wait for the server's CHAL; nothing is authenticated, no lane is taken over
/// the HELLO: type | wire version (2, LE) | random padding to 40 bytes
fn hello_msg() -> Vec<u8> {
    let mut hello = vec![0u8; 40];
    hello[0] = T_HELLO;
    getrandom::getrandom(&mut hello[3..]).unwrap();
    hello[1..3].copy_from_slice(&WIRE_VERSION.to_le_bytes());
    hello
}

/// the wire version a HELLO names (bytes 1-2; a build before the wire version sends random padding there, which reads as an unknown version)
fn hello_version(hello: &[u8]) -> u16 {
    u16::from_le_bytes([hello[1], hello[2]])
}

fn refuse_msg() -> [u8; 7] {
    let mut r = [0u8; 7];
    r[0] = T_REFUSE;
    r[1..5].copy_from_slice(MAGIC4);
    r[5..7].copy_from_slice(&WIRE_VERSION.to_le_bytes());
    r
}

/// the server's version, if `d` is a refusal
fn refusal_version(d: &[u8]) -> Option<u16> {
    (d.len() == 7 && d[0] == T_REFUSE && &d[1..5] == MAGIC4)
        .then(|| u16::from_le_bytes([d[5], d[6]]))
}

fn refusal_error(server: u16) -> std::io::Error {
    crate::WIRE_MISMATCH.fetch_add(1, Relaxed);
    std::io::Error::other(format!(
        "wire version mismatch: the server speaks {server}, this client {WIRE_VERSION}: both ends must be the same udp2nlane build"
    ))
}

/// the signed handshake transcripts bind the wire version next to the ephemeral key
fn wire_ext(cpk: &[u8; 32]) -> [u8; 34] {
    let mut e = [0u8; 34];
    e[..32].copy_from_slice(cpk);
    e[32..].copy_from_slice(&WIRE_VERSION.to_le_bytes());
    e
}

pub async fn probe(cfg: &Cfg) -> std::io::Result<()> {
    let addr = lookup_host(&cfg.connect_udp)
        .await?
        .next()
        .ok_or_else(|| std::io::Error::other("cannot resolve"))?;
    let sock = UdpSocket::bind(if addr.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    })
    .await?;
    sock.connect(addr).await?;
    let mut buf = vec![0u8; 2048];
    let hello = hello_msg();
    for _ in 0..3 {
        sock.send(&hello).await?;
        if let Ok(Ok(n)) = timeout(Duration::from_secs(1), sock.recv(&mut buf)).await {
            if let Some(v) = refusal_version(&buf[..n]) {
                return Err(refusal_error(v));
            }
            if n == 1 + CH_LEN && buf[0] == T_CHAL && &buf[1..5] == MAGIC4 {
                return Ok(());
            }
        }
    }
    Err(std::io::Error::other(
        "no answer to HELLO (udp blocked, or not a udp2nlane server)",
    ))
}

pub async fn client_lane_once(
    cfg: &Cfg,
    s: &Arc<Session>,
    l: &Arc<Lane>,
    sid: &[u8; 8],
) -> std::io::Result<()> {
    let addr = lookup_host(&cfg.connect_udp)
        .await?
        .next()
        .ok_or_else(|| std::io::Error::other("cannot resolve"))?;
    let sock = UdpSocket::bind(if addr.is_ipv4() {
        "0.0.0.0:0"
    } else {
        "[::]:0"
    })
    .await?;
    sock.connect(addr).await?;
    let lport = sock.local_addr().map(|a| a.port() as u64).unwrap_or(0);
    l.rcvbuf.store(
        set_udp_bufs_checked(&sock, cfg.udpbuf.max(4 << 20), "the UDP lane socket"),
        Relaxed,
    );
    let mut buf = vec![0u8; 2048];
    // HELLO -> CHAL (retransmitted every second, 5 tries)
    let hello = hello_msg();
    let mut challenge = [0u8; 32];
    let mut got = false;
    for _ in 0..(if cfg.transport == "auto" { 3 } else { 5 }) {
        sock.send(&hello).await?;
        if let Ok(Ok(n)) = timeout(Duration::from_secs(1), sock.recv(&mut buf)).await {
            if let Some(v) = refusal_version(&buf[..n]) {
                return Err(refusal_error(v));
            }
            if n == 1 + CH_LEN && buf[0] == T_CHAL && &buf[1..5] == MAGIC4 {
                challenge.copy_from_slice(&buf[5..37]);
                got = true;
                break;
            }
        }
    }
    if !got {
        return Err(std::io::Error::other(
            "no answer to HELLO (udp blocked, or not a udp2nlane server)",
        ));
    }
    let n_lanes = s.lanes.len();
    let mut csk = [0u8; 32];
    getrandom::getrandom(&mut csk).unwrap();
    let cpk = x25519_pub(&csk);
    let (hs, cnonce, pk) = client_auth_msg(cfg, &challenge, sid, l.idx, n_lanes, &wire_ext(&cpk))?;
    // AUTH = the cookie (the first 16 bytes of the challenge: the server checks it before any signature work) | our ephemeral key | the signed message
    let mut auth = Vec::with_capacity(1 + COOKIE + 32 + CLI_HS);
    auth.push(T_AUTH);
    auth.extend_from_slice(&challenge[..COOKIE]);
    auth.extend_from_slice(&cpk);
    auth.extend_from_slice(&hs);
    let mut accepted: Option<(u64, [u8; 32], [u8; SRV_ACK])> = None;
    for _ in 0..3 {
        sock.send(&auth).await?;
        if let Ok(Ok(n)) = timeout(Duration::from_secs(1), sock.recv(&mut buf)).await {
            if n == 1 + 8 + 32 + SRV_ACK && buf[0] == T_ACCEPT {
                let token = u64::from_le_bytes(buf[1..9].try_into().unwrap());
                let mut spk = [0u8; 32];
                spk.copy_from_slice(&buf[9..41]);
                let mut ack = [0u8; SRV_ACK];
                ack.copy_from_slice(&buf[41..41 + SRV_ACK]);
                accepted = Some((token, spk, ack));
                break;
            }
        }
    }
    let Some((token, spk, ack)) = accepted else {
        return Err(std::io::Error::other(
            "no ACCEPT (a wrong key, or a server built from another udp2nlane version: both ends must be the same build)",
        ));
    };
    let mut ext = [0u8; 66];
    ext[..32].copy_from_slice(&cpk);
    ext[32..64].copy_from_slice(&spk);
    ext[64..].copy_from_slice(&WIRE_VERSION.to_le_bytes());
    let epoch = client_check_ack(
        cfg, &ack, &challenge, &cnonce, &pk, sid, l.idx, n_lanes, &ext,
    )?;
    let Some(shared) = x25519_shared(&csk, &spk) else {
        return Err(std::io::Error::other("bad ephemeral key"));
    };
    let key = lane_key(&shared, token, &challenge, &cpk, &spk);
    if epoch != 0 {
        s.on_epoch(epoch).await;
    }
    l.reconnects.fetch_add(1, Relaxed);
    crate::lane_up_log(l, 3);
    let sock = Arc::new(sock);
    let u = UState::new(token).keyed(key, true);
    if let Some(p) = l.ustate.lock().unwrap().clone() {
        u.inherit(&p);
    }
    let u = Arc::new(u);
    run(
        s.clone(),
        l.clone(),
        u,
        Arc::new(USock {
            sock: sock.clone(),
            peer: None,
        }),
        lport,
        Some(sock),
    )
    .await;
    Ok(())
}

// ------------------------------------------------------------------ server
pub struct ULane {
    u: Arc<UState>,
    s: Arc<Session>,
    l: Arc<Lane>,
    peer: SocketAddr,
}

#[derive(Default)]
struct Table {
    accepted: HashMap<SocketAddr, (Instant, Vec<u8>)>, // the ACCEPT of an authenticated AUTH, for 25 s (> two cookie slots): a retransmitted AUTH gets the same answer and creates nothing new
    lanes: HashMap<u64, Arc<ULane>>,
}

/// the server's UDP lane port: handshakes, then data datagrams routed by lane token
pub async fn serve(
    sock: Arc<UdpSocket>,
    cfg: Cfg,
    sessions: Arc<tokio::sync::Mutex<HashMap<[u8; 8], Arc<Session>>>>,
    relay: Option<Arc<Relay>>,
    fwd: SocketAddr,
) {
    let Some(sk) = cfg.ident.clone() else {
        return;
    };
    crate::metrics::LISTEN_UDP_FDS
        .lock()
        .unwrap()
        .push(sock.as_raw_fd());
    let table: Arc<Mutex<Table>> = Arc::new(Mutex::new(Table::default()));
    let mut secret = [0u8; 32]; // the cookie key of this process: a HELLO allocates nothing
    getrandom::getrandom(&mut secret).unwrap();
    let limit: Mutex<HashMap<std::net::IpAddr, (Instant, u32)>> = Mutex::new(HashMap::new());
    let mut rb = RecvBatch::with_gro(
        BATCH,
        if cfg.lane_gro {
            Some(sock.as_raw_fd())
        } else {
            None
        },
    );
    let mut resets: HashMap<SocketAddr, Instant> = HashMap::new();
    let mut cache: Option<(u64, Arc<ULane>)> = None; // the lane of the last data datagram: most datagrams of a batch belong to one lane, so they skip the table lock
    loop {
        let cnt = match read_batch(&sock, &mut rb).await {
            Ok(n) => n,
            Err(_) => continue,
        };
        let mut clk = crate::Clk::default(); // one clock read for the batch's data datagrams
        for i in 0..cnt {
            let Some(from) = rb.addr(i) else { continue }; // step 2: IPv4 lanes only
            for buf in rb.segs(i) {
                let n = buf.len();
                if n == 0 {
                    continue;
                }
                if buf[0] != T_DATA {
                    clk.stale(); // the control datagrams may wait (sends, accepts): the next data datagram reads the clock again
                }
                match buf[0] {
                    T_DATA if n >= DHDR => {
                        let token = u64::from_le_bytes(buf[1..9].try_into().unwrap());
                        if !matches!(&cache, Some((t, _)) if *t == token) {
                            cache = table
                                .lock()
                                .unwrap()
                                .lanes
                                .get(&token)
                                .cloned()
                                .map(|ul| (token, ul));
                        }
                        if let Some((_, ul)) = &cache {
                            if ul.peer == from && !on_data(&ul.s, &ul.l, &ul.u, buf, &mut clk).await
                            {
                                continue;
                            }
                        } else {
                            // an unknown token (this server restarted, or the lane was replaced): tell the client to re-dial, at most every 100 ms per source
                            if resets.len() > 4096 {
                                resets.retain(|_, t| t.elapsed() < Duration::from_millis(100));
                            }
                            if resets
                                .get(&from)
                                .map(|t| t.elapsed() >= Duration::from_millis(100))
                                .unwrap_or(true)
                            {
                                resets.insert(from, Instant::now());
                                let mut r = [0u8; 9];
                                r[0] = T_RESET;
                                r[1..].copy_from_slice(&token.to_le_bytes());
                                let _ = sock.send_to(&r, from).await;
                                clk.stale();
                            }
                        }
                    }
                    T_HELLO if n >= 40 => {
                        if !accept_allowed(&limit, from.ip()) {
                            continue;
                        }
                        if hello_version(&buf[..n]) != WIRE_VERSION {
                            // another build: say so (7 bytes, never more than the HELLO), count it, log it at most every 10 s
                            crate::WIRE_MISMATCH.fetch_add(1, Relaxed);
                            let _ = sock.send_to(&refuse_msg(), from).await;
                            let t = mono_ns();
                            if t - LAST_WIRE_LOG.load(Relaxed) > 10_000_000_000 {
                                LAST_WIRE_LOG.store(t, Relaxed);
                                eprintln!(
                                    "udp2nlane: a UDP lane HELLO from {from} names wire version {}, this server speaks {WIRE_VERSION}: the client is another udp2nlane build; both ends must be the same build",
                                    hello_version(&buf[..n])
                                );
                            }
                            continue;
                        }
                        crate::HELLOS.fetch_add(1, Relaxed);
                        // stateless: the challenge IS the cookie (HMAC of the source address and the 10 s slot), recomputed when the AUTH comes back
                        let challenge = cookie_challenge(&secret, &from, slot_now());
                        let mut r = [0u8; 1 + CH_LEN];
                        r[0] = T_CHAL;
                        r[1..5].copy_from_slice(MAGIC4);
                        r[5..].copy_from_slice(&challenge);
                        let _ = sock.send_to(&r, from).await;
                    }
                    T_AUTH if n == 1 + COOKIE + 32 + CLI_HS => {
                        // the cookie first: cheap, and nothing else (no signature, no table, no allocation) happens for a datagram that does not carry one we issued
                        let Some(challenge) =
                            cookie_ok(&secret, &from, slot_now(), &buf[1..1 + COOKIE])
                        else {
                            crate::BAD_COOKIE.fetch_add(1, Relaxed);
                            continue;
                        };
                        let again = {
                            let t = table.lock().unwrap();
                            t.accepted
                                .get(&from)
                                .filter(|(at, _)| at.elapsed() < Duration::from_secs(25))
                                .map(|(_, a)| a.clone())
                        };
                        if let Some(acc) = again {
                            let _ = sock.send_to(&acc, from).await; // the client did not get the first ACCEPT (or this is a replay inside the slot: it gets the same answer, nothing new is created)
                            continue;
                        }
                        let mut cpk = [0u8; 32];
                        cpk.copy_from_slice(&buf[1 + COOKIE..1 + COOKIE + 32]);
                        let mut hs = [0u8; CLI_HS];
                        hs.copy_from_slice(&buf[1 + COOKIE + 32..n]);
                        let Some(a) = auth_session(
                            &cfg,
                            &sessions,
                            &relay,
                            fwd,
                            &hs,
                            &challenge,
                            &from.to_string(),
                            &wire_ext(&cpk),
                        )
                        .await
                        else {
                            continue;
                        };
                        let mut ssk = [0u8; 32];
                        getrandom::getrandom(&mut ssk).unwrap();
                        let spk = x25519_pub(&ssk);
                        let Some(shared) = x25519_shared(&ssk, &cpk) else {
                            continue;
                        };
                        let mut token_b = [0u8; 8];
                        getrandom::getrandom(&mut token_b).unwrap();
                        let token = u64::from_le_bytes(token_b);
                        let key = lane_key(&shared, token, &challenge, &cpk, &spk);
                        let mut ext = [0u8; 66];
                        ext[..32].copy_from_slice(&cpk);
                        ext[32..64].copy_from_slice(&spk);
                        ext[64..].copy_from_slice(&WIRE_VERSION.to_le_bytes());
                        let mut acc = Vec::with_capacity(1 + 8 + 32 + SRV_ACK);
                        acc.push(T_ACCEPT);
                        acc.extend_from_slice(&token.to_le_bytes());
                        acc.extend_from_slice(&spk);
                        acc.extend_from_slice(&server_ack(&sk, &a, &challenge, &ext));
                        let (s, l) = (a.s.clone(), a.s.lanes[a.idx].clone());
                        let u = UState::new(token).keyed(key, false);
                        if let Some(p) = l.ustate.lock().unwrap().clone() {
                            u.inherit(&p);
                        }
                        let u = Arc::new(u);
                        let ul = Arc::new(ULane {
                            u: u.clone(),
                            s: s.clone(),
                            l: l.clone(),
                            peer: from,
                        });
                        {
                            let mut t = table.lock().unwrap();
                            if t.accepted.len() > 4096 {
                                t.accepted
                                    .retain(|_, (at, _)| at.elapsed() < Duration::from_secs(25));
                            }
                            if t.accepted.len() <= 8192 {
                                t.accepted.insert(from, (Instant::now(), acc.clone()));
                            }
                            // a re-dial of the same lane replaces the old connection
                            t.lanes
                                .retain(|_, o| !(Arc::ptr_eq(&o.s, &s) && o.l.idx == l.idx));
                            t.lanes.insert(token, ul);
                        }
                        let _ = sock.send_to(&acc, from).await;
                        l.reconnects.fetch_add(1, Relaxed);
                        let (table2, sock2) = (table.clone(), sock.clone());
                        tokio::spawn(async move {
                            let port = sock2.local_addr().map(|a| a.port() as u64).unwrap_or(0);
                            run(
                                s,
                                l,
                                u,
                                Arc::new(USock {
                                    sock: sock2,
                                    peer: Some(from),
                                }),
                                port,
                                None,
                            )
                            .await;
                            table2.lock().unwrap().lanes.remove(&token);
                        });
                    }
                    _ => {}
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// tests that read or set the process-wide repair switches (TAIL_REPAIR, SLID_REPAIR) hold this, so one that flips them cannot change another's
    /// expected values while the tests run in parallel (pto_due_arithmetic failed 2 of 15 full runs before)
    fn repair_flags() -> std::sync::MutexGuard<'static, ()> {
        static FLAGS: std::sync::Mutex<()> = std::sync::Mutex::new(());
        FLAGS.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn win_of(first: &[u64]) -> Win {
        let mut w: Win = [0; WINW];
        w[..first.len()].copy_from_slice(first);
        w
    }

    fn store(u: &UState, items: &[(u32, u8)]) {
        let mut g = u.inflight.lock().unwrap();
        for &(pn, tag) in items {
            g.ents.push_back(Ent {
                pn,
                n: 1,
                sent_ns: pn as i64 * 1000,
            });
            g.frames.push_back(vec![tag]);
        }
        u.inflight_n.store(g.ents.len() as u32, Relaxed);
    }

    #[test]
    fn judge_one_rules() {
        assert_eq!(judge_one(0, true, 0, 0, 1_000_000), Some(Verdict::Acked));
        // not in the window: 3 behind = lost (packet threshold), 2 behind = in doubt
        assert_eq!(judge_one(3, false, 0, 0, i64::MAX), Some(Verdict::Lost));
        assert_eq!(judge_one(2, false, 0, 0, i64::MAX), Some(Verdict::Keep));
        // time threshold: sent long enough before the newest acked datagram
        assert_eq!(
            judge_one(2, false, 1000, 50_000_000, 28_000_000),
            Some(Verdict::Lost)
        );
        assert_eq!(
            judge_one(2, false, 40_000_000, 50_000_000, 28_000_000),
            Some(Verdict::Keep)
        );
        // newer than the largest acked: not judgeable
        assert_eq!(judge_one(0u32.wrapping_sub(1), true, 0, 0, 0), None);
        // one inside the window is still judged, WINBITS (1024) behind slid out of the window without ever being acked
        assert_eq!(
            judge_one(WINBITS - 1, false, 0, 0, i64::MAX),
            Some(Verdict::Lost)
        );
        assert_eq!(
            judge_one(WINBITS, true, 0, 0, i64::MAX),
            Some(Verdict::Slid)
        );
        assert_eq!(judge_one(5000, false, 0, 0, i64::MAX), Some(Verdict::Slid));
    }

    #[test]
    fn siphash24_reference_vector() {
        // the SipHash paper's test: key 00 01 .. 0f, input 00 01 .. 0e (15 bytes) -> 0xa129ca6149be45e5
        let k0 = u64::from_le_bytes([0, 1, 2, 3, 4, 5, 6, 7]);
        let k1 = u64::from_le_bytes([8, 9, 10, 11, 12, 13, 14, 15]);
        let m: Vec<u8> = (0u8..15).collect();
        assert_eq!(siphash24(k0, k1, &m), 0xa129ca6149be45e5);
        let m0: Vec<u8> = Vec::new();
        assert_eq!(siphash24(k0, k1, &m0), 0x726fdb47dd0e0e31); // the empty input of the same paper
    }

    #[test]
    fn x25519_agreement_and_lane_key() {
        let (mut a, mut b) = ([0u8; 32], [0u8; 32]);
        getrandom::getrandom(&mut a).unwrap();
        getrandom::getrandom(&mut b).unwrap();
        let (pa, pb) = (x25519_pub(&a), x25519_pub(&b));
        let (s1, s2) = (
            x25519_shared(&a, &pb).unwrap(),
            x25519_shared(&b, &pa).unwrap(),
        );
        assert_eq!(s1, s2);
        let ch = [7u8; 32];
        assert_eq!(
            lane_key(&s1, 5, &ch, &pa, &pb),
            lane_key(&s2, 5, &ch, &pa, &pb)
        );
        assert_ne!(
            lane_key(&s1, 5, &ch, &pa, &pb),
            lane_key(&s1, 6, &ch, &pa, &pb),
            "the token is part of the key"
        );
        assert_ne!(
            lane_key(&s1, 5, &ch, &pa, &pb),
            lane_key(&s1, 5, &[8u8; 32], &pa, &pb),
            "so is the challenge"
        );
        // a low-order point gives an all-zero secret: refused
        assert!(x25519_shared(&a, &[0u8; 32]).is_none());
    }

    #[test]
    fn cookie_is_bound_to_address_and_slot() {
        let secret = [3u8; 32];
        let a: SocketAddr = "198.18.100.1:4000".parse().unwrap();
        let b: SocketAddr = "198.18.100.1:4001".parse().unwrap();
        let c: SocketAddr = "198.18.100.2:4000".parse().unwrap();
        let x = cookie_challenge(&secret, &a, 100);
        assert_eq!(
            x,
            cookie_challenge(&secret, &a, 100),
            "deterministic: recomputed at AUTH, nothing stored at HELLO"
        );
        assert_ne!(x, cookie_challenge(&secret, &b, 100), "port");
        assert_ne!(x, cookie_challenge(&secret, &c, 100), "address");
        assert_ne!(x, cookie_challenge(&secret, &a, 101), "slot");
        assert_ne!(x, cookie_challenge(&[4u8; 32], &a, 100), "secret");
    }

    #[test]
    fn tag_detects_forgery_and_reflection() {
        let key = (0x0123456789abcdefu64, 0xfedcba9876543210u64);
        let cli = UState::new(9).keyed(key, true);
        let srv = UState::new(9).keyed(key, false);
        let mut d = Vec::new();
        header(&mut d, 9, 77, 1);
        d.extend_from_slice(&[5u8; ACKB]);
        let hl = d.len();
        cli.seal(&mut d, 0);
        // the server verifies with the client's direction (1 - its own tx_dir = 0)
        assert!(ct_eq(&srv.tag(1 - srv.tx_dir, &d[..hl]), &d[hl..hl + TAGL]));
        // a flipped header byte, a flipped ack byte, the wrong key: not accepted
        for pos in [3usize, 10, 13, 20] {
            let mut f = d.clone();
            f[pos] ^= 1;
            assert!(
                !ct_eq(&srv.tag(1 - srv.tx_dir, &f[..hl]), &f[hl..hl + TAGL]),
                "byte {} is covered",
                pos
            );
        }
        let other = UState::new(9).keyed((1, 2), false);
        assert!(!ct_eq(
            &other.tag(1 - other.tx_dir, &d[..hl]),
            &d[hl..hl + TAGL]
        ));
        // reflection: the client's own datagram sent back to the client does not verify (the direction is part of the tag)
        assert!(!ct_eq(
            &cli.tag(1 - cli.tx_dir, &d[..hl]),
            &d[hl..hl + TAGL]
        ));
    }

    #[test]
    fn a_gap_is_acknowledged_at_once() {
        let u = UState::new(1);
        let t = 1_000_000_000i64;
        u.rx_note(1, true, t);
        assert!(
            !u.ack_state(t).0,
            "one datagram: wait for the count or the 2 ms timer"
        );
        u.rx_note(2, true, t);
        assert!(!u.ack_state(t).0);
        u.rx_note(5, true, t); // pn 3 and 4 are missing: a hole
        assert!(u.ack_state(t).0, "a gap: due now");
        assert!(u.take_ack(t).is_some());
        assert!(!u.ack_state(t).0, "taken");
        u.rx_note(6, true, t); // the next 3 eliciting datagrams after a hole each ask for an ack, so the sender sees pn+3 acknowledged soon
        assert!(u.ack_state(t).0);
        let _ = u.take_ack(t);
        u.rx_note(7, true, t);
        assert!(u.ack_state(t).0);
        let _ = u.take_ack(t);
        u.rx_note(8, true, t);
        assert!(u.ack_state(t).0);
        let _ = u.take_ack(t);
        u.rx_note(9, true, t);
        assert!(!u.ack_state(t).0, "back to the 8-datagram / 2 ms rule");
        assert!(u.ack_state(t + 2_100_000).0, "the 2 ms timer");
    }

    #[test]
    fn counters_carry_over_to_the_next_connection() {
        let a = UState::new(1);
        a.lost.store(7, Relaxed);
        a.retx_frames.store(5, Relaxed);
        a.ack_jump[2].store(3, Relaxed);
        // the per-rule counters and the ack gap histograms are monotonic across a re-dial too (a reset would read as a negative delta)
        a.jdg_dg[R_PKT as usize].store(11, Relaxed);
        a.jdg_fr[R_SLID as usize].store(12, Relaxed);
        a.retx_rule[R_PROBE_RUN as usize].store(13, Relaxed);
        a.spur_rule[R_TIME as usize].store(14, Relaxed);
        a.ackgap_rx[4].store(15, Relaxed);
        a.ackgap_tx[8].store(16, Relaxed);
        let b = UState::new(2);
        b.inherit(&a);
        assert_eq!(
            (
                b.lost.load(Relaxed),
                b.retx_frames.load(Relaxed),
                b.ack_jump[2].load(Relaxed)
            ),
            (7, 5, 3)
        );
        assert_eq!(
            (
                b.jdg_dg[0].load(Relaxed),
                b.jdg_fr[4].load(Relaxed),
                b.retx_rule[3].load(Relaxed),
                b.spur_rule[1].load(Relaxed),
                b.ackgap_rx[4].load(Relaxed),
                b.ackgap_tx[8].load(Relaxed)
            ),
            (11, 12, 13, 14, 15, 16)
        );
    }

    #[test]
    fn a_probe_judges_two_datagrams_first_and_the_run_only_after_a_silent_evidence_interval() {
        // cnt = probes since the last advancing ack
        assert_eq!(probe_limit(true, 0, 512), 2);
        assert_eq!(probe_limit(true, 1, 512), 512);
        assert_eq!(probe_limit(true, 5, 512), 512);
        assert_eq!(
            probe_limit(true, 1, 2),
            2,
            "-lane-probe-run 2: the pre-tail-repair probe"
        );
        assert_eq!(probe_limit(true, 1, 0), 2, "at least the two oldest");
        assert_eq!(
            probe_limit(false, 3, 512),
            2,
            "no tail repair: two per probe, always"
        );
        // srtt 22 ms: base 49 ms; the evidence interval is 22 x 9/8 + 5 = 29.75 ms, then the old back-off
        let (srtt, base) = (22_000_000i64, 49_000_000i64);
        assert_eq!(probe_wait(1, srtt, base), 29_750_000);
        assert_eq!(probe_wait(2, srtt, base), 98_000_000);
        assert_eq!(probe_wait(3, srtt, base), 196_000_000);
        assert_eq!(probe_wait(9, srtt, base), 49_000_000 << 4);
        assert_eq!(probe_wait(1, 0, 100_000_000), 10_000_000, "at least 10 ms");
    }

    #[test]
    fn the_ack_gap_counts_only_while_datagrams_are_outstanding_and_from_the_first_one_sent() {
        let ms = 1_000_000i64;
        // nothing outstanding: no gap, whatever the time since the last ack
        assert_eq!(ack_gap_ns(5000 * ms, 100 * ms, 0, 0), None);
        // outstanding, the first sent right after the last ack: the whole time since it
        assert_eq!(ack_gap_ns(160 * ms, 100 * ms, 101 * ms, 3), Some(59 * ms));
        // an idle lane that sent its first datagram long after the last ack: counted from that datagram
        assert_eq!(ack_gap_ns(5030 * ms, 100 * ms, 5000 * ms, 1), Some(30 * ms));
    }

    #[test]
    fn a_lane_idle_past_the_no_ack_limit_is_not_dead_on_its_first_send() {
        let ms = 1_000_000i64;
        // (a) idle 10 s after its last ack, one datagram sent 1 ms ago: not dead
        assert!(!dead_no_ack(10_100 * ms, 100 * ms, 10_099 * ms, 1));
        // (b) a datagram sent 2.1 s ago with no ack since: dead
        assert!(dead_no_ack(12_200 * ms, 100 * ms, 10_100 * ms, 1));
        // (b') sent right after the last ack and nothing acknowledged for 2.1 s: dead
        assert!(dead_no_ack(2_200 * ms, 100 * ms, 100 * ms, 4));
        // exactly at the limit: not yet
        assert!(!dead_no_ack(2_100 * ms, 100 * ms, 100 * ms, 1));
        // (c) nothing outstanding: never dead, however old the last ack
        assert!(!dead_no_ack(60_000 * ms, 100 * ms, 0, 0));
        assert!(!dead_no_ack(60_000 * ms, 100 * ms, 200 * ms, 0));
    }

    #[test]
    fn the_pacer_spaces_runs_at_its_rate_and_never_holds_urgent_runs() {
        let ms = 1_000_000i64;
        // 100 Mbit cap: 1.25 x 12.5 MB/s; off without the cap rule or without a cap
        assert_eq!(pace_rate(100_000, true), 15_625_000.0);
        assert_eq!(pace_rate(100_000, false), 0.0);
        assert_eq!(pace_rate(0, true), 0.0);
        let rate = pace_rate(100_000, true);
        let run = 8 * 1450; // 11600 B: 742.4 us at 15.625 MB/s
        let mut p = Pace::default();
        let t0 = 1_000 * ms;
        // an idle pacer lets the first run go at once, and does not save up: the next waits one run's time
        assert_eq!(p.wait_ns(t0, false), 0);
        p.charge(t0, run, rate);
        assert_eq!(p.wait_ns(t0, false), 742_400);
        assert_eq!(
            p.wait_ns(t0 + 700_000, false),
            0,
            "under the 50 us slack: go, the debt carries"
        );
        p.charge(t0 + 700_000, run, rate);
        assert_eq!(
            p.next_ns,
            t0 + 2 * 742_400,
            "spaced from the previous run's slot, not from now"
        );
        // long idle: no credit; one run, then the spacing again
        let t1 = t0 + 1_000 * ms;
        assert_eq!(p.wait_ns(t1, false), 0);
        p.charge(t1, run, rate);
        assert_eq!(p.wait_ns(t1, false), 742_400);
        // urgent runs (a fast-path frame, an ack, a keepalive) never wait, and are charged
        assert_eq!(p.wait_ns(t1, true), 0);
        p.charge(t1, 120, rate);
        assert_eq!(p.wait_ns(t1, false), 742_400 + 7_680);
        // no rate: charging changes nothing
        let mut q = Pace::default();
        q.charge(t0, run, 0.0);
        assert_eq!(q.wait_ns(t0, false), 0);
        // run lengths: at most N; one fewer when an ack may need its own datagram; one for a fast frame that jumps the pacer; 32 unpaced
        assert_eq!(pace_run_limit(8, true, false, false), 8);
        assert_eq!(pace_run_limit(8, true, true, false), 7);
        assert_eq!(pace_run_limit(8, true, false, true), 1);
        assert_eq!(pace_run_limit(1, true, true, false), 1);
        assert_eq!(pace_run_limit(8, false, true, false), BATCH);
        // the fast-path flag of a frame
        let mut f = vec![0u8; 20];
        assert!(!is_fast(&f));
        f[0] = 0x80;
        assert!(is_fast(&f));
    }

    /// datagrams the sink received, as runs: a gap longer than `gap_ns` starts a new run
    fn runs_of(ts: &[i64], gap_ns: i64) -> Vec<usize> {
        let mut runs = vec![];
        let mut n = 0;
        for (i, t) in ts.iter().enumerate() {
            if i > 0 && t - ts[i - 1] > gap_ns {
                runs.push(n);
                n = 0;
            }
            n += 1;
        }
        if n > 0 {
            runs.push(n);
        }
        runs
    }

    /// one datagram from a socket with SO_TIMESTAMPNS on: the kernel's receive time (ns), so a reader scheduled late does not merge runs
    fn recv_stamped(fd: i32) -> Option<i64> {
        let mut data = [0u8; 2048];
        let mut ctrl = [0u64; 16];
        let mut iov = libc::iovec {
            iov_base: data.as_mut_ptr() as *mut libc::c_void,
            iov_len: data.len(),
        };
        let mut msg: libc::msghdr = unsafe { std::mem::zeroed() };
        msg.msg_iov = &mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = ctrl.as_mut_ptr() as *mut libc::c_void;
        msg.msg_controllen = std::mem::size_of_val(&ctrl) as _;
        if unsafe { libc::recvmsg(fd, &mut msg, 0) } < 0 {
            return None;
        }
        let mut c = unsafe { libc::CMSG_FIRSTHDR(&msg) };
        while !c.is_null() {
            unsafe {
                if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_TIMESTAMPNS {
                    let t = std::ptr::read_unaligned(libc::CMSG_DATA(c) as *const libc::timespec);
                    return Some(t.tv_sec as i64 * 1_000_000_000 + t.tv_nsec as i64);
                }
                c = libc::CMSG_NXTHDR(&msg, c);
            }
        }
        None
    }

    /// a lane writer on loopback with a 64-frame backlog; the sink is a blocking socket on its own thread, with the kernel's receive timestamps
    async fn writer_runs(cap_on: bool, lane_pace: bool) -> (Vec<usize>, Duration, u32) {
        let sink = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        sink.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        crate::setsockopt_int(sink.as_raw_fd(), libc::SOL_SOCKET, libc::SO_TIMESTAMPNS, 1);
        let sink_addr = sink.local_addr().unwrap();
        let rx = std::thread::spawn(move || {
            let mut ts = Vec::new();
            while ts.len() < 64 {
                match recv_stamped(sink.as_raw_fd()) {
                    Some(t) => ts.push(t),
                    None => break,
                }
            }
            ts
        });
        let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        sock.connect(sink_addr).await.unwrap();
        let sock = Arc::new(sock);
        let pace = if lane_pace { "1" } else { "0" };
        let s = Session::new(
            &parse(&["-lane-cap", "0", "-lane-pace", pace].map(String::from)),
            1,
            sock.clone(),
            true,
        ); // no cap loop: the test sets the cap
        s.cap_on.store(cap_on, Relaxed);
        let l = s.lanes[0].clone();
        l.cap_kbit.store(100_000, Relaxed); // 100 Mbit: runs of 8 x 1322 B at 15.6 MB/s, 0.68 ms apart
        let u = Arc::new(UState::new(1));
        l.qlen.store(64, Relaxed);
        for _ in 0..64 {
            l.ntx.send(vec![0u8; 1300]).unwrap();
        }
        let tx = Arc::new(USock { sock, peer: None });
        let w = tokio::spawn(writer(s.clone(), l.clone(), u.clone(), tx));
        let ts = tokio::task::spawn_blocking(move || rx.join().unwrap())
            .await
            .unwrap();
        w.abort();
        assert_eq!(ts.len(), 64, "every datagram arrived");
        let span = Duration::from_nanos((ts[63] - ts[0]).max(0) as u64);
        (runs_of(&ts, 200_000), span, u.pace_run_max.load(Relaxed))
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_writer_sends_a_backlog_as_spaced_runs_of_8_or_fewer() {
        // paced: 64 datagrams leave as runs of at most 8 with gaps (about 0.68 ms each at 1.25 x 100 Mbit), not as trains of 32
        let (runs, span, gauge) = writer_runs(true, true).await;
        eprintln!("paced: runs {runs:?}, span {span:?}, gauge {gauge}");
        assert!(runs.iter().all(|&n| n <= 8), "runs of 8 or fewer: {runs:?}");
        assert!(runs.len() >= 8, "at least 8 runs with gaps: {runs:?}");
        assert!(
            span >= Duration::from_millis(4),
            "7 gaps of about 0.68 ms: {span:?}"
        );
        assert!(gauge <= 8, "the run gauge: {gauge}");
        // the same backlog without the cap rule (no rate to pace at): trains of 32, as before pacing
        let (runs, _, gauge) = writer_runs(false, true).await;
        eprintln!("unpaced: runs {runs:?}, gauge {gauge}");
        assert!(runs.iter().any(|&n| n > 8), "unpaced trains: {runs:?}");
        assert_eq!(gauge, 32);
        // the default, -lane-pace 0, with the cap rule on: trains of 32 too, and the pacer never waits
        let (runs, _, gauge) = writer_runs(true, false).await;
        eprintln!("default: runs {runs:?}, gauge {gauge}");
        assert!(
            runs.iter().any(|&n| n > 8),
            "the default writer is unpaced: {runs:?}"
        );
        assert_eq!(gauge, 32);
    }

    #[tokio::test]
    async fn the_writer_keeps_a_lane_that_was_idle_past_the_no_ack_limit_when_it_sends_again() {
        // the real send loop: a lane fully acknowledged 10 s ago sends one frame, then wakes again before any ack can return; it must stay up
        let sink = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        sock.connect(sink.local_addr().unwrap()).await.unwrap();
        let sock = Arc::new(sock);
        let s = Session::new(&parse(&[]), 1, sock.clone(), true);
        let l = s.lanes[0].clone();
        let u = Arc::new(UState::new(1));
        let ms = 1_000_000i64;
        u.last_ack_ns.store(mono_ns() - 10_000 * ms, Relaxed);
        let tx = Arc::new(USock { sock, peer: None });
        let w = tokio::spawn(writer(s.clone(), l.clone(), u.clone(), tx));
        let pause = || tokio::time::sleep(Duration::from_millis(50));
        l.ntx.send(vec![7u8; 100]).unwrap();
        pause().await;
        assert_eq!(u.eliciting_out.load(Relaxed), 1, "the frame went out");
        l.ntx.send(vec![8u8; 100]).unwrap(); // the next wake, no ack yet
        pause().await;
        assert!(
            !w.is_finished(),
            "an idle lane is not dead on its first send"
        );
        assert_eq!(u.eliciting_out.load(Relaxed), 2);
        // the rule still holds: the first unacknowledged datagram 2.1 s old ends the writer
        u.first_out_ns.store(mono_ns() - 2_100 * ms, Relaxed);
        l.ntx.send(vec![9u8; 100]).unwrap();
        pause().await;
        assert!(
            w.is_finished(),
            "no ack for 2.1 s after the first send: dead"
        );
    }

    #[test]
    fn pto_due_arithmetic() {
        let _flags = repair_flags();
        let u = UState::new(1);
        assert_eq!(u.pto_due(0), None);
        store(&u, &[(1, 1)]); // sent_ns = 1000
                              // no rtt sample: 100 ms
        assert_eq!(u.pto_due(0), Some(1000 + 100_000_000));
        u.srtt_us.store(10_000, Relaxed); // 10 ms -> 2 x 10 + 5 = 25 ms
        assert_eq!(u.pto_due(0), Some(1000 + 25_000_000));
        u.pto_count.store(2, Relaxed); // backed off x4
        assert_eq!(u.pto_due(0), Some(1000 + 100_000_000));
        u.pto_count.store(9, Relaxed); // capped at x16
        assert_eq!(u.pto_due(0), Some(1000 + 400_000_000));
        assert_eq!(u.pto_due(1000 + 400_000_000), Some(0));
    }

    #[test]
    fn window_shift_and_bits() {
        let mut w: Win = [0; WINW];
        win_set(&mut w, 0);
        win_set(&mut w, 63);
        win_set(&mut w, 64);
        win_set(&mut w, 1023);
        assert!(
            win_bit(&w, 0)
                && win_bit(&w, 63)
                && win_bit(&w, 64)
                && win_bit(&w, 1023)
                && !win_bit(&w, 1)
                && !win_bit(&w, 1024)
        );
        win_shift(&mut w, 1); // bit 1023 falls out, the rest move one older
        assert!(
            win_bit(&w, 1)
                && win_bit(&w, 64)
                && win_bit(&w, 65)
                && !win_bit(&w, 0)
                && !win_bit(&w, 1023)
        );
        win_shift(&mut w, 70);
        assert!(
            win_bit(&w, 71)
                && win_bit(&w, 134)
                && win_bit(&w, 135)
                && !win_bit(&w, 72)
                && !win_bit(&w, 1023)
        );
        let mut v: Win = [0; WINW];
        win_set(&mut v, 10);
        win_shift(&mut v, 900);
        assert!(win_bit(&v, 910) && !win_bit(&v, 10));
        win_shift(&mut v, 200); // 1110 is out of the window
        assert_eq!(v, [0; WINW]);
        // across word boundaries high in the window
        let mut h: Win = [0; WINW];
        win_set(&mut h, 600);
        win_shift(&mut h, 300);
        assert!(win_bit(&h, 900) && !win_bit(&h, 600));
        win_shift(&mut h, 123);
        assert!(win_bit(&h, 1023));
        win_shift(&mut h, 1);
        assert_eq!(h, [0; WINW]);
        let mut x: Win = [u64::MAX; WINW];
        win_shift(&mut x, WINBITS);
        assert_eq!(x, [0; WINW]);
    }

    #[test]
    fn judge_one_pn_wrap() {
        // largest = 1 after the counter wrapped; pn = u32::MAX is 2 behind, pn = u32::MAX - 6 is 8 behind
        assert_eq!(1u32.wrapping_sub(u32::MAX), 2);
        assert_eq!(
            judge_one(1u32.wrapping_sub(u32::MAX), true, 0, 0, i64::MAX),
            Some(Verdict::Acked)
        );
        assert_eq!(
            judge_one(1u32.wrapping_sub(u32::MAX - 6), false, 0, 0, i64::MAX),
            Some(Verdict::Lost)
        ); // 8 behind, inside the window, bit clear
           // an entry sent after the largest acked pn (also across the wrap) is not judged
        assert_eq!(
            judge_one(u32::MAX.wrapping_sub(0).wrapping_sub(1), false, 0, 0, 0),
            None
        );
    }

    #[test]
    fn reorder_adapt_grows_on_spurious_losses_and_decays_when_quiet() {
        crate::REORDER_ADAPT.store(true, Relaxed);
        let u = UState::new(1);
        u.srtt_us.store(40_000, Relaxed); // 40 ms
        u.adapt_reorder(1_000_000_000); // starts the window
                                        // 100 datagrams judged lost, 40 of them turned out to have arrived: above 20 %
        u.judged_dg.store(100, Relaxed);
        u.retx_spurious_judged.store(40, Relaxed);
        u.adapt_reorder(3_000_000_000);
        assert_eq!(u.reorder_extra_ns.load(Relaxed), 10_000_000); // srtt / 4
        assert_eq!(u.pkt_extra.load(Relaxed), 1);
        u.judged_dg.store(200, Relaxed);
        u.retx_spurious_judged.store(80, Relaxed);
        u.adapt_reorder(5_000_000_000);
        assert_eq!(u.reorder_extra_ns.load(Relaxed), 20_000_000);
        assert_eq!(u.pkt_extra.load(Relaxed), 3);
        // three silent windows halve both (the third one acts)
        u.adapt_reorder(7_000_000_000);
        u.adapt_reorder(9_000_000_000);
        assert_eq!(u.pkt_extra.load(Relaxed), 3, "two silent windows hold");
        u.adapt_reorder(11_000_000_000);
        assert_eq!(u.reorder_extra_ns.load(Relaxed), 10_000_000);
        assert_eq!(u.pkt_extra.load(Relaxed), 1);
        // the packet threshold in a sweep: with the allowance, a datagram 3 behind is kept
        u.pkt_extra.store(2, Relaxed);
        assert_eq!(
            judge_one_pkt(3, false, 0, 0, i64::MAX, PKT_THRESHOLD + 2),
            Some(Verdict::Keep)
        );
        assert_eq!(
            judge_one_pkt(5, false, 0, 0, i64::MAX, PKT_THRESHOLD + 2),
            Some(Verdict::Lost)
        );
    }

    #[test]
    fn sweep_frees_acked_keeps_doubtful_returns_lost() {
        let _flags = repair_flags();
        let u = UState::new(1);
        let items: Vec<(u32, u8)> = (10..20).map(|p| (p, p as u8)).collect();
        store(&u, &items);
        // ack of largest 19: everything received except 12 (7 behind) and 17 (2 behind)
        let mut win: Win = [0; WINW];
        for pn in 10..=19u32 {
            if pn != 12 && pn != 17 {
                win_set(&mut win, 19 - pn);
            }
        }
        let (freed, lost) = u.sweep(19, &win, 19_000, 1_000_000_000);
        let mut f: Vec<u8> = freed.iter().map(|v| v[0]).collect();
        f.sort();
        assert_eq!(f, vec![10, 11, 13, 14, 15, 16, 18, 19]);
        assert_eq!(lost.len(), 1);
        assert_eq!(lost[0].0, vec![12u8]);
        assert_eq!(lost[0].1, 12_000);
        // pn 17 stays in doubt, in order
        let g = u.inflight.lock().unwrap();
        assert_eq!(g.ents.iter().map(|e| e.pn).collect::<Vec<_>>(), vec![17]);
        assert_eq!(g.frames.iter().map(|v| v[0]).collect::<Vec<_>>(), vec![17]);
        drop(g);
        assert_eq!(u.inflight_n.load(Relaxed), 1);
        // the next ack (largest 22, 17 still missing, 5 behind) judges it lost
        let (freed, lost) = u.sweep(22, &win_of(&[0b0111]), 22_000, 1_000_000_000);
        assert!(freed.is_empty());
        assert_eq!(lost.len(), 1);
        assert_eq!(lost[0].0, vec![17u8]);
        assert_eq!(u.inflight_n.load(Relaxed), 0);
    }

    #[test]
    fn sweep_across_pn_wrap() {
        let _flags = repair_flags();
        let u = UState::new(1);
        store(&u, &[(u32::MAX - 1, 1), (u32::MAX, 2), (0, 3), (1, 4)]);
        let (freed, lost) = u.sweep(1, &win_of(&[0b1111]), 1_000, 1_000_000_000);
        assert_eq!(freed.len(), 4);
        assert!(lost.is_empty());
        assert_eq!(u.inflight_n.load(Relaxed), 0);
    }

    #[test]
    fn sweep_multi_frame_datagram_and_old_entries() {
        let _flags = repair_flags();
        let u = UState::new(1);
        {
            let mut g = u.inflight.lock().unwrap();
            g.ents.push_back(Ent {
                pn: 0,
                n: 3,
                sent_ns: 0,
            });
            for t in [1u8, 2, 3] {
                g.frames.push_back(vec![t]);
            }
            g.ents.push_back(Ent {
                pn: 1100,
                n: 2,
                sent_ns: 0,
            });
            for t in [4u8, 5] {
                g.frames.push_back(vec![t]);
            }
        }
        // largest 1100 acked: pn 0 is 1100 behind = slid out of the window = freed unjudged (3 frames, counted), pn 300 acked (2 frames)
        let (freed, lost) = u.sweep(1100, &win_of(&[1]), 70_000, 1_000_000_000);
        assert_eq!(
            freed.iter().map(|v| v[0]).collect::<Vec<_>>(),
            vec![1, 2, 3, 4, 5]
        );
        assert!(lost.is_empty());
        assert_eq!(u.slid.load(Relaxed), 3);
        assert_eq!(u.jdg_dg[R_SLID as usize].load(Relaxed), 0);
        // with the tail repair the slid datagram is judged lost by the slid rule (3 frames), unless -lane-slid-repair 0 frees it
        let slid_store = |u: &UState| {
            let mut g = u.inflight.lock().unwrap();
            g.ents.push_back(Ent {
                pn: 0,
                n: 3,
                sent_ns: 0,
            });
            for t in [1u8, 2, 3] {
                g.frames.push_back(vec![t]);
            }
        };
        crate::TAIL_REPAIR.store(true, Relaxed);
        let u2 = UState::new(2);
        slid_store(&u2);
        let (freed, lost) = u2.sweep(1100, &win_of(&[1]), 70_000, 1_000_000_000);
        assert!(freed.is_empty());
        assert_eq!(
            lost.iter().map(|f| (f.0[0], f.2)).collect::<Vec<_>>(),
            vec![(1, R_SLID), (2, R_SLID), (3, R_SLID)]
        );
        assert_eq!(
            (u2.jdg_dg[4].load(Relaxed), u2.jdg_fr[4].load(Relaxed)),
            (1, 3)
        );
        crate::SLID_REPAIR.store(false, Relaxed);
        let u3 = UState::new(3);
        slid_store(&u3);
        let (freed, lost) = u3.sweep(1100, &win_of(&[1]), 70_000, 1_000_000_000);
        crate::SLID_REPAIR.store(true, Relaxed);
        crate::TAIL_REPAIR.store(false, Relaxed);
        assert_eq!((freed.len(), lost.len()), (3, 0));
        assert_eq!(u3.jdg_dg[4].load(Relaxed), 0);
    }

    #[test]
    fn judgements_are_attributed_to_the_packet_and_the_time_threshold() {
        let _flags = repair_flags();
        let u = UState::new(1);
        store(&u, &[(10, 10), (11, 11), (12, 12), (13, 13), (14, 14)]);
        // ack of largest 14 (sent at 14_000 ns): 10 missing, 4 behind: packet threshold; 13 missing, 1 behind, sent 1_000 ns before the largest: time threshold at 500 ns
        let mut win: Win = [0; WINW];
        for pn in [11u32, 12, 14] {
            win_set(&mut win, 14 - pn);
        }
        let (freed, lost) = u.sweep(14, &win, 14_000, 500);
        assert_eq!(freed.len(), 3);
        assert_eq!(
            lost.iter().map(|f| (f.0[0], f.2)).collect::<Vec<_>>(),
            vec![(10, R_PKT), (13, R_TIME)]
        );
        assert_eq!(
            (u.jdg_dg[0].load(Relaxed), u.jdg_dg[1].load(Relaxed)),
            (1, 1)
        );
        assert_eq!(
            (u.jdg_fr[0].load(Relaxed), u.jdg_fr[1].load(Relaxed)),
            (1, 1)
        );
        // both pn show up acked in a later window: spurious, counted by the rule that judged them
        let mut later: Win = [0; WINW];
        for pn in [10u32, 13, 20] {
            win_set(&mut later, 20 - pn);
        }
        {
            let mut lp = u.lostpn.lock().unwrap();
            assert_eq!(
                lp.iter().map(|x| (x.0, x.2)).collect::<Vec<_>>(),
                vec![(10, R_PKT), (13, R_TIME)]
            );
            lp.retain(|&(pn, _, rule)| {
                if win_bit(&later, 20 - pn) {
                    u.spur_rule[rule as usize].fetch_add(1, Relaxed);
                    return false;
                }
                true
            });
        }
        assert_eq!(
            (u.spur_rule[0].load(Relaxed), u.spur_rule[1].load(Relaxed)),
            (1, 1)
        );
    }

    #[test]
    fn pn_order_and_scan_span_across_the_wrap() {
        // serial order: as plain order away from the wrap, and across it
        assert!(pn_after(6, 5) && !pn_after(5, 6) && !pn_after(5, 5));
        assert!(pn_after(0, u32::MAX) && pn_after(3, u32::MAX - 2));
        assert!(!pn_after(u32::MAX, 0) && !pn_after(u32::MAX - 2, 3));
        // the span as before the fix away from the wrap: the first ack (scanned 0), a small step, a jump past the window, nothing 3 behind yet
        assert_eq!(scan_span(5, 0), Some((1, 2)));
        assert_eq!(scan_span(2000, 0), Some((977, 1021)));
        assert_eq!(scan_span(30, 20), Some((21, 7)));
        assert_eq!(scan_span(2, 0), None);
        assert_eq!(scan_span(23, 20), None);
        // across the wrap: scanned u32::MAX - 1, largest 4: judges u32::MAX, 0 and 1
        assert_eq!(scan_span(4, u32::MAX - 1), Some((u32::MAX, 3)));
        // scanned just before the wrap, a jump past the window: the last WINBITS - 3 before largest - 3
        assert_eq!(scan_span(2000, u32::MAX - 10), Some((977, WINBITS - 3)));
        // an old ack across the wrap: nothing to judge
        assert_eq!(scan_span(u32::MAX - 5, 4), None);
    }

    #[test]
    fn rx_note_advances_across_the_wrap() {
        let u = UState::new(1);
        u.rx_note(u32::MAX - 2, true, 1);
        // u32::MAX - 2 -> 1 is 4 ahead, then 0 arrives late (1 behind); u32::MAX - 1 and u32::MAX stay missing
        u.rx_note(1, true, 2);
        u.rx_note(0, true, 3);
        let r = u.rx.lock().unwrap();
        assert_eq!(r.largest, 1);
        assert!(win_bit(&r.win, 0), "1 itself");
        assert!(win_bit(&r.win, 1), "0, late");
        assert!(
            !win_bit(&r.win, 2) && !win_bit(&r.win, 3),
            "u32::MAX and u32::MAX - 1 missing"
        );
        assert!(win_bit(&r.win, 4), "u32::MAX - 2, shifted by 4");
        drop(r);
        // an old pn across the wrap does not move the largest
        u.rx_note(u32::MAX - 1, true, 4);
        let r = u.rx.lock().unwrap();
        assert_eq!(r.largest, 1);
        assert!(win_bit(&r.win, 3), "u32::MAX - 1 is 3 behind 1");
        assert!(!win_bit(&r.win, 2), "u32::MAX still missing");
    }

    #[tokio::test]
    async fn on_ack_advances_across_the_pn_wrap_through_the_real_path() {
        // before the fix every ack after the sender's pn wrapped read as old (largest <= acked_largest) and the lane died by the no-ack rule
        let tx = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        tx.connect("127.0.0.1:9").await.unwrap();
        let _flags = repair_flags(); // no await below
        let s = Session::new(&parse(&[]), 1, Arc::new(tx), true);
        let l = &s.lanes[0];
        let snd = UState::new(1);
        let rcv = UState::new(1);
        let ms = 1_000_000i64;
        let t0 = 1_000 * ms;
        let pns: Vec<u32> = (0..10u32).map(|k| (u32::MAX - 5).wrapping_add(k)).collect(); // u32::MAX - 5 ..= 3
        snd.scanned.store(u32::MAX - 6, Relaxed); // a connection that has run to here: everything before u32::MAX - 5 judged
        let send = |k: usize| {
            let pn = pns[k];
            let at = t0 + k as i64 * ms;
            let mut g = snd.inflight.lock().unwrap();
            g.ents.push_back(Ent {
                pn,
                n: 1,
                sent_ns: at,
            });
            g.frames.push_back(vec![k as u8]);
            snd.inflight_n.store(g.ents.len() as u32, Relaxed);
            snd.sent_ns[pn as usize % RING].store(at, Relaxed);
        };
        let ack = |ks: std::ops::Range<usize>, at: i64| {
            for k in ks {
                rcv.rx_note(pns[k], true, at);
            }
            rcv.take_ack(at).expect("an ack is pending")
        };
        for k in 0..5 {
            send(k);
        }
        // an ack of u32::MAX - 1 (before the wrap)
        let b_old = ack(0..5, t0 + 10 * ms);
        snd.on_ack(&s, l, &b_old, t0 + 10 * ms);
        assert_eq!(snd.acked_largest.load(Relaxed), u32::MAX - 1);
        for k in 5..10 {
            send(k);
        }
        assert_eq!(
            snd.acked.load(Relaxed),
            2,
            "u32::MAX - 5 and u32::MAX - 4: 3 behind"
        );
        // an ack of 3, across the wrap: it advances, frees everything and counts no loss
        let b_new = ack(5..10, t0 + 20 * ms);
        let rx0 = snd.ack_rx.load(Relaxed);
        snd.on_ack(&s, l, &b_new, t0 + 20 * ms);
        assert_eq!(snd.acked_largest.load(Relaxed), 3);
        assert_eq!(snd.ack_rx.load(Relaxed), rx0 + 1);
        assert_eq!(snd.inflight_n.load(Relaxed), 0);
        assert_eq!(snd.lost.load(Relaxed), 0);
        assert_eq!(
            snd.acked.load(Relaxed),
            7,
            "u32::MAX - 5 ..= 0: 3 behind the largest"
        );
        assert_eq!(snd.scanned.load(Relaxed), 0);
        // the old ack again, from before the wrap: ignored
        snd.on_ack(&s, l, &b_old, t0 + 21 * ms);
        assert_eq!(snd.acked_largest.load(Relaxed), 3);
        assert_eq!(snd.ack_rx.load(Relaxed), rx0 + 1);
    }

    #[tokio::test]
    async fn a_wall_clock_step_moves_neither_the_rtt_nor_the_death_judgement() {
        // the lane clock is monotonic: the wall clock set an hour ahead or back while a datagram waits for its ack changes nothing.
        // The same sequence stamped with wall time (the lane clock before 0.1.1-monoclock) would have declared the lane dead or gone negative.
        let tx = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        tx.connect("127.0.0.1:9").await.unwrap();
        let _flags = repair_flags(); // no await below
        let s = Session::new(&parse(&[]), 1, Arc::new(tx), true);
        let l = &s.lanes[0];
        let hour = 3_600_000_000_000i64;
        for step in [hour, -hour] {
            let (snd, rcv) = (UState::new(1), UState::new(1));
            crate::WALL_SKEW_NS.store(0, Relaxed);
            let (t_send, w_send) = (mono_ns(), crate::wall_ns());
            {
                let mut g = snd.inflight.lock().unwrap();
                g.ents.push_back(Ent {
                    pn: 1,
                    n: 1,
                    sent_ns: t_send,
                });
                g.frames.push_back(vec![1]);
                snd.inflight_n.store(1, Relaxed);
                snd.sent_ns[1].store(t_send, Relaxed);
            }
            snd.last_ack_ns.store(t_send, Relaxed);
            snd.first_out_ns.store(t_send, Relaxed);
            snd.eliciting_out.store(1, Relaxed);
            crate::WALL_SKEW_NS.store(step, Relaxed); // the wall clock is set (NTP, a router's first sync after boot)
            std::thread::sleep(Duration::from_millis(3));
            let (t_ack, w_ack) = (mono_ns(), crate::wall_ns());
            crate::WALL_SKEW_NS.store(0, Relaxed);
            // the lane clock saw 3 ms: not dead, not silent, no probe overdue by an hour
            assert!(!dead_no_ack(t_ack, t_send, t_send, 1), "step {step}");
            assert!(t_ack - snd.last_rx_ns.load(Relaxed) < DEAD_SILENCE_NS);
            assert!((3_000_000..1_000_000_000).contains(&(t_ack - t_send)));
            // the old clock: an hour ahead is a lane dead by the no-ack rule; an hour back is a negative interval
            if step > 0 {
                assert!(
                    dead_no_ack(w_ack, w_send, w_send, 1),
                    "wall time would have killed the lane"
                );
            } else {
                assert!(w_ack - w_send < 0, "wall time would have gone back");
            }
            // the real ack path: the RTT sample is the 3 ms, nothing is judged lost
            rcv.rx_note(1, true, t_ack);
            let b = rcv.take_ack(t_ack).expect("an ack is pending");
            snd.on_ack(&s, l, &b, t_ack);
            assert_eq!(snd.inflight_n.load(Relaxed), 0);
            assert_eq!(snd.lost.load(Relaxed), 0);
            let srtt = snd.srtt_us.load(Relaxed) as i64;
            assert!(
                (2_500..1_000_000).contains(&srtt),
                "rtt from the lane clock: {srtt} us (step {step})"
            );
        }
    }

    #[tokio::test]
    async fn on_ack_judges_frees_and_counts_spurious_through_the_real_path() {
        // the real path: a receiver's rx_note/take_ack builds the ack block, the sender's on_ack reads it (sweep, attribution, the lostpn retain, repair)
        let tx = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        tx.connect("127.0.0.1:9").await.unwrap();
        let _flags = repair_flags(); // no await below
        let s = Session::new(&parse(&[]), 1, Arc::new(tx), true);
        let l = &s.lanes[0];
        let snd = UState::new(1);
        let rcv = UState::new(1);
        let ms = 1_000_000i64;
        let send = |pn: u32| {
            // a datagram sent at pn x 10 ms (one byte of frame: shorter than a lane header, so repair() skips it and nothing goes on the wire)
            let mut g = snd.inflight.lock().unwrap();
            g.ents.push_back(Ent {
                pn,
                n: 1,
                sent_ns: pn as i64 * 10 * ms,
            });
            g.frames.push_back(vec![pn as u8]);
            snd.inflight_n.store(g.ents.len() as u32, Relaxed);
            snd.sent_ns[pn as usize % RING].store(pn as i64 * 10 * ms, Relaxed);
        };
        let ack = |pns: &[u32], at: i64| {
            for &pn in pns {
                rcv.rx_note(pn, true, at);
            }
            rcv.take_ack(at).expect("an ack is pending")
        };
        for pn in 1..=5 {
            send(pn);
        }
        // 1 and 4 do not arrive (yet). Ack of largest 5 one ms after it was sent: 1 is 4 behind (packet threshold), 4 is 1 behind but sent 10 ms before the largest (time threshold)
        let b1 = ack(&[2, 3, 5], 51 * ms);
        snd.on_ack(&s, l, &b1, 51 * ms);
        assert_eq!(snd.acked_largest.load(Relaxed), 5);
        assert_eq!(
            snd.inflight_n.load(Relaxed),
            0,
            "2, 3, 5 freed; 1 and 4 judged lost and handed to repair"
        );
        assert_eq!(
            (
                snd.jdg_dg[R_PKT as usize].load(Relaxed),
                snd.jdg_dg[R_TIME as usize].load(Relaxed)
            ),
            (1, 1)
        );
        assert_eq!(
            snd.lostpn
                .lock()
                .unwrap()
                .iter()
                .map(|x| (x.0, x.2))
                .collect::<Vec<_>>(),
            vec![(1, R_PKT), (4, R_TIME)]
        );
        assert_eq!(snd.retx_spurious_judged.load(Relaxed), 0);
        let srtt = snd.srtt_us.load(Relaxed);
        assert!(
            (900..=1100).contains(&srtt),
            "rtt from the largest's send time and the ack delay: {srtt} us"
        );
        // the same ack again tells nothing new: no counter moves
        let rx_before = snd.ack_rx.load(Relaxed);
        snd.on_ack(&s, l, &b1, 52 * ms);
        assert_eq!(snd.ack_rx.load(Relaxed), rx_before);
        // 1 and 4 arrive late, with 6: the next ack shows both originals acked: two spurious, each counted by the rule that judged it, lostpn emptied
        send(6);
        let b2 = ack(&[1, 4, 6], 61 * ms);
        snd.on_ack(&s, l, &b2, 61 * ms);
        assert_eq!(snd.ack_rx.load(Relaxed), rx_before + 1);
        assert_eq!(snd.retx_spurious_judged.load(Relaxed), 2);
        assert_eq!(
            (
                snd.spur_rule[R_PKT as usize].load(Relaxed),
                snd.spur_rule[R_TIME as usize].load(Relaxed)
            ),
            (1, 1)
        );
        assert!(snd.lostpn.lock().unwrap().is_empty());
        assert_eq!(snd.inflight_n.load(Relaxed), 0);
        assert!(
            l.d_bspur.load(Relaxed) > 0,
            "the spurious bytes reach the lane's re-dial share"
        );
    }

    #[test]
    fn the_ack_block_carries_a_pn_a_thousand_back_and_has_the_new_size() {
        assert_eq!(ACKB, 136);
        let u = UState::new(1);
        let t = 1_000_000_000i64;
        u.rx_note(0, true, t);
        u.rx_note(1000, true, t + 1_000_000); // a gap of 999 pn: everything between is missing
        let b = u.take_ack(t + 2_000_000).expect("an ack is pending");
        assert_eq!(b.len(), ACKB);
        assert_eq!(u32::from_le_bytes(b[..4].try_into().unwrap()), 1000);
        let mut w: Win = [0; WINW];
        for k in 0..WINW {
            w[k] = u64::from_le_bytes(b[8 + 8 * k..16 + 8 * k].try_into().unwrap());
        }
        assert!(win_bit(&w, 0), "the largest itself");
        assert!(
            win_bit(&w, 1000),
            "pn 0 is 1000 behind and still in the window"
        );
        assert!(!win_bit(&w, 500) && !win_bit(&w, 999));
        u.rx_note(1030, true, t + 3_000_000); // pn 0 is now 1030 behind: out of the window
        let b = u.take_ack(t + 4_000_000).unwrap();
        let mut w: Win = [0; WINW];
        for k in 0..WINW {
            w[k] = u64::from_le_bytes(b[8 + 8 * k..16 + 8 * k].try_into().unwrap());
        }
        assert!(win_bit(&w, 30) && !win_bit(&w, 1000) && !win_bit(&w, 1023));
    }

    #[test]
    fn the_hello_names_the_wire_version_and_a_mismatch_is_refused_clearly() {
        let h = hello_msg();
        assert_eq!((h.len(), h[0]), (40, T_HELLO));
        assert_eq!(
            hello_version(&h),
            WIRE_VERSION,
            "a HELLO of this build names this build's version"
        );
        // two HELLOs differ in their padding only
        assert_eq!(&h[1..3], &hello_msg()[1..3]);
        assert_ne!(&h[3..], &hello_msg()[3..]);
        // a HELLO of another build (a version bytes pair that is not ours, or random padding from a build before the version) is a mismatch
        let mut other = h.clone();
        other[1..3].copy_from_slice(&(WIRE_VERSION + 1).to_le_bytes());
        assert_ne!(hello_version(&other), WIRE_VERSION);
        // the refusal is 7 bytes, carries the server's version, and only a well-formed one is read as a refusal
        let r = refuse_msg();
        assert_eq!(r.len(), 7);
        assert_eq!(refusal_version(&r), Some(WIRE_VERSION));
        assert_eq!(refusal_version(&r[..6]), None);
        let mut bad_magic = r;
        bad_magic[1] = b'X';
        assert_eq!(refusal_version(&bad_magic), None);
        let mut chal = vec![0u8; 1 + CH_LEN];
        chal[0] = T_CHAL;
        assert_eq!(refusal_version(&chal), None, "a CHAL is not a refusal");
        // the error names both versions and the remedy, and counts
        let before = crate::WIRE_MISMATCH.load(Relaxed);
        let e = refusal_error(WIRE_VERSION + 1).to_string();
        assert!(
            e.contains("wire version mismatch")
                && e.contains("both ends must be the same udp2nlane build"),
            "{e}"
        );
        assert!(
            e.contains(&format!("the server speaks {}", WIRE_VERSION + 1))
                && e.contains(&format!("this client {WIRE_VERSION}")),
            "{e}"
        );
        assert!(
            crate::WIRE_MISMATCH.load(Relaxed) > before,
            "counted (other tests count on the same global)"
        );
        // the signed transcripts bind the version
        let cpk = [7u8; 32];
        let e = wire_ext(&cpk);
        assert_eq!(
            (&e[..32], &e[32..]),
            (&cpk[..], &WIRE_VERSION.to_le_bytes()[..])
        );
        // a refusal is never bigger than a HELLO (no amplification)
        assert!(r.len() < h.len());
    }

    /// a real `serve` on loopback with a fresh identity
    async fn test_server() -> SocketAddr {
        let mut c = parse(&[]);
        let mut seed = [0u8; 32];
        getrandom::getrandom(&mut seed).unwrap();
        c.ident = Some(Arc::new(SigningKey::from_bytes(&seed)));
        let sock = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let at = sock.local_addr().unwrap();
        let sessions = Arc::new(tokio::sync::Mutex::new(HashMap::new()));
        tokio::spawn(serve(
            sock,
            c,
            sessions,
            None,
            "127.0.0.1:9".parse().unwrap(),
        ));
        at
    }

    /// send one HELLO to `to`, return the first answer
    async fn hello_answer(to: SocketAddr, hello: &[u8]) -> Vec<u8> {
        let c = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        c.connect(to).await.unwrap();
        let mut buf = vec![0u8; 2048];
        for _ in 0..20 {
            c.send(hello).await.unwrap();
            if let Ok(Ok(n)) = timeout(Duration::from_millis(200), c.recv(&mut buf)).await {
                return buf[..n].to_vec();
            }
        }
        panic!("no answer to the HELLO");
    }

    #[tokio::test]
    async fn a_server_answers_a_hello_of_its_version_with_a_challenge() {
        let at = test_server().await;
        let r = hello_answer(at, &hello_msg()).await;
        assert_eq!((r.len(), r[0], &r[1..5]), (1 + CH_LEN, T_CHAL, &MAGIC4[..]));
        assert_eq!(refusal_version(&r), None);
        // and the client's own probe goes through
        let mut c = parse(&[]);
        c.connect_udp = at.to_string();
        probe(&c).await.expect("a same-version probe must succeed");
    }

    #[tokio::test]
    async fn a_server_refuses_a_hello_of_another_version_and_never_challenges_it() {
        let at = test_server().await;
        let before = crate::WIRE_MISMATCH.load(Relaxed);
        for v in [WIRE_VERSION + 1, 0, u16::MAX] {
            let mut h = hello_msg();
            h[1..3].copy_from_slice(&v.to_le_bytes());
            let r = hello_answer(at, &h).await;
            assert_eq!(r.len(), 7, "version {v}: a refusal, not a CHAL");
            assert_eq!(refusal_version(&r), Some(WIRE_VERSION), "version {v}");
        }
        // other tests may count too (one global counter): at least our three
        assert!(crate::WIRE_MISMATCH.load(Relaxed) >= before + 3);
        // the server is still fine for a same-version client afterwards
        let r = hello_answer(at, &hello_msg()).await;
        assert_eq!(r[0], T_CHAL);
    }

    #[tokio::test]
    async fn a_client_given_a_refusal_fails_with_the_mismatch_message() {
        // a server of another build: answers every HELLO with a refusal naming its version
        let srv = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let at = srv.local_addr().unwrap();
        let other = WIRE_VERSION + 1;
        tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            let mut r = refuse_msg();
            r[5..7].copy_from_slice(&other.to_le_bytes());
            while let Ok((n, from)) = srv.recv_from(&mut buf).await {
                if n >= 40 && buf[0] == T_HELLO {
                    let _ = srv.send_to(&r, from).await;
                }
            }
        });
        let mut c = parse(&[]);
        c.connect_udp = at.to_string();
        let t0 = Instant::now();
        let e = probe(&c)
            .await
            .expect_err("a refused probe must fail")
            .to_string();
        assert!(
            e.contains("wire version mismatch")
                && e.contains(&format!("the server speaks {other}"))
                && e.contains(&format!("this client {WIRE_VERSION}")),
            "{e}"
        );
        assert!(
            t0.elapsed() < Duration::from_millis(900),
            "fails at the first answer, no retry wait"
        );
    }

    #[test]
    fn ack_gaps_fall_into_the_documented_buckets() {
        let ms = 1_000_000i64;
        let got: Vec<usize> = [0, 1, 2, 4, 9, 19, 29, 49, 99, 199, 200, 5000]
            .iter()
            .map(|&m| gap_bucket(m * ms))
            .collect();
        assert_eq!(got, vec![0, 0, 1, 1, 2, 3, 4, 5, 6, 7, 8, 8]);
    }

    #[test]
    fn a_new_lane_connection_never_judges_the_old_store() {
        let _flags = repair_flags();
        // a re-dial creates a fresh UState (fresh pn space): an ack on it cannot touch what the old connection still holds
        let old = UState::new(1);
        store(&old, &[(5, 1), (6, 2), (7, 3)]);
        let fresh = UState::new(2);
        let (freed, lost) = fresh.sweep(7, &win_of(&[0b111]), 7_000, 1_000_000_000);
        assert!(freed.is_empty() && lost.is_empty());
        assert_eq!(old.inflight_n.load(Relaxed), 3);
        assert_eq!(old.inflight.lock().unwrap().ents.len(), 3);
    }
}
