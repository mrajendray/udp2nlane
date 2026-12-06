//! `-metrics ADDR` (v0.0.28): Prometheus text format over plain HTTP, served by its own task from the sessions' atomics; nothing on the packet path
//! waits for it. Bind it to loopback (127.0.0.1:PORT) unless a scraper on another host needs it. One family per metric, grouped, with HELP/TYPE.
use super::*;
use std::fmt::Write as _;
use std::sync::atomic::Ordering::Relaxed;

/// sessions of a client process (a server reads its session map instead)
pub static CLIENT_SESSIONS: Mutex<Vec<Arc<Session>>> = Mutex::new(Vec::new());
/// the server's UDP lane listen sockets (shared by every UDP lane of every session): socket_drops_total{socket="listen"}
pub static LISTEN_UDP_FDS: Mutex<Vec<i32>> = Mutex::new(Vec::new());
/// D12: 1 when the worker count was chosen by the auto rule (no -threads, no valid TOKIO_WORKER_THREADS)
pub static WORKERS_AUTO: AtomicBool = AtomicBool::new(false);
/// D11: 0 when clock reads are syscalls (a static musl build on a vDSO without DT_HASH), 1 otherwise
pub static VDSO_CLOCK_FAST: AtomicBool = AtomicBool::new(true);
static STARTED: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

type Labeled = (String, Arc<Session>);

fn esc(v: &str) -> String {
    v.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

struct Out {
    s: String,
}

impl Out {
    fn head(&mut self, name: &str, typ: &str, help: &str) {
        let _ = writeln!(self.s, "# HELP {name} {help}\n# TYPE {name} {typ}");
    }
    /// a family with one sample per session
    fn per_session(
        &mut self,
        name: &str,
        typ: &str,
        help: &str,
        ss: &[Labeled],
        f: impl Fn(&Session) -> f64,
    ) {
        self.head(name, typ, help);
        for (l, s) in ss {
            let _ = writeln!(self.s, "{name}{{{l}}} {}", num(f(s)));
        }
    }
    /// a family with one sample per lane of every session (labels: session labels, lane index, local TCP port)
    fn per_lane(
        &mut self,
        name: &str,
        typ: &str,
        help: &str,
        ss: &[Labeled],
        f: impl Fn(&Session, &Lane) -> f64,
    ) {
        self.head(name, typ, help);
        for (l, s) in ss {
            for ln in &s.lanes {
                let _ = writeln!(
                    self.s,
                    "{name}{{{l},lane=\"{}\",port=\"{}\"}} {}",
                    ln.idx,
                    ln.lport.load(Relaxed),
                    num(f(s, ln))
                );
            }
        }
    }
    /// a family with one sample per lane, labelled by the lane index only (0.1.2-obs: no `port` label, so a re-dial creates no series)
    fn per_lane_idx(
        &mut self,
        name: &str,
        typ: &str,
        help: &str,
        ss: &[Labeled],
        f: impl Fn(&Session, &Lane) -> f64,
    ) {
        self.head(name, typ, help);
        for (l, s) in ss {
            for ln in &s.lanes {
                let _ = writeln!(
                    self.s,
                    "{name}{{{l},lane=\"{}\"}} {}",
                    ln.idx,
                    num(f(s, ln))
                );
            }
        }
    }
    /// a histogram from per-bucket counts (bucket i = values below bound i, last = the rest); bounds in seconds; no _sum (the tool does not keep one)
    fn histogram(
        &mut self,
        name: &str,
        help: &str,
        ss: &[Labeled],
        bounds: &[f64],
        counts: impl Fn(&Session) -> Vec<u64>,
    ) {
        self.head(name, "histogram", help);
        for (l, s) in ss {
            let c = counts(s);
            let mut acc = 0u64;
            for (i, b) in bounds.iter().enumerate() {
                acc += c.get(i).copied().unwrap_or(0);
                let _ = writeln!(self.s, "{name}_bucket{{{l},le=\"{b}\"}} {acc}");
            }
            acc += c.get(bounds.len()).copied().unwrap_or(0);
            let _ = writeln!(
                self.s,
                "{name}_bucket{{{l},le=\"+Inf\"}} {acc}\n{name}_count{{{l}}} {acc}"
            );
        }
    }
}

fn num(v: f64) -> String {
    if v == v.trunc() && v.abs() < 1e15 {
        format!("{}", v as i64)
    } else {
        format!("{v}")
    }
}

pub fn render(ss: &[Labeled], relay: Option<&Relay>) -> String {
    let mut o = Out {
        s: String::with_capacity(16 << 10),
    };
    let up = STARTED.get_or_init(Instant::now).elapsed().as_secs_f64();
    o.head("udp2nlane_build_info", "gauge", "version");
    let _ = writeln!(
        o.s,
        "udp2nlane_build_info{{version=\"{}\"}} 1",
        env!("CARGO_PKG_VERSION")
    );
    // CPU of this process (user and system, softirq work charged to it included): per-packet CPU = the delta of this over the delta of delivered_total + wg_in_total, read on any host including the router
    for (name, help, v) in [
        ("udp2nlane_udp_bad_tag_total", "UDP lane datagrams dropped because the header tag did not verify (before any parsing)", crate::BAD_TAG.load(Relaxed)),
        ("udp2nlane_udp_bad_cookie_total", "UDP lane AUTH datagrams dropped because the cookie was not one this server issued (before any signature work)", crate::BAD_COOKIE.load(Relaxed)),
        ("udp2nlane_udp_wire_mismatch_total", "UDP lane wire-version mismatches: a server refusing a HELLO of another build, or a client receiving the refusal", crate::WIRE_MISMATCH.load(Relaxed)),
        ("udp2nlane_udp_hello_total", "UDP lane HELLO datagrams answered with a stateless cookie", crate::HELLOS.load(Relaxed)),
        ("udp2nlane_udp_recvmmsg_calls_total", "recvmmsg calls that returned messages (UDP lane and local UDP sockets)", crate::RX_CALLS.load(Relaxed)),
        ("udp2nlane_udp_recv_messages_total", "messages those recvmmsg calls returned (with UDP_GRO one message holds several datagrams)", crate::RX_MSGS.load(Relaxed)),
        ("udp2nlane_udp_recv_datagrams_total", "datagrams in those messages", crate::RX_SEGS.load(Relaxed)),
        ("udp2nlane_udp_sendmmsg_calls_total", "sendmmsg calls of the UDP lanes", crate::TX_CALLS.load(Relaxed)),
        ("udp2nlane_udp_send_messages_total", "messages in them (a UDP_SEGMENT run is one message)", crate::TX_MSGS.load(Relaxed)),
        ("udp2nlane_udp_send_datagrams_total", "datagrams in them", crate::TX_DGRAMS.load(Relaxed)),
        ("udp2nlane_udp_send_eagain_total", "sendmmsg answered WouldBlock (the writer waits and retries the tail)", crate::TX_EAGAIN.load(Relaxed)),
        ("udp2nlane_udp_send_short_total", "sendmmsg took fewer messages than offered (the writer retries the tail)", crate::TX_SHORT.load(Relaxed)),
        ("udp2nlane_udp_send_err_total", "sendmmsg failed with another error: the rest of the batch was dropped", crate::TX_ERR.load(Relaxed)),
    ] {
        o.head(name, "counter", help);
        let _ = writeln!(o.s, "{} {}", name, v);
    }
    if let Some((u, sy)) = process_cpu() {
        o.head(
            "udp2nlane_process_cpu_seconds_total",
            "counter",
            "CPU time of this process by mode",
        );
        let _ = writeln!(
            o.s,
            "udp2nlane_process_cpu_seconds_total{{mode=\"user\"}} {}",
            num(u)
        );
        let _ = writeln!(
            o.s,
            "udp2nlane_process_cpu_seconds_total{{mode=\"system\"}} {}",
            num(sy)
        );
    }
    if let Ok(h) = tokio::runtime::Handle::try_current() {
        let m = h.metrics();
        o.head("udp2nlane_workers", "gauge", "tokio worker threads");
        let _ = writeln!(o.s, "udp2nlane_workers {}", m.num_workers());
        o.head(
            "udp2nlane_worker_busy_seconds_total",
            "counter",
            "time each tokio worker spent busy (rate near 1 = that worker is the ceiling)",
        );
        for i in 0..m.num_workers() {
            let _ = writeln!(
                o.s,
                "udp2nlane_worker_busy_seconds_total{{worker=\"{i}\"}} {}",
                num(m.worker_total_busy_duration(i).as_secs_f64())
            );
        }
    }
    o.head("udp2nlane_workers_auto", "gauge", "1 if the worker count was chosen by the auto rule (no -threads, no valid TOKIO_WORKER_THREADS)");
    let _ = writeln!(
        o.s,
        "udp2nlane_workers_auto {}",
        WORKERS_AUTO.load(Relaxed) as u8
    );
    o.head("udp2nlane_vdso_clock_fast", "gauge", "0 if clock reads are system calls (a static musl build on a kernel whose vDSO has no DT_HASH: use the -gnu build), else 1");
    let _ = writeln!(
        o.s,
        "udp2nlane_vdso_clock_fast {}",
        VDSO_CLOCK_FAST.load(Relaxed) as u8
    );
    o.head(
        "udp2nlane_uptime_seconds",
        "gauge",
        "seconds since the metrics endpoint started",
    );
    let _ = writeln!(o.s, "udp2nlane_uptime_seconds {}", num(up));
    o.per_session(
        "udp2nlane_sessions_lanes_up",
        "gauge",
        "lanes currently connected",
        ss,
        |s| s.lanes.iter().filter(|l| l.alive.load(Relaxed)).count() as f64,
    );
    for (name, help, f) in [
        ("udp2nlane_delivered_total", "datagrams delivered to the local UDP socket (after the reorder buffer)", (|s: &Session| s.delivered.load(Relaxed) as f64) as fn(&Session) -> f64),
        ("udp2nlane_wg_in_total", "datagrams taken from the local WireGuard socket (delivered_total is the other direction)", |s| s.wg_in.load(Relaxed) as f64),
        ("udp2nlane_reordered_total", "datagrams that arrived out of order and waited", |s| s.reordered.load(Relaxed) as f64),
        ("udp2nlane_late_total", "datagrams that arrived after their gap was skipped", |s| s.late.load(Relaxed) as f64),
        ("udp2nlane_late_dropped_total", "late datagrams dropped instead of delivered", |s| s.late_dropped.load(Relaxed) as f64),
        ("udp2nlane_dup_dropped_total", "duplicate datagrams dropped (hedged copies, lossless replays)", |s| s.dup_dropped.load(Relaxed) as f64),
        ("udp2nlane_rate_changes_total", "changes of the bucket rate by -rate-auto", |s| s.ra_changes.load(Relaxed) as f64),
        ("udp2nlane_skip_notices_applied_total", "sequence numbers skipped at once because the sender announced them as given up", |s| s.skip_applied.load(Relaxed) as f64),
        ("udp2nlane_skip_notices_sent_total", "sequence numbers announced to the peer as given up", |s| s.skip_sent.load(Relaxed) as f64),
        ("udp2nlane_lane_cap_cuts_total", "UDP lane cap cuts (loss > 2 % or queueing delay)", |s| s.cap_cuts.load(Relaxed) as f64),
        ("udp2nlane_redial_parked_total", "lanes parked by the re-dial rule", |s| s.parked_total.load(Relaxed) as f64),
        ("udp2nlane_lane_cap_cuts_loss_total", "UDP lane cap cuts caused by the loss share", |s| s.cap_cuts_loss.load(Relaxed) as f64),
        ("udp2nlane_lane_cap_cuts_delay_total", "UDP lane cap cuts caused by queueing delay", |s| s.cap_cuts_delay.load(Relaxed) as f64),
        ("udp2nlane_lane_cap_grows_total", "UDP lane cap increases", |s| s.cap_grows.load(Relaxed) as f64),
        ("udp2nlane_lane_cap_shared_cuts_total", "cap rule 4 session cuts because every lane showed the queue", |s| s.cap_shared.load(Relaxed) as f64),
        ("udp2nlane_lane_cap_drains_total", "cap rule 4 drain probes run", |s| s.cap_drains.load(Relaxed) as f64),
        ("udp2nlane_cap_loss_only_entries_total", "times the lane cap entered loss-only mode", |s| s.cap_lossonly_entries.load(Relaxed) as f64),
        ("udp2nlane_cap_loss_only_seconds_total", "time the lane cap spent in loss-only mode", |s| s.cap_lossonly_us.load(Relaxed) as f64 / 1e6),
        ("udp2nlane_lane_cap_drain_seconds_total", "cap rule 4: total planned drain-probe time (the bucket at half rate)", |s| s.cap_drain_us.load(Relaxed) as f64 / 1e6),
        ("udp2nlane_lane_cap_drains_budget_skipped_total", "cap rule 4: drain probes held back by the drain-time budget (lab bit 2097152)", |s| s.cap_drains_budget_skip.load(Relaxed) as f64),
        ("udp2nlane_lane_cap_restores_total", "cap rule 4 effect checks that gave the pre-cut caps back (the cut did not lower the delay)", |s| s.cap_restores.load(Relaxed) as f64),
        ("udp2nlane_late_after_skip_lt100ms_total", "frames that arrived after their gap was skipped, by delay since the skip (under 100 ms)", |s| s.late_skip[0].load(Relaxed) as f64),
        ("udp2nlane_late_after_skip_lt250ms_total", "frames that arrived after their gap was skipped, by delay since the skip (100-250 ms)", |s| s.late_skip[1].load(Relaxed) as f64),
        ("udp2nlane_late_after_skip_lt500ms_total", "frames that arrived after their gap was skipped, by delay since the skip (250-500 ms)", |s| s.late_skip[2].load(Relaxed) as f64),
        ("udp2nlane_late_after_skip_ge500ms_total", "frames that arrived after their gap was skipped, by delay since the skip (500 ms or more)", |s| s.late_skip[3].load(Relaxed) as f64),
        ("udp2nlane_late_after_skip_unmatched_total", "frames that arrived after their gap was skipped, by delay since the skip (not found in the recent skipped ranges)", |s| s.late_skip[4].load(Relaxed) as f64),
        ("udp2nlane_skipped_total", "sequence numbers skipped after the reorder wait", |s| s.skipped.load(Relaxed) as f64),
        ("udp2nlane_dropped_total", "datagrams dropped on the send side (all lanes full / no lane)", |s| s.drops.load(Relaxed) as f64),
        ("udp2nlane_fast_tx_total", "fast-path datagrams sent", |s| s.fast_tx.load(Relaxed) as f64),
        ("udp2nlane_fast_rx_total", "fast-path datagrams received", |s| s.fast_rx.load(Relaxed) as f64),
        ("udp2nlane_oversize_total", "datagrams refused for size", |s| s.oversize.load(Relaxed) as f64),
        ("udp2nlane_overflow_total", "reorder window overflows (forced skips)", |s| s.overflow_skips.load(Relaxed) as f64),
        ("udp2nlane_rate_blocked_seconds_total", "time senders were held back by the token bucket", |s| s.bucket_blocked_ns.load(Relaxed) as f64 / 1e9),
        ("udp2nlane_intake_codel_drops_total", "datagrams dropped by CoDel in the intake queue", |s| s.iq_codel.load(Relaxed) as f64),
        ("udp2nlane_intake_cap_drops_total", "datagrams dropped by the intake queue's safety cap", |s| s.iq_cap.load(Relaxed) as f64),
        ("udp2nlane_resets_total", "session resets after a server epoch change", |s| s.resets.load(Relaxed) as f64),
        ("udp2nlane_redials_total", "lanes closed and dialled again for being weak", |s| s.redials.load(Relaxed) as f64),
        ("udp2nlane_lane_rests_total", "lane rests across the BBR min-RTT timer", |s| s.rests.load(Relaxed) as f64),
        ("udp2nlane_lane_rests_ok_total", "rests after which no cwnd-4 episode followed", |s| s.rest_ok.load(Relaxed) as f64),
        ("udp2nlane_lane_rests_bad_total", "rests after which a cwnd-4 episode followed", |s| s.rest_bad.load(Relaxed) as f64),
        ("udp2nlane_lane_rest_seconds_total", "time lanes spent resting", |s| s.rest_ms.load(Relaxed) as f64 / 1e3),
        ("udp2nlane_udp_out_drop_total", "datagrams the local UDP socket refused on delivery", |s| s.udp_out_drop.load(Relaxed) as f64),
        ("udp2nlane_fast_drop_total", "fast-path frames dropped because a lane queue was far over its limit", |s| s.lanes.iter().map(|l| l.fdrop.load(Relaxed)).sum::<u64>() as f64),
        ("udp2nlane_chan_drop_total", "frames for a channel with no local port", |s| s.chan_drop.load(Relaxed) as f64),
    ] {
        o.per_session(name, "counter", help, ss, f);
    }
    for (name, help, f) in [
        (
            "udp2nlane_held",
            "datagrams waiting in the reorder buffer",
            (|s: &Session| s.held.load(Relaxed) as f64) as fn(&Session) -> f64,
        ),
        (
            "udp2nlane_reorder_wait_seconds",
            "current reorder wait",
            |s| s.wait_ns.load(Relaxed) as f64 / 1e9,
        ),
        (
            "udp2nlane_rate_bucket_mbit",
            "current token bucket rate (0 = no bucket)",
            |s| s.rate_kbit.load(Relaxed) as f64 / 1000.0,
        ),
        (
            "udp2nlane_rate_bucket_min_mbit",
            "lowest bucket rate since start (-rate-auto)",
            |s| s.ra_min.load(Relaxed) as f64 / 1000.0,
        ),
        (
            "udp2nlane_rate_bucket_max_mbit",
            "highest bucket rate since start (-rate-auto)",
            |s| s.ra_max.load(Relaxed) as f64 / 1000.0,
        ),
        (
            "udp2nlane_cwnd4_longest_seconds",
            "longest episode with a congestion window of 4 packets or less",
            |s| {
                s.lanes
                    .iter()
                    .map(|l| l.cw4_longest_ns.load(Relaxed))
                    .max()
                    .unwrap_or(0) as f64
                    / 1e9
            },
        ),
        (
            "udp2nlane_intake_queue_bytes",
            "bytes in the intake queue now",
            |s| s.iq_bytes.load(Relaxed) as f64,
        ),
        (
            "udp2nlane_intake_queue_peak_bytes",
            "bytes, peak over the last 5-10 s (up to 0.1.2: since start; that value is udp2nlane_intake_queue_peak_bytes_total_max)",
            |s| s.iq_peak.get() as f64,
        ),
        (
            "udp2nlane_intake_queue_peak_bytes_total_max",
            "bytes, peak of the intake queue since start",
            |s| s.iq_peak_all_now() as f64,
        ),
        (
            "udp2nlane_intake_sojourn_max_seconds",
            "longest time a datagram waited in the intake queue, over the last 5-10 s",
            |s| s.iq_sojourn_max.get() as f64 / 1e9,
        ),
        (
            "udp2nlane_cap_loss_only",
            "1 while the lane cap is in loss-only mode (delay cuts and drain probes off: the queue is judged the line's, not ours)",
            |s| s.cap_lossonly.load(Relaxed) as u8 as f64,
        ),
        (
            "udp2nlane_hold_max_seconds",
            "longest hold in the reorder buffer",
            |s| s.hold_max_ns.load(Relaxed) as f64 / 1e9,
        ),
    ] {
        o.per_session(name, "gauge", help, ss, f);
    }
    let bounds = [0.001, 0.002, 0.005, 0.01, 0.02, 0.05, 0.1, 0.2, 0.5];
    o.histogram(
        "udp2nlane_hold_seconds",
        "time a datagram waited in the reorder buffer",
        ss,
        &bounds,
        |s| s.hold_hist.iter().map(|h| h.load(Relaxed)).collect(),
    );
    o.histogram(
        "udp2nlane_intake_sojourn_seconds",
        "time a datagram waited in the intake queue",
        ss,
        &bounds,
        |s| s.iq_hist.iter().map(|h| h.load(Relaxed)).collect(),
    );
    // socket buffers as the kernel granted them (fact gauge): the local UDP socket per session, and the client UDP lanes' own sockets
    o.head(
        "udp2nlane_socket_rcvbuf_bytes",
        "gauge",
        "SO_RCVBUF as the kernel reports it (double the effective size on Linux; capped at 2 x net.core.rmem_max)",
    );
    for (lb, s) in ss {
        let _ = writeln!(
            o.s,
            "udp2nlane_socket_rcvbuf_bytes{{{lb},socket=\"local\"}} {}",
            s.rcvbuf_local.load(Relaxed)
        );
        for ln in &s.lanes {
            let v = ln.rcvbuf.load(Relaxed);
            if v > 0 {
                let _ = writeln!(
                    o.s,
                    "udp2nlane_socket_rcvbuf_bytes{{{lb},socket=\"lane\",lane=\"{}\"}} {v}",
                    ln.idx
                );
            }
        }
    }
    // per lane
    for (name, help, f) in [
        ("udp2nlane_lane_up", "1 if the lane is connected", (|_: &Session, l: &Lane| l.alive.load(Relaxed) as u8 as f64) as fn(&Session, &Lane) -> f64),
        ("udp2nlane_lane_resting", "1 while the lane rests across its BBR timer", |_, l| l.resting.load(Relaxed) as u8 as f64),
        ("udp2nlane_lane_redial_parked", "1 while the re-dial rule has parked the lane (3 re-dials in 5 minutes without cure; re-armed after 10 minutes)", |_, l| (l.parked_until.load(Relaxed) > mono_ns()) as u8 as f64),
        ("udp2nlane_lane_cap_kbit", "UDP lane send-rate cap (lane cap rule), kbit/s", |_, l| l.cap_kbit.load(Relaxed) as f64),
        ("udp2nlane_lane_cap_loss_percent", "the loss share the cap's growth test reads (< 0.5 % to grow): the last judgement over 1 MB sent, however old", |_, l| l.cap_loss_milli.load(Relaxed) as f64 / 1000.0),
        ("udp2nlane_lane_cap_growth_limited", "1 if the lane counted as limited for cap growth in its last window (its own signal: 80 % of its cap used, frames queued, or the bucket binding)", |_, l| l.cap_grow_lim.load(Relaxed) as u8 as f64),
        ("udp2nlane_lane_cap_weight", "pick() weight from the caps, x256 (256 = neutral, 0 = rule off; a cut lane gets up to 4096)", |_, l| l.cap_w.load(Relaxed) as f64),
        ("udp2nlane_lane_cap_q_seconds", "cap rule 4: queue estimate (srtt - base)", |_, l| l.cap_q_us.load(Relaxed) as f64 / 1e6),
        ("udp2nlane_lane_cap_jitter_seconds", "cap rule 4: median rtt jitter", |_, l| l.cap_jit_us.load(Relaxed) as f64 / 1e6),
        ("udp2nlane_lane_cap_threshold_seconds", "cap rule 4: delay-cut threshold max(5 ms, 2 x jitter)", |_, l| l.cap_thr_us.load(Relaxed) as f64 / 1e6),
        ("udp2nlane_lane_cap_floor_seconds", "cap rule 4: the floor (path rtt without our queue) in use", |_, l| l.cap_floor_us.load(Relaxed) as f64 / 1e6),
        ("udp2nlane_lane_cap_floor_candidate_seconds", "cap rule 4: min ack rtt of the last drain probe", |_, l| l.cap_cand_us.load(Relaxed) as f64 / 1e6),
        ("udp2nlane_lane_cap_drain_spread_seconds", "cap rule 4: max - min raw ack rtt in the last drain probe's measuring window", |_, l| l.cap_drain_spread_us.load(Relaxed) as f64 / 1e6),
        ("udp2nlane_lane_cap_rtt_slot_00_seconds", "cap rule 4: minimum raw ack rtt of 5 s slot 0 of 12 (0 = no sample yet); the floor is the minimum of the finite slots", |_, l| l.cap_slot_us[0].load(Relaxed) as f64 / 1e6),
        ("udp2nlane_lane_cap_rtt_slot_01_seconds", "cap rule 4: minimum raw ack rtt of 5 s slot 1 of 12 (0 = no sample yet); the floor is the minimum of the finite slots", |_, l| l.cap_slot_us[1].load(Relaxed) as f64 / 1e6),
        ("udp2nlane_lane_cap_rtt_slot_02_seconds", "cap rule 4: minimum raw ack rtt of 5 s slot 2 of 12 (0 = no sample yet); the floor is the minimum of the finite slots", |_, l| l.cap_slot_us[2].load(Relaxed) as f64 / 1e6),
        ("udp2nlane_lane_cap_rtt_slot_03_seconds", "cap rule 4: minimum raw ack rtt of 5 s slot 3 of 12 (0 = no sample yet); the floor is the minimum of the finite slots", |_, l| l.cap_slot_us[3].load(Relaxed) as f64 / 1e6),
        ("udp2nlane_lane_cap_rtt_slot_04_seconds", "cap rule 4: minimum raw ack rtt of 5 s slot 4 of 12 (0 = no sample yet); the floor is the minimum of the finite slots", |_, l| l.cap_slot_us[4].load(Relaxed) as f64 / 1e6),
        ("udp2nlane_lane_cap_rtt_slot_05_seconds", "cap rule 4: minimum raw ack rtt of 5 s slot 5 of 12 (0 = no sample yet); the floor is the minimum of the finite slots", |_, l| l.cap_slot_us[5].load(Relaxed) as f64 / 1e6),
        ("udp2nlane_lane_cap_rtt_slot_06_seconds", "cap rule 4: minimum raw ack rtt of 5 s slot 6 of 12 (0 = no sample yet); the floor is the minimum of the finite slots", |_, l| l.cap_slot_us[6].load(Relaxed) as f64 / 1e6),
        ("udp2nlane_lane_cap_rtt_slot_07_seconds", "cap rule 4: minimum raw ack rtt of 5 s slot 7 of 12 (0 = no sample yet); the floor is the minimum of the finite slots", |_, l| l.cap_slot_us[7].load(Relaxed) as f64 / 1e6),
        ("udp2nlane_lane_cap_rtt_slot_08_seconds", "cap rule 4: minimum raw ack rtt of 5 s slot 8 of 12 (0 = no sample yet); the floor is the minimum of the finite slots", |_, l| l.cap_slot_us[8].load(Relaxed) as f64 / 1e6),
        ("udp2nlane_lane_cap_rtt_slot_09_seconds", "cap rule 4: minimum raw ack rtt of 5 s slot 9 of 12 (0 = no sample yet); the floor is the minimum of the finite slots", |_, l| l.cap_slot_us[9].load(Relaxed) as f64 / 1e6),
        ("udp2nlane_lane_cap_rtt_slot_10_seconds", "cap rule 4: minimum raw ack rtt of 5 s slot 10 of 12 (0 = no sample yet); the floor is the minimum of the finite slots", |_, l| l.cap_slot_us[10].load(Relaxed) as f64 / 1e6),
        ("udp2nlane_lane_cap_rtt_slot_11_seconds", "cap rule 4: minimum raw ack rtt of 5 s slot 11 of 12 (0 = no sample yet); the floor is the minimum of the finite slots", |_, l| l.cap_slot_us[11].load(Relaxed) as f64 / 1e6),
        ("udp2nlane_lane_cap_rtt_slot_index", "cap rule 4: the 5 s slot being filled (0-11)", |_, l| l.cap_slot_i.load(Relaxed) as f64),
        ("udp2nlane_lane_cap_bw_est_kbit", "cap rule 4: best delivery rate of the last 8 windows, kbit/s", |_, l| l.cap_bw_kbit.load(Relaxed) as f64),
        ("udp2nlane_lane_queue_frames", "frames queued on the lane", |_, l| l.qlen.load(Relaxed) as f64),
        ("udp2nlane_lane_queue_limit_frames", "queue limit of the lane", |_, l| l.cap.load(Relaxed) as f64),
        ("udp2nlane_lane_rtt_seconds", "tcp_info rtt", |_, l| l.rtt_us.load(Relaxed) as f64 / 1e6),
        ("udp2nlane_lane_cwnd_segments", "tcp_info snd_cwnd", |_, l| l.d_cw.load(Relaxed) as f64),
        ("udp2nlane_lane_ca_state", "tcp_info ca_state (0 open, 1 disorder, 2 cwr, 3 recovery, 4 loss)", |_, l| l.d_ca.load(Relaxed) as f64),
        ("udp2nlane_lane_unacked_segments", "tcp_info unacked", |_, l| l.d_ua.load(Relaxed) as f64),
        ("udp2nlane_lane_notsent_bytes", "tcp_info notsent_bytes", |_, l| l.d_ns.load(Relaxed) as f64),
        ("udp2nlane_lane_pacing_bytes_per_second", "tcp_info pacing_rate", |_, l| l.d_pr.load(Relaxed) as f64),
        ("udp2nlane_lane_delivery_bytes_per_second", "tcp_info delivery_rate", |_, l| l.d_dr.load(Relaxed) as f64),
        ("udp2nlane_lane_weight_penalty_frames", "queue-depth penalty of a degrading lane (-lane-weight)", |_, l| l.penalty.load(Relaxed) as f64),
    ] {
        o.per_lane(name, "gauge", help, ss, f);
    }
    for (name, help, f) in [
        (
            "udp2nlane_lane_sent_bytes_total",
            "tcp_info bytes_sent (incl. retransmissions), this connection",
            (|_: &Session, l: &Lane| l.d_bsent.load(Relaxed) as f64) as fn(&Session, &Lane) -> f64,
        ),
        (
            "udp2nlane_lane_retransmitted_bytes_total",
            "tcp_info bytes_retrans, this connection",
            |_, l| l.d_bretx.load(Relaxed) as f64,
        ),
        (
            "udp2nlane_lane_written_bytes_total",
            "bytes the writer put on the lane's socket",
            |_, l| l.wb.load(Relaxed) as f64,
        ),
        (
            "udp2nlane_lane_tx_frames_total",
            "frames sent on the lane",
            |_, l| l.tx_pk.load(Relaxed) as f64,
        ),
        (
            "udp2nlane_lane_rx_frames_total",
            "frames received on the lane",
            |_, l| l.rx_pk.load(Relaxed) as f64,
        ),
        (
            "udp2nlane_lane_reconnects_total",
            "connections of this lane",
            |_, l| l.reconnects.load(Relaxed) as f64,
        ),
        (
            "udp2nlane_lane_ws_overhead_bytes_total",
            "bytes the WebSocket framing added on this connection (headers, masks, pings, pongs)",
            |_, l| l.wsx.load(Relaxed) as f64,
        ),
        (
            "udp2nlane_lane_cwnd4_episodes_total",
            "episodes with a congestion window of 4 packets or less",
            |_, l| l.cw4_episodes.load(Relaxed) as f64,
        ),
        (
            "udp2nlane_lane_loss_entries_total",
            "entries into the TCP Loss state",
            |_, l| l.loss_entries.load(Relaxed) as f64,
        ),
        (
            "udp2nlane_lane_recovery_entries_total",
            "entries into the TCP Recovery state",
            |_, l| l.recov_entries.load(Relaxed) as f64,
        ),
        (
            "udp2nlane_lane_write_calls_total",
            "write calls on the lane socket",
            |_, l| l.wr.load(Relaxed) as f64,
        ),
        (
            "udp2nlane_lane_busy_seconds_total",
            "tcp_info busy_time",
            |_, l| l.d_busy.load(Relaxed) as f64 / 1e3,
        ),
        (
            "udp2nlane_lane_rwnd_limited_seconds_total",
            "tcp_info rwnd_limited",
            |_, l| l.d_rwnd.load(Relaxed) as f64 / 1e3,
        ),
        (
            "udp2nlane_lane_sndbuf_limited_seconds_total",
            "tcp_info sndbuf_limited",
            |_, l| l.d_sndl.load(Relaxed) as f64 / 1e3,
        ),
        (
            "udp2nlane_lane_retransmitted_segments_total",
            "tcp_info total_retrans, this connection",
            |_, l| lane_retx(l.fd.load(Relaxed)).0 as f64,
        ),
    ] {
        o.per_lane(name, "counter", help, ss, f);
    }
    // 0.1.2-obs A1/A2: per lane, labelled by the lane index only
    o.head("udp2nlane_lane_cap_lane_cuts_total", "counter", "this lane's cap cuts by kind (delay, loss, shared = a session-wide cut); a cut for both loss and delay counts in both");
    for (lb, s) in ss {
        for ln in &s.lanes {
            for (k, kind) in ["delay", "loss", "shared"].iter().enumerate() {
                let _ = writeln!(
                    o.s,
                    "udp2nlane_lane_cap_lane_cuts_total{{{lb},lane=\"{}\",kind=\"{kind}\"}} {}",
                    ln.idx,
                    ln.cap_lane_cuts[k].load(Relaxed)
                );
            }
        }
    }
    for (name, typ, help, f) in [
        ("udp2nlane_lane_cap_lane_restores_total", "counter", "effect checks that gave this lane its pre-cut cap back (the cut did not lower the delay)", (|_: &Session, l: &Lane| l.cap_lane_restores.load(Relaxed) as f64) as fn(&Session, &Lane) -> f64),
        ("udp2nlane_lane_cap_delay_muted", "gauge", "1 while delay cuts are muted for this lane (its last cut did not lower the delay)", |_, l| l.cap_muted.load(Relaxed) as u8 as f64),
        ("udp2nlane_lane_cap_floor_hits_total", "counter", "cap cuts of this lane that the floor clamped", |_, l| l.cap_floor_hits.load(Relaxed) as f64),
        ("udp2nlane_lane_cap_drains_settled_total", "counter", "drain probes whose rtt spread on this lane stayed within 2 x jitter + 1 ms", |_, l| l.cap_drains_settled.load(Relaxed) as f64),
        ("udp2nlane_lane_cap_wander_seconds", "gauge", "lab bits 262144 / 524288: the path's RTT swing that floors the rule 4 threshold (c1': decayed; c3: p90 - p10 of the last 3-8 drain-probe candidates)", |_, l| l.cap_wander_us.load(Relaxed) as f64 / 1e6),
        ("udp2nlane_lane_cap_wander_samples_total", "counter", "lab bit 262144: windows taken as path samples (not queue-limited by us, or right after an ineffective cut)", |_, l| l.cap_wander_n.load(Relaxed) as f64),
        ("udp2nlane_lane_cap_at_floor", "gauge", "1 if this lane's cap is within 1 % of its floor", |_, l| l.cap_at_floor.load(Relaxed) as u8 as f64),
        ("udp2nlane_lane_state", "gauge", "lane state: 0 down, 1 dialing, 2 up, 3 resting, 4 parked (up, parked by the re-dial rule)", |_, l| crate::lane_state(l.alive.load(Relaxed), l.dialing.load(Relaxed), l.resting.load(Relaxed), l.parked_until.load(Relaxed) > mono_ns()) as f64),
        ("udp2nlane_lane_remote_port", "gauge", "the far end's port of the lane's current connection (0 = none yet)", |_, l| l.remote.lock().unwrap().map(|a| a.port()).unwrap_or(0) as f64),
    ] {
        o.per_lane_idx(name, typ, help, ss, f);
    }
    o.head("udp2nlane_lane_remote_info", "gauge", "the far end's address of the lane's current connection (behind -behind-proxy: the proxy); value 1");
    for (lb, s) in ss {
        for ln in &s.lanes {
            if let Some(a) = *ln.remote.lock().unwrap() {
                let _ = writeln!(
                    o.s,
                    "udp2nlane_lane_remote_info{{{lb},lane=\"{}\",remote_ip=\"{}\"}} 1",
                    ln.idx,
                    a.ip().to_canonical()
                );
            }
        }
    }
    // A2: transport fallback (client sessions only)
    let fbs: Vec<(&String, Arc<crate::Fb>)> = ss
        .iter()
        .filter_map(|(l, s)| s.fb.get().map(|f| (l, f.clone())))
        .collect();
    for (name, typ, help, f) in [
        (
            "udp2nlane_transport_level",
            "gauge",
            "the session's transport, by rank: 0 udp, 1 tcp, 2 ws, 3 wss",
            (|f: &crate::Fb| crate::rank(f.level.load(Relaxed)) as f64) as fn(&crate::Fb) -> f64,
        ),
        (
            "udp2nlane_transport_best_level",
            "gauge",
            "the best configured transport, same ranks: transport_level above it = fallen back",
            |f| crate::rank(f.best) as f64,
        ),
        (
            "udp2nlane_transport_fallbacks_total",
            "counter",
            "steps down to a worse transport",
            |f| f.fallbacks.load(Relaxed) as f64,
        ),
        (
            "udp2nlane_transport_next_probe_seconds",
            "gauge",
            "seconds until the next probe of a better transport (0 = none due)",
            |f| {
                let d = f.next_probe.load(Relaxed);
                if d == 0 {
                    0.0
                } else {
                    (d - mono_ns()).max(0) as f64 / 1e9
                }
            },
        ),
    ] {
        o.head(name, typ, help);
        for (l, fb) in &fbs {
            let _ = writeln!(o.s, "{name}{{{l}}} {}", num(f(fb)));
        }
    }
    o.head(
        "udp2nlane_transport_probes_total",
        "counter",
        "probes of a better transport by result",
    );
    for (l, fb) in &fbs {
        for (k, r) in ["ok", "fail"].iter().enumerate() {
            let _ = writeln!(
                o.s,
                "udp2nlane_transport_probes_total{{{l},result=\"{r}\"}} {}",
                fb.probes[k].load(Relaxed)
            );
        }
    }
    // A2: kernel drops on our own UDP sockets only (/proc/self/net/udp lists every socket of the network namespace)
    let mut drops = std::collections::HashMap::new();
    for f in ["/proc/self/net/udp", "/proc/self/net/udp6"] {
        if let Ok(t) = std::fs::read_to_string(f) {
            parse_udp_drops(&t, &mut drops);
        }
    }
    o.head("udp2nlane_socket_drops_total", "counter", "datagrams the kernel dropped on our own UDP sockets before we read them (receive buffer full): local = the WireGuard side, lane = a client UDP lane's socket, listen = the server's UDP lane socket");
    let dr = |fd: i32| sock_inode(fd).and_then(|i| drops.get(&i).copied());
    for (lb, s) in ss {
        if let Some(d) = dr(s.udp.as_raw_fd()) {
            let _ = writeln!(
                o.s,
                "udp2nlane_socket_drops_total{{{lb},socket=\"local\"}} {d}"
            );
        }
        for ln in &s.lanes {
            if let Some(d) = dr(ln.ufd.load(Relaxed)) {
                let _ = writeln!(
                    o.s,
                    "udp2nlane_socket_drops_total{{{lb},socket=\"lane\",lane=\"{}\"}} {d}",
                    ln.idx
                );
            }
        }
    }
    for fd in LISTEN_UDP_FDS.lock().unwrap().iter() {
        if let Some(d) = dr(*fd) {
            let _ = writeln!(
                o.s,
                "udp2nlane_socket_drops_total{{socket=\"listen\",fd=\"{fd}\"}} {d}"
            );
        }
    }
    // transport of each lane's current connection (one series per lane, value 1)
    o.head("udp2nlane_lane_transport", "gauge", "transport of the lane's current connection (tcp, ws, wss); proxied=1 when -behind-proxy is on");
    for (l, s) in ss {
        for ln in &s.lanes {
            let t = ["tcp", "ws", "wss", "udp"]
                .get(ln.transport.load(Relaxed) as usize)
                .copied()
                .unwrap_or("?");
            let _ = writeln!(
                o.s,
                "udp2nlane_lane_transport{{{l},lane=\"{}\",transport=\"{t}\",proxied=\"{}\"}} {}",
                ln.idx,
                s.cfg.behind_proxy as u8,
                ln.alive.load(Relaxed) as u8
            );
        }
    }
    // UDP lanes (.agent/kb/UDPLANE.md step 2): datagram counters, acknowledged / lost datagrams (judged from the peer's ack windows), the smoothed RTT of the ack path
    for (name, typ, help, f) in [
        ("udp2nlane_lane_udp_datagrams_tx_total", "counter", "datagrams sent on this UDP lane connection (acks and keepalives included)", (|u: &ulane::UState| u.dg_tx.load(Relaxed) as f64) as fn(&ulane::UState) -> f64),
        ("udp2nlane_lane_udp_datagrams_rx_total", "counter", "datagrams received on this UDP lane connection", |u| u.dg_rx.load(Relaxed) as f64),
        ("udp2nlane_lane_udp_acks_tx_total", "counter", "standalone ack datagrams sent", |u| u.acks_tx.load(Relaxed) as f64),
        ("udp2nlane_lane_udp_acked_total", "counter", "datagrams the peer confirmed", |u| u.acked.load(Relaxed) as f64),
        ("udp2nlane_lane_udp_lost_total", "counter", "datagrams missing from the peer's ack window when judged (never repaired in step 2)", |u| u.lost.load(Relaxed) as f64),
        ("udp2nlane_lane_udp_inflight", "gauge", "datagrams in the inflight store (sent, not yet judged)", |u| u.inflight_n.load(Relaxed) as f64),
        ("udp2nlane_lane_udp_inflight_evicted_total", "counter", "datagrams pushed out of a full inflight store before they were judged", |u| u.inflight_evicted.load(Relaxed) as f64),
        ("udp2nlane_lane_udp_retx_frames_total", "counter", "frames retransmitted after a loss judgement (repair)", |u| u.retx_frames.load(Relaxed) as f64),
        ("udp2nlane_lane_udp_retx_bytes_total", "counter", "bytes retransmitted (charged to the bucket)", |u| u.retx_bytes.load(Relaxed) as f64),
        ("udp2nlane_lane_udp_retx_aged_total", "counter", "lost frames not retransmitted: older than half the reorder wait", |u| u.retx_aged.load(Relaxed) as f64),
        ("udp2nlane_lane_udp_retx_giveup_total", "counter", "lost frames not retransmitted: two attempts used", |u| u.retx_giveup.load(Relaxed) as f64),
        ("udp2nlane_lane_udp_retx_hedged_total", "counter", "lost fast-path frames not retransmitted: the hedge twin is their repair", |u| u.retx_hedged.load(Relaxed) as f64),
        ("udp2nlane_lane_udp_spurious_total", "counter", "datagrams judged lost whose original was acked afterwards (the retransmit was spurious)", |u| u.retx_spurious_judged.load(Relaxed) as f64),
        ("udp2nlane_lane_udp_spurious_bytes_total", "counter", "frame bytes of those datagrams", |u| u.spur_bytes.load(Relaxed) as f64),
        ("udp2nlane_lane_udp_reorder_extra_seconds", "gauge", "-lane-reorder-adapt: the time-threshold allowance in force (0 = none)", |u| u.reorder_extra_ns.load(Relaxed) as f64 / 1e9),
        ("udp2nlane_lane_udp_pkt_threshold_extra", "gauge", "-lane-reorder-adapt: the packet-threshold allowance in force (base 3)", |u| u.pkt_extra.load(Relaxed) as f64),
        ("udp2nlane_lane_udp_judged_lost_total", "counter", "datagrams judged lost (ack sweep and probe): the denominator of the spurious share", |u| u.judged_dg.load(Relaxed) as f64),
        ("udp2nlane_lane_udp_slid_total", "counter", "frames whose datagram slid out of the ack window (1024 packet numbers) before it was judged (freed, not repaired)", |u| u.slid.load(Relaxed) as f64),
        ("udp2nlane_lane_udp_ack_rx_total", "counter", "acks that advanced the largest acknowledged pn", |u| u.ack_rx.load(Relaxed) as f64),
        ("udp2nlane_lane_udp_pace_waits_total", "counter", "writer pacing: runs that waited for the pacer (runs of at most 8 datagrams at 1.25 x the lane cap)", |u| u.pace_waits.load(Relaxed) as f64),
        ("udp2nlane_lane_udp_pace_wait_seconds_total", "counter", "writer pacing: time the writer waited for the pacer", |u| u.pace_wait_ns.load(Relaxed) as f64 / 1e9),
        ("udp2nlane_lane_udp_pace_coarse_total", "counter", "writer pacing: waits taken on the 1 ms tokio timer because no timerfd could be made (coarser runs)", |u| u.pace_coarse.load(Relaxed) as f64),
        ("udp2nlane_lane_udp_pace_run_max", "gauge", "the longest run (datagrams in one send) in the last second: 8 or fewer with pacing, up to 32 without", |u| u.pace_run_max.load(Relaxed) as f64),
        ("udp2nlane_lane_udp_ack_jump_8_total", "counter", "acks that advanced the largest pn by this many (bucket)", |u| u.ack_jump[0].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_ack_jump_16_total", "counter", "acks that advanced the largest pn by this many (bucket)", |u| u.ack_jump[1].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_ack_jump_32_total", "counter", "acks that advanced the largest pn by this many (bucket)", |u| u.ack_jump[2].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_ack_jump_64_total", "counter", "acks that advanced the largest pn by this many (bucket)", |u| u.ack_jump[3].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_ack_jump_gt64_total", "counter", "acks that advanced the largest pn by this many (bucket)", |u| u.ack_jump[4].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_judged_pkt_total", "counter", "datagrams judged lost by the packet threshold (3 or more behind the largest acked, not in the ack window); a datagram that also meets the time threshold is counted here", |u| u.jdg_dg[0].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_judged_time_total", "counter", "datagrams judged lost by the time threshold alone (sent more than srtt x 9/8 before the largest acked one, fewer than 3 pn behind): not the full share of the time rule, see the packet counter", |u| u.jdg_dg[1].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_judged_probe2_total", "counter", "datagrams judged lost by a probe timeout (its two oldest stored datagrams)", |u| u.jdg_dg[2].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_judged_proberun_total", "counter", "datagrams judged lost by a probe timeout (the rest of its run, tail repair)", |u| u.jdg_dg[3].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_judged_slid_total", "counter", "datagrams judged lost by sliding out of the ack window (1024 packet numbers) unacked (tail repair)", |u| u.jdg_dg[4].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_judged_frames_pkt_total", "counter", "frames of the datagrams judged lost by the packet threshold (3 or more behind the largest acked, not in the ack window); a datagram that also meets the time threshold is counted here", |u| u.jdg_fr[0].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_judged_frames_time_total", "counter", "frames of the datagrams judged lost by the time threshold alone (sent more than srtt x 9/8 before the largest acked one, fewer than 3 pn behind): not the full share of the time rule, see the packet counter", |u| u.jdg_fr[1].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_judged_frames_probe2_total", "counter", "frames of the datagrams judged lost by a probe timeout (its two oldest stored datagrams)", |u| u.jdg_fr[2].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_judged_frames_proberun_total", "counter", "frames of the datagrams judged lost by a probe timeout (the rest of its run, tail repair)", |u| u.jdg_fr[3].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_judged_frames_slid_total", "counter", "frames of the datagrams judged lost by sliding out of the ack window (1024 packet numbers) unacked (tail repair)", |u| u.jdg_fr[4].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_retx_pkt_total", "counter", "frames retransmitted after a judgement by the packet threshold (3 or more behind the largest acked, not in the ack window)", |u| u.retx_rule[0].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_retx_time_total", "counter", "frames retransmitted after a judgement by the time threshold (sent more than srtt x 9/8 before the largest acked one)", |u| u.retx_rule[1].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_retx_probe2_total", "counter", "frames retransmitted after a judgement by a probe timeout (its two oldest stored datagrams)", |u| u.retx_rule[2].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_retx_proberun_total", "counter", "frames retransmitted after a judgement by a probe timeout (the rest of its run, tail repair)", |u| u.retx_rule[3].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_retx_slid_total", "counter", "frames retransmitted after a judgement by sliding out of the ack window (1024 packet numbers) unacked (tail repair)", |u| u.retx_rule[4].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_spurious_pkt_total", "counter", "datagrams judged lost by the packet threshold (3 or more behind the largest acked, not in the ack window); a datagram that also meets the time threshold is counted here whose original was acked afterwards", |u| u.spur_rule[0].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_spurious_time_total", "counter", "datagrams judged lost by the time threshold alone (sent more than srtt x 9/8 before the largest acked one, fewer than 3 pn behind): not the full share of the time rule, see the packet counter whose original was acked afterwards", |u| u.spur_rule[1].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_spurious_probe2_total", "counter", "datagrams judged lost by a probe timeout (its two oldest stored datagrams) whose original was acked afterwards", |u| u.spur_rule[2].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_spurious_proberun_total", "counter", "datagrams judged lost by a probe timeout (the rest of its run, tail repair) whose original was acked afterwards", |u| u.spur_rule[3].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_ack_gap_rx_lt2ms_total", "counter", "sender side: acks that advanced the largest pn after this gap (bucket); counted only while ack-eliciting datagrams were outstanding, from the later of the previous ack and the first datagram sent after it", |u| u.ackgap_rx[0].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_ack_gap_rx_lt5ms_total", "counter", "sender side: acks that advanced the largest pn after this gap (bucket); counted only while ack-eliciting datagrams were outstanding, from the later of the previous ack and the first datagram sent after it", |u| u.ackgap_rx[1].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_ack_gap_rx_lt10ms_total", "counter", "sender side: acks that advanced the largest pn after this gap (bucket); counted only while ack-eliciting datagrams were outstanding, from the later of the previous ack and the first datagram sent after it", |u| u.ackgap_rx[2].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_ack_gap_rx_lt20ms_total", "counter", "sender side: acks that advanced the largest pn after this gap (bucket); counted only while ack-eliciting datagrams were outstanding, from the later of the previous ack and the first datagram sent after it", |u| u.ackgap_rx[3].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_ack_gap_rx_lt30ms_total", "counter", "sender side: acks that advanced the largest pn after this gap (bucket); counted only while ack-eliciting datagrams were outstanding, from the later of the previous ack and the first datagram sent after it", |u| u.ackgap_rx[4].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_ack_gap_rx_lt50ms_total", "counter", "sender side: acks that advanced the largest pn after this gap (bucket); counted only while ack-eliciting datagrams were outstanding, from the later of the previous ack and the first datagram sent after it", |u| u.ackgap_rx[5].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_ack_gap_rx_lt100ms_total", "counter", "sender side: acks that advanced the largest pn after this gap (bucket); counted only while ack-eliciting datagrams were outstanding, from the later of the previous ack and the first datagram sent after it", |u| u.ackgap_rx[6].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_ack_gap_rx_lt200ms_total", "counter", "sender side: acks that advanced the largest pn after this gap (bucket); counted only while ack-eliciting datagrams were outstanding, from the later of the previous ack and the first datagram sent after it", |u| u.ackgap_rx[7].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_ack_gap_rx_ge200ms_total", "counter", "sender side: acks that advanced the largest pn after this gap (bucket); counted only while ack-eliciting datagrams were outstanding, from the later of the previous ack and the first datagram sent after it", |u| u.ackgap_rx[8].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_ack_gap_tx_lt2ms_total", "counter", "receiver side: standalone acks this end emitted after this gap since the previous one (bucket)", |u| u.ackgap_tx[0].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_ack_gap_tx_lt5ms_total", "counter", "receiver side: standalone acks this end emitted after this gap since the previous one (bucket)", |u| u.ackgap_tx[1].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_ack_gap_tx_lt10ms_total", "counter", "receiver side: standalone acks this end emitted after this gap since the previous one (bucket)", |u| u.ackgap_tx[2].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_ack_gap_tx_lt20ms_total", "counter", "receiver side: standalone acks this end emitted after this gap since the previous one (bucket)", |u| u.ackgap_tx[3].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_ack_gap_tx_lt30ms_total", "counter", "receiver side: standalone acks this end emitted after this gap since the previous one (bucket)", |u| u.ackgap_tx[4].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_ack_gap_tx_lt50ms_total", "counter", "receiver side: standalone acks this end emitted after this gap since the previous one (bucket)", |u| u.ackgap_tx[5].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_ack_gap_tx_lt100ms_total", "counter", "receiver side: standalone acks this end emitted after this gap since the previous one (bucket)", |u| u.ackgap_tx[6].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_ack_gap_tx_lt200ms_total", "counter", "receiver side: standalone acks this end emitted after this gap since the previous one (bucket)", |u| u.ackgap_tx[7].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_ack_gap_tx_ge200ms_total", "counter", "receiver side: standalone acks this end emitted after this gap since the previous one (bucket)", |u| u.ackgap_tx[8].load(Relaxed) as f64),
        ("udp2nlane_lane_udp_pto_total", "counter", "probe timeouts fired (tail-loss probes)", |u| u.pto_total.load(Relaxed) as f64),
        ("udp2nlane_lane_udp_handed_over_total", "counter", "frames of an ended connection handed to the other lanes", |u| u.handed_over.load(Relaxed) as f64),
        ("udp2nlane_lane_udp_srtt_seconds", "gauge", "smoothed RTT of the ack path", |u| u.srtt_us_pub.load(Relaxed) as f64 / 1e6),
    ] {
        let mut any = false;
        for (l, s) in ss {
            for ln in &s.lanes {
                if let Some(u) = ln.ustate.lock().unwrap().as_ref() {
                    if !any {
                        o.head(name, typ, help);
                        any = true;
                    }
                    let _ = writeln!(o.s, "{name}{{{l},lane=\"{}\"}} {}", ln.idx, num(f(u)));
                }
            }
        }
    }
    // relay
    if let Some(r) = relay {
        for (name, help, v) in [
            (
                "udp2nlane_relay_forwarded_total",
                "frames re-framed into another session",
                r.fwd.load(Relaxed),
            ),
            (
                "udp2nlane_relay_no_route_total",
                "frames on a (site, channel) with no route",
                r.no_route.load(Relaxed),
            ),
            (
                "udp2nlane_relay_route_down_total",
                "frames for a route whose destination site is not connected",
                r.route_down.load(Relaxed),
            ),
            (
                "udp2nlane_relay_site_takeover_total",
                "a session replaced the live session of its public key",
                r.takeover.load(Relaxed),
            ),
        ] {
            o.head(name, "counter", help);
            let _ = writeln!(o.s, "{name} {v}");
        }
        if let Some(dps) = r.devports.get() {
            for (name, typ, help, f) in [
                (
                    "udp2nlane_device_port_rx_packets_total",
                    "counter",
                    "datagrams received from away devices",
                    (|d: &DevPort| d.rx_pk.load(Relaxed) as f64) as fn(&DevPort) -> f64,
                ),
                (
                    "udp2nlane_device_port_rx_bytes_total",
                    "counter",
                    "bytes received from away devices",
                    |d| d.rx_bytes.load(Relaxed) as f64,
                ),
                (
                    "udp2nlane_device_port_tx_packets_total",
                    "counter",
                    "datagrams sent to away devices",
                    |d| d.tx_pk.load(Relaxed) as f64,
                ),
                (
                    "udp2nlane_device_port_tx_bytes_total",
                    "counter",
                    "bytes sent to away devices",
                    |d| d.tx_bytes.load(Relaxed) as f64,
                ),
                (
                    "udp2nlane_device_port_channels_new_total",
                    "counter",
                    "dynamic channels allocated (new device sources, including roams)",
                    |d| d.chan_new.load(Relaxed) as f64,
                ),
                (
                    "udp2nlane_device_port_channels_expired_total",
                    "counter",
                    "dynamic channels freed after 180 s idle or reused",
                    |d| d.chan_expired.load(Relaxed) as f64,
                ),
                (
                    "udp2nlane_device_port_channels_full_total",
                    "counter",
                    "new sources dropped: no free channel",
                    |d| d.chan_full.load(Relaxed) as f64,
                ),
                (
                    "udp2nlane_device_port_rate_drop_total",
                    "counter",
                    "datagrams dropped by the per-source bucket or the allocation limiter",
                    |d| d.rate_drop.load(Relaxed) as f64,
                ),
                (
                    "udp2nlane_device_port_site_down_total",
                    "counter",
                    "datagrams dropped because the site is not connected",
                    |d| d.no_site.load(Relaxed) as f64,
                ),
            ] {
                o.head(name, typ, help);
                for d in dps {
                    let _ = writeln!(
                        o.s,
                        "{name}{{port=\"{}\",site=\"{}\"}} {}",
                        d.port,
                        esc(&d.site_name),
                        num(f(d))
                    );
                }
            }
            o.head(
                "udp2nlane_device_channels",
                "gauge",
                "dynamic channels in use now",
            );
            let st = r.devs.lock().unwrap();
            for d in dps {
                let _ = writeln!(
                    o.s,
                    "udp2nlane_device_channels{{port=\"{}\",site=\"{}\"}} {}",
                    d.port,
                    esc(&d.site_name),
                    st.by_chan.keys().filter(|(k, _)| *k == d.site).count()
                );
            }
        }
        o.head("udp2nlane_site_info", "gauge", "configured sites; addr = the public address:port of the newest lane connection (empty if never connected)");
        let table = r.snapshot();
        let addrs = r.sites_pub.lock().unwrap().clone();
        let live = r
            .current
            .lock()
            .unwrap()
            .keys()
            .cloned()
            .collect::<std::collections::HashSet<_>>();
        let mut names: Vec<_> = table.sites.iter().collect();
        names.sort_by(|a, b| a.1.name.cmp(&b.1.name));
        for (k, site) in &names {
            let _ = writeln!(
                o.s,
                "udp2nlane_site_info{{site=\"{}\",addr=\"{}\",rate_mbit=\"{}\"}} {}",
                esc(&site.name),
                esc(addrs.get(*k).map(|x| x.as_str()).unwrap_or("")),
                site.rate,
                live.contains(*k) as u8
            );
        }
    }
    o.s
}

/// serve GET /metrics on `addr` forever (the same text for any path ending in /metrics; 404 otherwise)
pub async fn serve(
    addr: String,
    list: impl Fn() -> std::pin::Pin<
            Box<dyn std::future::Future<Output = (Vec<Labeled>, Option<Arc<Relay>>)> + Send>,
        > + Send
        + Sync
        + 'static,
) {
    STARTED.get_or_init(Instant::now);
    let ln = match TcpListener::bind(&addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("-metrics {addr}: {e}");
            std::process::exit(2);
        }
    };
    let list = Arc::new(list);
    loop {
        let Ok((mut c, _)) = ln.accept().await else {
            continue;
        };
        let list = list.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 2048];
            let n = match timeout(Duration::from_secs(5), c.read(&mut buf)).await {
                Ok(Ok(n)) if n > 0 => n,
                _ => return,
            };
            let req = String::from_utf8_lossy(&buf[..n]);
            let ok = req.starts_with("GET ")
                && req
                    .split_whitespace()
                    .nth(1)
                    .map(|p| p.split('?').next().unwrap_or("").ends_with("/metrics"))
                    .unwrap_or(false);
            let (status, body) = if ok {
                let (ss, relay) = list().await;
                ("200 OK", render(&ss, relay.as_deref()))
            } else {
                ("404 Not Found", "only /metrics\n".to_string())
            };
            let resp = format!("HTTP/1.1 {status}\r\nContent-Type: text/plain; version=0.0.4; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            let _ = c.write_all(resp.as_bytes()).await;
            let _ = c.shutdown().await;
        });
    }
}

/// the inode of a socket fd (the key of /proc/net/udp); None for -1 or a closed fd
fn sock_inode(fd: i32) -> Option<u64> {
    if fd < 0 {
        return None;
    }
    let mut st: libc::stat = unsafe { std::mem::zeroed() };
    (unsafe { libc::fstat(fd, &mut st) } == 0).then_some(st.st_ino as u64)
}

/// /proc/net/udp or udp6 text -> inode: drops (columns: sl local rem st tx:rx tr:when retrnsmt uid timeout inode ref pointer drops)
pub(crate) fn parse_udp_drops(text: &str, out: &mut std::collections::HashMap<u64, u64>) {
    for line in text.lines().skip(1) {
        let f: Vec<&str> = line.split_whitespace().collect();
        if f.len() < 13 {
            continue;
        }
        if let (Ok(ino), Ok(d)) = (f[9].parse::<u64>(), f[12].parse::<u64>()) {
            if ino != 0 {
                out.insert(ino, d);
            }
        }
    }
}

/// (user, system) CPU seconds of this process from /proc/self/stat
fn process_cpu() -> Option<(f64, f64)> {
    let st = std::fs::read_to_string("/proc/self/stat").ok()?;
    let rest = &st[st.rfind(')')? + 2..];
    let f: Vec<&str> = rest.split_whitespace().collect();
    let tck = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
    Some((
        f.get(11)?.parse::<f64>().ok()? / tck,
        f.get(12)?.parse::<f64>().ok()? / tck,
    ))
}
