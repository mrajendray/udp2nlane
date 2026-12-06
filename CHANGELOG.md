# Changelog

Versions `0.0.N` up to 0.0.60, then `0.1.N`; each tagged `vX.Y.Z`. New behaviour arrives behind a flag and becomes a default only with the
measurement that justifies it. Results below come from the version commits and the development notes in `.agent/`;
"netns" means the network-namespace suites in `tests/netns/`, "real link" a WireGuard + iperf3 run over an actual internet
path (a ~520 Mbit fibre line with a lossy uplink, idle RTT about 20 ms, unless stated). Where a version says both ends must
match, the wire format changed.

The project started as **udp2ntcp** (one UDP flow over N TCP lanes): a Go prototype, then the Rust port `udp2ntcp-rs`
(0.0.1-0.0.8), then `udp2ntcp` (0.0.9-0.0.25), renamed **udp2nlane** at 0.0.26 when lanes stopped being TCP-only.

## 0.1.2-capfix2 (lab build, 2026-12-06)
0.1.2-capfix plus two lab bits and an observation metric for the c3 cross-traffic fault (0.1.3-rc failed the cross gate: under a shared
buffer the drain-probe candidates carry the cross flows' queue, so c3' kept the probe rate at one per 2 s and each drain halved our rate
for 2 x queue + 2 x srtt). Off by default; no wire change.
- 2097152 (drain budget): all drain probes together at most 5 % of the last 30 s (1.5 s of planned drain time). A due probe waits,
  checking every 0.5 s. Counted in `udp2nlane_lane_cap_drains_budget_skipped_total`; drain time in `udp2nlane_lane_cap_drain_seconds_total`.
- 4194304 (drain length): drain for 2 x min(queue, max(largest lane threshold, 10 ms)) + 2 x srtt instead of 2 x queue + 2 x srtt.
- Observation, always on: per lane, `udp2nlane_lane_cap_drain_spread_seconds` (max - min raw rtt in the last drain's measuring window)
  and `udp2nlane_lane_cap_drains_settled_total` (spread within 2 x jitter + 1 ms).

## 0.1.2-capfix (lab build, 2026-12-06)
0.1.2-qtarget2 plus four cap lab bits for the wander faults (consult design "capfault"). All are off by default and added to `U2N_CAPX`
(default 464). Behaviour without them is unchanged. No wire change.
- 16384 (a1): loss arms loss-only mode only when judged after the lane's cap has opened: limited for 8 windows in a row while its
  8-window best rate grew less than 10 %. A start-up overshoot no longer trips it.
- 32768 (b1): loss-only exits when the shared queue rises above 2 x max(lowest queue since entry, 5 ms) for 3 checks in a row. Before,
  it was judged against the queue at entry, which may be the start-up overshoot.
- 65536 (c1): after an ineffective delay cut, each lane's p90 - p10 queue spread over the last 3 s becomes a floor on the rule 4
  threshold, decaying with a 10 s half-life. Path wander stops reading as our queue.
- 131072 (c2, comparison only): each further ineffective cut within 30 s doubles the delay-cut mute, at most 60 s.
- 262144 (c1', replaces c1 if it wins): the same threshold floor, but A is the p90 - p10 spread over 10 s of PATH samples: each
  window's minimum raw RTT, taken only when the lane used < 70 % of its best rate or in the window right after an ineffective
  cut. Five samples at least, otherwise A decays with a 10 s half-life. c1 (65536) measured the spread of srtt - floor, which includes
  our own queue's sawtooth: on wander its threshold rose to 44-62 ms (job 334). New metrics: `udp2nlane_lane_cap_wander_seconds`
  and `udp2nlane_lane_cap_wander_samples_total`.
- 524288 (c3): the threshold floor A is the p90 - p10 spread of the lane's last 3-8 drain-probe candidates (the min raw RTT at
  the end of a drain, our queue removed); fewer than 3 = 0. While the cap shows ineffective cuts (2 in 30 s) the drain probe may
  run every 2 s instead of every 10 s. A shows in `udp2nlane_lane_cap_wander_seconds`, the probes in
  `udp2nlane_lane_cap_drains_total`, the candidates in `udp2nlane_lane_cap_floor_candidate_seconds`.
- 1048576 (c3', with c3): the probe rate rises (one per 2 s, for 30 s) only on the probe's own evidence: a candidate that
  differs by more than 3 ms from the lane's previous one (the first one: from the floor). Guard candidates never move, so
  guard keeps one probe per 10 s. Cut effects are not judged during a drain probe or for one srtt after it, since the refill
  made cuts look ineffective (job 337: guard restores 0.5 -> 1.0 per 5 s, line queue 4.4 -> 10.4 ms).
- Lab result so far: c1 and c1' raised the guard threshold (they learn our own queue); c2 failed guard (its mute let our queue grow
  to 100-200 ms, and every cut then looked ineffective). See the consult design "capfault".

## 0.1.2-qtarget2 (lab build, not released: fails the relative wander gate in its usual mode; 2026-12-06)
0.1.2-obs plus a faster intake CoDel with UDP lanes. No wire change.
- **`-codel-interval-auto` is now on by default.** With UDP lanes and `-rtt-auto` (default on), the intake CoDel interval is max(2 x the
  largest lane RTT, 20 ms) instead of max(100 ms, 5 x RTT). CoDel answers the burst each cap cut pushes into the intake within about
  one round trip instead of five. With TCP or WebSocket lanes nothing changes. `-codel-interval-auto 0` restores 0.1.2's interval.
- `-cap-qfloor-ms MS` (default 5) stays a test knob, the floor of cap rule 4's delay threshold. It is not a recommended setting.
- **Lab (guard cell, 450 Mbit, 3 rounds):**
  - 8 streams: ping p50 33.2 -> 29.6 ms, p95 45.8 -> 41.0 ms, goodput equal (385 Mbit).
  - Server intake p90: 16 -> 9 ms.
  - 1 stream: goodput equal (395 vs 393 Mbit), p95 lower in every round.
- **The trade, stated plainly.** On a drifting path with a single flow (lab wander cell: 130 Mbit, 3 MB buffer, jitter + wander),
  0.1.2 and this build both land in one of two cap modes:
  - **Loss-only with the line buffer full:** about 110 Mbit at 175-215 ms.
  - **The cap holding the queue:** 40-58 Mbit at 40-65 ms.
  This build lands in the second mode more often (5 of 6 arms against 2 of 6). It catches the flow's start-up burst at the intake, so the
  cap no longer mistakes it for cross traffic. Delay is lower, and single-flow goodput on such paths is in the cap's hands until the cap
  faults behind both modes are fixed (planned for 0.1.3).

## 0.1.2-qtarget (lab build, 2026-12-06)
0.1.2-obs plus two test knobs for the latency budget of 0.1.3 (both default to today's behaviour; no wire change):
- `-codel-interval-auto 1`: with UDP lanes and `-rtt-auto` (default on), the intake CoDel interval is max(2 x the largest lane
  RTT, 20 ms) instead of max(100 ms, 5 x RTT), so CoDel answers a burst (as each 20 % cap cut pushes into the intake) within
  about one round trip instead of five.
- `-cap-qfloor-ms MS` (default 5): the floor of cap rule 4's delay threshold, max(MS, 2 x jitter): the standing line queue the
  cap tolerates before a delay cut.

## 0.1.2-obs (prerelease, 2026-12-06)
Observability for 0.1.3, plus two startup changes. No wire change: a 0.1.2-obs end talks to a 0.1.2 end.
- **Cap (A1):** per lane, `udp2nlane_lane_cap_lane_cuts_total{kind=delay|loss|shared}`, `_lane_restores_total`,
  `_floor_hits_total`, and the gauges `udp2nlane_lane_cap_delay_muted`, `udp2nlane_lane_cap_at_floor`,
  `udp2nlane_cap_loss_only`; the far end of each lane as `udp2nlane_lane_remote_info{remote_ip}` and
  `udp2nlane_lane_remote_port` (the port is the value, so a re-dial makes no series).
- **Health (A2):** `udp2nlane_lane_state` (0 down, 1 dialing, 2 up, 3 resting, 4 parked); the client's transport fallback
  (`udp2nlane_transport_level`, `_best_level`, `_fallbacks_total`, `_probes_total{result}`, `_next_probe_seconds`);
  `udp2nlane_socket_drops_total` (kernel drops on this process's own UDP sockets only, from `/proc/self/net/udp{,6}`);
  `udp2nlane_worker_busy_seconds_total{worker}` and `udp2nlane_workers`.
- **Intake (A3):** `udp2nlane_intake_queue_peak_bytes` and `iq_peak=` in the stats line **now mean the peak over the last
  5-10 s** (they were the peak since start and never decayed, so one stall showed forever); the since-start value is
  `udp2nlane_intake_queue_peak_bytes_total_max`. New: `udp2nlane_intake_sojourn_max_seconds` (longest intake wait over
  5-10 s; one relaxed atomic per dequeued datagram, the only per-packet addition). The intake cap check is one atomic
  step, so concurrent callers can no longer push the queue a few datagrams past its cap.
- **Workers (D12):** with neither `-threads` nor `TOKIO_WORKER_THREADS`, the count is chosen at start: 1 on x86;
  on other arches **2 from 4 cpus up** (a Pi 4 went 146 -> 195 Mbit with two), else 1 (a 2-core router keeps a core
  for WireGuard). x86 and 2-core routers do not change; **aarch64 hosts with 4+ cpus now default to 2 workers**.
  `-threads` still wins, then `TOKIO_WORKER_THREADS`; **an invalid `TOKIO_WORKER_THREADS` (not a number, or 0) now falls
  to the auto rule instead of to 1**. `udp2nlane_workers_auto` is 1 when the rule chose.
- **Startup line:** client and server print one line at start: version, commit, worker count and where it came from
  (`[start] udp2nlane 0.1.2-obs (...) client: 2 workers (auto: aarch64, 4 cpus)`).
- **Wrong-build warning (D11):** a static musl build on a kernel whose vDSO has no DT_HASH (GNU_HASH only, e.g. Ubuntu's
  raspi kernels) prints one warning at start: clock reads are system calls there, use `udp2nlane-aarch64-gnu`. No
  behaviour change; gauge `udp2nlane_vdso_clock_fast`.
- **Comment:** the cap-rule field's comment said the default was 2; it is 4.

## 0.1.2 (2026-12-06)
0.1.1 plus the 0.1.1 prereleases (weightfix, 3fix, burstfix, paceoff, clockfix, clockcut, monoclock), described one by one
below. No wire change. Not in it: the lane cap ceiling without `-rate-total` (3fix's third fix) and the cap trap change; both
stay in the backlog.
- **Scheduler:** UDP lanes under the lane cap are exempt from the `-lane-weight` penalty (0.1.1-weightfix).
- **UDP lanes:** packet numbers are ordered as serial numbers across the u32 wrap (0.1.1-3fix); writer pacing
  (`-lane-pace 1`, runs of at most 8 at 1.25 x the lane cap) is available and off by default (0.1.1-burstfix, 0.1.1-paceoff).
- **Sockets:** `-udpbuf` is read back, with one warning when the kernel granted less, and the gauge
  `udp2nlane_socket_rcvbuf_bytes` (0.1.1-3fix).
- **Clock:** fewer clock reads per datagram and about a quarter of the idle wakeups (0.1.1-clockcut); the lane clock is
  monotonic, so a wall-clock step no longer moves RTT samples or death timers (0.1.1-monoclock).
- **Builds:** a third release binary, `udp2nlane-aarch64-gnu`, for aarch64 hosts with glibc, where the static musl build reads
  the clock by syscall (0.1.1-clockfix).
- **Docs:** Pi-class aarch64 hosts need `-threads 2` above about 150 Mbit (a Pi 4: 146 Mbit with one worker, 195 with two;
  three gave no more and cost about 10 % more CPU per MB); the client and server how-tos say which binary to take.
- **Checks:** fmt, clippy (x86_64 and aarch64-musl), 66 unit tests, the loopback integration test on all four transports.
- **Lab gates** on 702b37ff (the code of this release apart from one comment line; only docs changed after it):
  - Guard: 386 Mbit, T3 (p50 33.5 ms, p95 43.5 ms, +13.4 ms to raw).
  - Upload then download: 384 Mbit, T3 (+12.9 ms).
  - Faults: 18 of 18.
  - Cross traffic: a carried limit, not worse than 0.1.0 (paired +34.8 +- 46 Mbit against the 0.0.59 build); p50 over plain
    WireGuard, as in every build.
  - Wander: a carried limit. Three interleaved pairs against the 0.0.59 build:
    - goodput 64 / 69 Mbit against 83 / 86 (W15 / W40);
    - p50 42 / 69 ms against 81 / 188;
    - p95 257 / 223 ms against 199 / 322.
- **Compatibility:** no wire change; interoperates with every 0.1.1 prerelease, 0.1.1, 0.1.0 and 0.0.60.

## 0.1.1-monoclock (2026-12-05, prerelease)
0.1.1-clockcut with a monotonic lane clock; no wire change.
- **The lane clock no longer follows the wall clock.**
  - **What:** every time the tool measures locally runs on a monotonic clock (CLOCK_MONOTONIC on a fixed base) instead of
    the wall clock. That covers datagram send times, RTT samples and ack delays, the no-ack and silence death rules, probe
    timers, the pacer, CoDel at the intake, the re-dial rule, the transport fallback, the lane-state counters, and the session and
    device-socket expiry. The fixed base keeps every "never / long ago" rule right on a host that booted seconds ago, and needs
    no real-time clock. Only the server's 10 s handshake cookie slot and the peers-file check still read wall time.
  - **Why:** a wall-clock step (NTP, or a router's first time sync after boot) moved every stored time stamp against the
    clock. An hour forward declared a lane dead by the no-ack rule and gave hour-long RTT samples; a step back made intervals
    negative.
  - Hardening: the reorder task's rate-window timer can no longer spin if it ever fires before the window has closed.
- **Checks:** fmt, clippy, unit tests (one new: the wall clock set an hour ahead and an hour back while a datagram waits for its
  ack changes neither the RTT sample nor the death judgement through the real ack path, and the same sequence stamped with wall
  time fails), the loopback integration test on all four transports. Not run through the full gates, which come with 0.1.2.
- **Compatibility:** no wire change (no time crosses the wire; the ack delay is sent as a difference); interoperates with every
  0.1.1 prerelease, 0.1.0 and 0.0.60.

## 0.1.1-clockcut (2026-12-05, prerelease)
0.1.1-clockfix with fewer clock reads; the same rules, timeouts, rates and pacing; no wire change.
- **Fewer clock reads per datagram, and far fewer when idle.**
  - **What:** the reorder task's 2 ms tick runs only while a frame is held or a lane-end window is open. Idle, it waits for a
    frame, a lane end (now signalled, so the window starts when the lane ends instead of at the next tick) or the close of the
    1 s rate window. The datagrams of one receive batch and of one dispatcher wake share one clock reading, made stale by
    anything that waited (and in the dispatcher every 16 datagrams): the intake stamp, the CoDel sojourn, the token bucket, the
    lane's receive time, ack and RTT stamps, and the reorder hold times. The UDP lane writer reads the clock 2-3 times per batch
    instead of about 10 (once more per frame its gather wait brings).
  - **Why:** where the vDSO is missing, every clock read is a system call (0.1.1-clockfix). Where it works, the reads cost
    little, but the idle tick still woke every session 500 times a second.
  - **Effect** (loopback, UDP lanes, 4 lanes, 1200-byte datagrams, `clock_gettime` counted per process with an LD_PRELOAD
    counter): idle, about 5,550 reads per second per side before and about 1,240 after (the rest is the lane cap loop and the
    TCP_INFO poll). Per datagram at 10 kpps: client 14.5 -> 12.6, server 5.5 -> 3.5; at about 38 kpps: client 11.7 -> 8.2,
    server 6.9 -> 5.1. Most of what remains is the async runtime's own reads per wake.
  - **Small differences:** a time stamp can be early by the microseconds it takes to handle the rest of a batch; after an
    idle spell the 1 s reorder rate window starts at the first frame (it only sizes the reorder buffer, which only grows).
- **Checks:** fmt, clippy, unit tests (one new: the token bucket at an earlier reading refills nothing and keeps its clock), the
  loopback integration test on all four transports. Not run through the full gates, which come with 0.1.2.
- **Compatibility:** no wire change; interoperates with every 0.1.1 prerelease, 0.1.0 and 0.0.60.

## 0.1.1-clockfix (2026-12-05, prerelease)
0.1.1-paceoff plus a glibc build for aarch64 hosts; no code change, no wire change.
- **New release asset `udp2nlane-aarch64-gnu`** (aarch64-unknown-linux-gnu, dynamically linked against glibc 2.34 or newer).
  - **What:** a third binary next to `udp2nlane-x86_64` and the static musl `udp2nlane-aarch64`. Use it on aarch64 hosts with
    glibc (Raspberry Pi OS, Ubuntu); routers keep the static musl build. See [router build](docs/howto/router-build.md).
  - **Why:** on a Raspberry Pi 4 under Ubuntu (kernel 7.0.0-1024-raspi) the musl build made about 48,600 `clock_gettime`
    system calls per second during a 143 Mbit upload (92 % of its system calls, about 6,000 per second idle), and the kernel
    entry and exit cost much there (software PAN). That kernel's vDSO has only a GNU hash table; musl's vDSO lookup needs
    DT_HASH and falls back to the syscall, glibc reads either. The OpenWrt 6.12 router vDSO has both, so musl gets the vDSO there.
- **Checks:** fmt, clippy, unit tests; the gnu binary's `file` and the glibc symbol versions it needs (highest GLIBC_2.34).
  Not run through the full gates, which come with 0.1.2.
- **Compatibility:** no wire change; interoperates with every 0.1.1 prerelease, 0.1.0 and 0.0.60.

## 0.1.1-paceoff (2026-12-04, prerelease)
0.1.1-burstfix with the writer pacing off by default; no wire change.
- **Writer pacing is opt-in: `-lane-pace 0|1`, default 0.**
  - **What:** the UDP lane writer is again the 0.1.1-3fix one by default: trains of up to 32 datagrams. `-lane-pace 1` turns
    on the burstfix pacer (runs of at most 8 spaced at 1.25 x the lane cap). The flag replaces the lab switch `U2N_CAPX` bit
    131072. The pacing metrics stay; they read 0 while the pacer is off.
  - **Why:** on a real path pacing gained nothing, and it costs sender CPU: a Pi 4 sender ran its single worker at a full core.
    In a loopback bench with one worker the paced writer used 23-90 % more CPU per MB than the unpaced one.
- **Checks:** unit tests, incl. one that the default writer sends trains of 32 with the cap rule on and `-lane-pace 1` spaced
  runs of 8 or fewer. A loopback CPU bench (one worker) of the same writer code on 0.1.2-dev: the default writer costs what the
  unpaced writer did, within 4 %, at 100, 200 and 400 Mbit. Not run through the full gates, which come with 0.1.2.
- **Compatibility:** no wire change; 0.1.1-paceoff, 0.1.1-burstfix, 0.1.1-3fix, 0.1.1-weightfix, 0.1.1, 0.1.0 and 0.0.60
  interoperate.

## 0.1.1-burstfix (2026-12-04, prerelease)
0.1.1-3fix plus pacing of the UDP lanes; no wire change.
- **Writer pacing for UDP lanes.**
  - **What:** while the lane cap runs, a UDP lane's writer sends runs of at most 8 datagrams spaced at 1.25 x the lane's cap,
    where it used to drain its queue in back-to-back trains of up to 32 (one GSO message at the NIC's line rate). Waits use a
    per-lane timerfd (sub-millisecond); the run is stamped after the wait, so RTT samples, loss judgements and the probe
    timer do not count pacer time. Acks, keepalives and fast-path frames are charged but never wait; retransmits are paced
    like new data (a long tail-probe repair is spread instead of sent in trains). No pacing while the cap rule is off. New
    metrics `udp2nlane_lane_udp_pace_waits_total`, `_pace_wait_seconds_total`, `_pace_coarse_total` and the gauge
    `_pace_run_max` (the longest run in the last second).
  - **Why:** on a real path, loss followed the burst size, not the rate: plain UDP at 195 Mbit lost 1.7 % smooth, 6.3 % in
    bursts of 32 and 9.8 % in bursts of 128; at 65 Mbit 0.27 % smooth against 6.5 % in bursts of 32. The lanes judged 2-9 %
    loss there, which drove the loss cuts and the loss-lock starvation.
  - **Test:** the pacer's arithmetic (spacing at the rate, no saved credit, urgent runs never wait, run limits) and the writer
    on loopback: a 64-datagram backlog leaves as 8 runs of 8 over 5.4 ms (unpaced: one train of 64).
- **Checks:** unit tests (incl. a loopback test of spaced runs); the lab's short pacing job on a 64 KB-buffer path (job 315,
  60 s cells, the paced writer against the unpaced one on one build): goodput 169/182 against 107/111 Mbit, longest run 8
  against 33 datagrams, bottleneck drops 4-5x lower; sender CPU +35-45 %; judged loss per frame unchanged in that model. Not
  run through the full gates, which come with 0.1.2.
- **Compatibility:** no wire change; 0.1.1-burstfix, 0.1.1-3fix, 0.1.1-weightfix, 0.1.1, 0.1.0 and 0.0.60 interoperate.

## 0.1.1-3fix (2026-12-04, prerelease)
0.1.1-weightfix plus two small fixes; no wire change.
- **Packet-number wrap on UDP lanes.**
  - **What:** packet numbers are ordered as serial numbers (RFC 1982) where the receiver records them and where the sender
    reads an ack, and the range of the acked/lost counters is a wrapping distance. Unchanged away from the wrap.
  - **Why:** after 2^32 datagrams on one lane connection (about 5.5 days at 9 thousand a second) every ack read as older than
    the last one and was ignored, so the lane died by the 2 s no-ack rule and re-dialled.
  - **Test:** the order and the counter range across the wrap, the receiver across the wrap, and an ack through the real path
    across the wrap (it fails on 0.1.1).
- **`-udpbuf` read-back and warning.**
  - **What:** after setting a UDP socket's buffers the tool reads SO_RCVBUF back and, if the kernel granted less than asked,
    prints one warning per process (`warning: -udpbuf asked N bytes, the kernel granted M (net.core.rmem_max = X): raise
    net.core.rmem_max and net.core.wmem_max, see docs/handbook/limits.md`). New gauge `udp2nlane_socket_rcvbuf_bytes`
    (`socket="local"` per session, `socket="lane"` per client UDP lane): the grant as the kernel reports it.
  - **Why:** the kernel caps the buffers at `net.core.rmem_max` / `wmem_max` without a word; on a live site `-udpbuf` asked
    4 MiB, got 416 KB, and 9,418 datagrams were dropped before anyone noticed.
  - **Test:** the warning condition and text as a pure function (that case, a full grant, nothing asked, unreadable), and the
    read-back on a local socket.
- **Checks:** unit tests; the faults gate passed on 1874eb4, which contains both fixes; not run through the full gates, which
  come with 0.1.2.
- **Compatibility:** no wire change; 0.1.1-3fix, 0.1.1-weightfix, 0.1.1, 0.1.0 and 0.0.60 interoperate.

## 0.1.1-weightfix (2026-12-04, prerelease)
One scheduler change for the UDP lanes; no wire change.
- **What:** UDP lanes under the lane cap are exempt from the `-lane-weight` penalty. TCP and WebSocket lanes, and UDP lanes in
  a session without the cap, keep it.
- **Why:** the penalty starved a healthy UDP lane of data for 3-17 s after a retransmit burst (seen on a 300/300 fibre site on
  0.1.1: a starved lane in 41 % of the seconds of a 300 s download, the lane's cap healthy). Under the cap the cap already
  reacts to the lane's loss and delay, and the repair resends its loss.
- **Lab numbers:**
  - Job 278 (loss model: a 3 % loss step on one lane at a time), 0.1.1-weightfix against 0.1.1: 0 % against 65 % starved,
    goodput 252/251 against 250/250 Mbit, ping p95 115/112 against 160/169 ms.
  - Job 279 (wander model: smooth per-lane delay wander), 0.1.1-weightfix against 0.1.1: 175/157 against 180/166 Mbit, ping
    p50 74.8/75.6 against 74.7/74.5 ms.
- **Metrics** (no behaviour change): `udp2nlane_lane_cap_weight`, `udp2nlane_lane_cap_restores_total`,
  `udp2nlane_lane_cap_loss_percent` and `udp2nlane_lane_cap_growth_limited` (see `docs/howto/metrics.md`).
- **Checks:** unit tests (57) and the lab's loss-model confirmation on this code (job 288, build d60391c, which differs only
  in the version text: the default against the old weight rule, 0 % against 37/30 % starved lane-seconds, 250/250 against
  246/246 Mbit, ping p50 71/71 against 99/95 ms, p95 113/121 against 188/181 ms; all cells valid). Not run through the full
  release gates, which come with 0.1.2.
- **Compatibility:** no wire change; 0.1.1-weightfix, 0.1.1, 0.1.0 and 0.0.60 interoperate.

## 0.1.1 (2026-12-04)
One bug fix in the UDP lanes; no wire change.
- **What:** a UDP lane that had been idle (everything acknowledged) for more than 2 s was declared dead on its first send. The
  no-ack death rule counted from the last ack that arrived, so the keepalive or the first new frame after the pause made the
  lane look 2 s overdue on the send loop's next wake, before its ack could return.
- **Effect seen** (a live link at light load, 2026-12-04): lanes re-dialled about every 15 s on quiet lanes (9 reconnects in
  125 s, each in the second an idle lane sent one datagram; two lanes lived a median of 15 s), frames handed over to other
  lanes late, and session-wide fallbacks to TCP (all 10 followed two lane deaths within seconds).
- **The fix:** the rule counts from the later of the last ack and the first datagram sent after it, as the ack-gap histogram
  already did; a lane is dead when ack-eliciting datagrams are outstanding and none was acknowledged for 2 s since the first
  of them. The 20 s silence rule is unchanged. Unit tests for the rule and a test through the real send loop (it fails on 0.1.0).
- **Compatibility:** no wire change; 0.1.1, 0.1.0 and 0.0.60 interoperate.

## 0.1.0 (2026-12-04)
The first release meant to be used. The code is 0.0.60's: wire version 1, so 0.1.0 and 0.0.60 work together. Only the version
and the documents changed (`git diff v0.0.60 v0.1.0 -- src` shows one added unit test).
- **Defaults** frozen against the production recipes (home: 4 UDP lanes with automatic transport; router: 2 UDP lanes,
  `-hedge 0`; fibre line with a UDP police: TCP lanes with `-rate-total`), unused flags and the experimental rate law removed,
  lane GSO on, the tail repair on (0.0.58) with the spurious-repair fix (0.0.60), the re-dial wait and floor on and the intake
  split (0.0.59), command-line hygiene, handbook and how-tos checked against the code.
- **Lab gates** (the same source, build a8e93cb, which differs from 0.0.60 only in its version; jobs 252-262,
  `.agent/measurements/`): guard 388 Mbit T3 (p50 31.8, p95 39.5 ms), up-then-down 388 Mbit T3 (p50 31.5, p95 39.6), faults
  18 of 18 on UDP and TCP lanes, stall rounds PASS (job 256: 5 stall seconds in 36 runs, gate 11 or fewer). Cross traffic and
  wander fail their bars as on 0.0.59 (known limits).
- **Router round on this code** (lab job 269, two-core 5G router, 8 streams down): 238 / 231 Mbit against plain 335-358 at a
  p50 65-78 ms above plain, below the latency bar's T3 floor; with a fixed server rate `-rate-total 220` (job 242) p50 +5.8 ms.
  Shipped as a known exception on the maintainer's decision, with the rate cap as the router recipe.
- **Production (informational, not a gate):** a home fibre site to the data-centre relay on TCP lanes carried one cubic stream
  at 354 Mbit with a loaded ping p50 of 19.6 ms against an idle 19.8 ms (2026-11-17). The same site, since on 4 UDP lanes, ran
  15.5 days without a wire mismatch; two of its four lanes re-connected 75-109 times a day against 7-9 for the others, without
  the weak-lane re-dial rule (8 re-dials in total), cause not yet known. A 300/300 fibre site at 56 ms on 3 UDP lanes
  carried 200 Mbit over a 300 s download against 306 for plain TCP (4 streams), with one lane starved by the cap trap in 24 %
  of the seconds; TCP lanes there gave 264 Mbit at a loaded p50 34 ms above the idle tunnel ping. Two setup lessons went into the docs: `net.core.rmem_max` clamps `-udpbuf`, and a LAN gateway that
  hairpins the tunnel's traffic drops it under load (route the tunnel subnet to the tunnel host directly).
- **New known limits** (`docs/handbook/limits.md`): the router latency on this code, the UDP lane cap trap, the silent
  `-udpbuf` clamp.
- **Versions from here:** a minor version (0.2.0) marks a wire-format change, a patch version (0.1.1) does not.
- **Open after 0.1:** the UDP lane cap trap and the router delay excess (the delay cut, the growth clamp and the level-up to the session mean, `.agent/release/standing-queue-cap-delay-cut.md`), cap observability counters, the goodput under wandering delay (the held-cut state) and the two states under cross traffic (a cap that
  follows the line), needless re-dials (judge the lane by the direction that carries the data), `-lane-reorder-adapt` (its real
  test is the 5G router), the in-kernel data path for small routers, the bimodal single flow at 130 Mbit, a UDP-police
  detector, FEC behind a flag, per-listener `-behind-proxy`, and a once-printed warning when the bad-tag count rises steadily on a lane (a peer on another version).

## 0.0.60 (2026-11-11)
Both ends must be this build: the UDP lane's wire format changed (ack block 136 bytes, wire version 1).
- **Spurious tail repair fix:** the tail repair's probe judges its two oldest stored datagrams first and the rest of its run (up to `-lane-probe-run`) only after one more evidence interval without an advancing ack; the ack window grows from 256 to 1024 packet numbers (ack block 40 to 136 bytes). On the home fibre line the copies fell from 11-15 % to 0.1-0.2 % of the frames received (job 252, `.agent/measurements/real-link.md` section 23). Per-rule loss-judgement counters, two ack-gap histograms and the attribution switches `-lane-slid-repair` and `-lane-probe-run` came with it.
- **Wire version 1:** the UDP lane's HELLO carries a wire version; a server of another build refuses with a message and counts it (`udp2nlane_udp_wire_mismatch_total`), the client stops with "wire version mismatch ... both ends must be the same udp2nlane build". Any later change of the datagram, the ack block or the handshake bumps it.
- **Command line:** `-h` / `--help` list every flag with its default, bad values and missing values are errors, one boolean parser, `-udpbuf` help states its rule (4 MiB with the intake delay on, 1 MiB with `-intake-delay 0`, an explicit value wins), a congestion control that cannot be set is a warning.
- **Gates (binary a8e93cb, sha256 3ef2b495...):** stall rounds PASS (job 256, on the preceding build: 5 stall seconds in 36 runs, gate 11 or fewer), guard 388 Mbit T3 (p50 31.8, p95 39.5 ms), up-then-down 388 Mbit T3 (p50 31.5, p95 39.6), faults 18 of 18 on UDP and TCP lanes. Cross traffic (paired difference -20.2 +-34.2 Mbit over 8 rounds, bar -18.6) and wander goodput (70 and 95 Mbit against TCP lanes 114 and 104) fail their bars as the 0.0.59 tag build did: known limits, `docs/handbook/limits.md`.
- **Known limits of this release:** UDP lanes carry about 20 ms more median delay than TCP lanes at the same goodput on the fibre line (job 252); needless re-dials; the two states under cross traffic; the router's lane ceiling.

Details of the steps (what, why, result):

### wire version
- **What:** the UDP lane's HELLO carries a two-byte wire version (the HELLO's padding; 1 = the datagram layout of this build) and the signed handshake transcripts bind it. A server that gets a HELLO naming another version answers a 7-byte refusal, counts it (`udp2nlane_udp_wire_mismatch_total`) and logs it at most once per 10 s; a client that gets the refusal stops with "wire version mismatch: the server speaks N, this client M: both ends must be the same udp2nlane build" (and counts it). A client of this build against an older server fails the signature and says so ("no ACCEPT (a wrong key, or a server built from another udp2nlane version ...)").
- **Why:** a wire change (the ack block of the 1024-packet window) between two builds used to show only as the bad-tag counter climbing and lanes that re-dial every two seconds; with the tag near, every later wire change needs a defined failure.
- **Result:** handshake only, no change to datagrams after it; 52 unit tests with the fix merged (4 new: the message helpers, and match, mismatch and a refused client through a real server on loopback). Both ends must be this build (the HELLO of an older build reads as an unknown version).
- **Rule:** bump `WIRE_VERSION` (src/ulane.rs) with any change of the UDP lane datagram, the ack block or the handshake; two builds of different versions refuse each other at the first datagram.

### duplicate retransmits: 1024-packet ack window
- **What:** the UDP lane's ack window grows from 256 to 1024 packet numbers (the ack block from 40 to 136 bytes). **Both ends must match** (the wire format changed).
- **Why:** with the probe bounded, the residual copies on the fibre line are datagrams that slid out of the 256-packet window across an ack gap of more than about 29 ms (a tenth to a third of a percent of them really lost, the rest delivered); 1024 packets tolerate about 117 ms at 9 thousand datagrams per lane per second.
- **Result:** a full-size WireGuard frame no longer fits beside an ack block above 1,292 bytes (was 1,388), so its ack goes as a datagram of its own at the end of the batch; 52 unit tests with the fix merged (the window tests moved to the new size, one new). Merged to main; the lab rounds on the merged build are pending (`.agent/release/spurious-fix.md`).

### duplicate retransmits: probe on evidence
- **What:** the tail repair's probe judges only its two oldest stored datagrams at first; the rest of the run (up to `-lane-probe-run`, 512) is judged only if no ack has advanced for one more srtt x 9/8 + 5 ms after that probe; an ack that advanced in between resets and the packet and time thresholds judge what is left. The sender's ack gap histogram counts only while ack-eliciting datagrams are outstanding.
- **Why:** on the fibre line the probe's run judged 65-84 % of all datagrams judged lost, and 99.8 % of the spurious retransmits seen came from it (job 247).
- **Result:** sender only, no wire change; 52 unit tests with the fix merged (2 new). Merged to main; the lab rounds on the merged build are pending (`.agent/release/spurious-fix.md`).

### duplicate retransmits: instrumentation
- **What:** per-rule counters for the UDP lane's loss judgements (packet threshold, time threshold, the first two of a probe, the rest of a probe's run, slid out of the ack window): datagrams and frames judged, frames retransmitted, and the datagrams that turned out spurious; two ack-gap histograms (the sender's, between acks that advanced, and the receiver's, between the acks it emitted); two attribution switches, `-lane-slid-repair` and `-lane-probe-run`, whose defaults are today's behaviour.
- **Why:** 92-98 % of the retransmits of a fibre-line download arrive as copies; which rule makes them is not separable from the counters of 0.0.59 (`.agent/release/spurious-fix.md`).
- **Result:** counters and two defaults-unchanged flags, no change of behaviour; 45 unit tests (2 new, 1 extended).

### command-line hygiene
- **What:** `udp2nlane -h`, `--help` and `help` (also after `client` or `server`) print every flag with its value, default and meaning; the defaults are read from the same initialiser the program starts with, and a unit test fails when the table, the parser's flags and the initialiser drift. A value that does not parse (`-lanes x`, `-wait x`, `-batch x`, ...) stops with exit code 2 and `bad value for -NAME` instead of falling back silently (the fallback was often not the default: `-lanes x` ran 8 lanes, `-lane-weight x` ran 0). A flag with no value, or whose value starts with `-`, is an error (`-lossless -lanes 4` used to read `-lanes` as the value of `-lossless`). `--threads N` is read like `-threads N`. Booleans: `1` and `0` keep their meaning for every flag, and `true`/`false`/`on`/`off` are accepted for all of them; anything else is an error. Before this, `-behind-proxy`, `-lane-gso`, `-lane-gro` and `-lane-cap` read every value but `0` as on, and `-udp-gso`, `-hedge`, `-lossless`, `-lane-rest`, `-lane-redial`, `-rtt-auto`, `-udp-wait-auto`, `-lane-tail-repair`, `-lane-reorder-adapt`, `-lane-redial-wait` and `-lane-redial-floor` read every value but `1` as off (`-udp-gso true` was off, `-lane-gso true` was on). A congestion control that cannot be set (`-cc bbr` as an unprivileged user on a stock kernel) is a warning printed once and the lanes use the system default, no longer a stop.
- **Why:** a newcomer's dry run of the README on a fresh clone met all six: no way to list the flags, silent fallbacks, two ways to read a boolean, `--threads` ignored, a flag swallowing the next one, and the BBR stop.
- **Result:** parser and help only, no lane code; 43 unit tests (5 new).
- `-h` says what `-udpbuf` does by default: 4 MiB while the intake delay is on (the shown default), 1 MiB with `-intake-delay 0`, an explicit value wins; no behaviour change.

## 0.0.59 (2026-11-10)
- **Gates (binary built from the tag commit):** guard 389 Mbit (p50 31.7 / p95 39.2 ms), up-then-down 389 Mbit (p50 31.0 / p95 39.8), faults 18/18, wander below the goodput bar as in 0.0.58 (known open item), cross traffic: over 18 paired rounds against 0.0.58 the pooled ratio to TCP lanes was 0.86 against 0.925, but the gate template put the new build in the weak slot after the plain-WireGuard arm in 12 rounds against 6; slot-matched medians were not behind (after plain 152.5 against 148.5 Mbit, after TCP 193 against 173). Six more rounds with a 10 s idle gap between arms (after the tag) brought the pool to 24 paired rounds: the builds are indistinguishable (means 156.8 and 156.0 Mbit, wins 12 and 12), low cells occur in both (0.0.59 4, 0.0.58 3 of 24), somewhat more after the plain arm (5 of 24 against 2 of 24, not significant), and the gap did not remove them; the tag message says 'only after the plain arm', which the 18 rounds showed and the 24 do not. Known limits of this release: the needless re-dial and the cross-traffic low state, see `docs/handbook/limits.md`.

- Intake delay default by lane type: 2 ms for TCP and WebSocket lanes, 5 ms when UDP lanes are used (an explicit `-intake-delay` wins).
- **Re-dial hand-over no longer costs frames:** `-lane-redial-wait` (default 1): when a lane ends, the reorder wait for every gap that opens within three waits of it is doubled once. Real line, 24 interleaved runs: 0 skipped frames after 13 re-dials, against 750 skipped frames in 4 re-dials of 0.0.58 in the same pass. `-lane-redial-floor` (default 1): the re-dial rule's median term is at least the mean recent share of the lanes and 0.5 %, and a lane is parked after three re-dials within two minutes (was five minutes). A truly bad lane (3 % loss on one lane) is still re-dialed exactly once per run in the lab.
- Experimental flag `-lane-reorder-adapt 1` (off, not recommended yet): a UDP lane whose judged-lost datagrams turn out more than 20 % spurious raises its time and packet thresholds. A router on 5G showed 23-34 % spurious retransmits; in the lab's reordering path (about 2 judged losses per second per lane) four variants did not lower the spurious share (66-81 % off against 70-86 % on, goodput unchanged), so it ships off and the 5G router round is its real test. It moves the sweep and tail thresholds, not the slid-out-of-window rule nor the probe's firing time, which the router rounds point to as the main source of duplicate retransmits (`.agent/release/spurious-plan.md`); it stays experimental.
- The hand-over line now lists the queue depths of the lanes that receive the frames.
- New gauges `udp2nlane_lane_cap_rtt_slot_00_seconds` ... `_11_seconds` and `udp2nlane_lane_cap_rtt_slot_index`: the twelve 5 s slot minima of the raw ack RTT the cap floor is built from, so the floor's inputs can be read in any round (no behaviour change).
- **What:** the client logs every lane state change on stderr: `[lane] lane N: dialing ADDR (attempt K)`, `connect or handshake failed on TRANSPORT ADDR: REASON (attempt K, next try in X ms)`, `up on TRANSPORT`, `down after S s on TRANSPORT[: REASON]`; the dialing and failed lines are limited to one per 10 s per lane after the first two attempts. The existing `udp2nlane_lane_up` gauge reports the state per lane.
- **Why:** a lane that could not connect was silent. A router client against a server that never answered logged only stats lines (`delivered=0`, `lane_share L0=- L1=-`), so a blocked path, a server bound to another address and a key mismatch looked identical.
- **Result:** against a port nothing listens on the client prints `no answer to HELLO (udp blocked, or not a udp2nlane server)`; against a loopback server it prints `up on udp` and `udp2nlane_lane_up` reads 1.

## 0.0.58 (2026-11-09)
- **What:** `-lane-tail-repair` is on by default (`0` switches it off): a probe timeout judges every stored datagram older than srtt x 9/8 + 5 ms lost together (at most 512) instead of probing two, and a datagram that slid out of the 256-bit ack window unjudged is judged lost and repaired instead of freed. New counters `udp_send_eagain`, `udp_send_short`, `udp_send_err`. The test script gets `BURST=MS:EVERY`, `REORDER=PCT` and the raw-line inputs of the latency bar. **Intake unchanged** (5 ms): a 2 ms target lowers the p50 by about 2.7 ms on UDP lanes but its stall seconds are not shown to stay at the current level (pooled 14 in 28 runs against 5 in 30), so it stays an option. **Rejected:** a shorter first probe (`-lane-pto-fast`: 37 % more spurious retransmits on a wandering delay, about 90 % more under 5 % reordering, one run with 710 skipped frames) and a 120 ms bounded reorder wait as a default (more skipped frames, no p95 gain beyond the noise).
- **Why:** the real line showed stall seconds (more than 20 skipped frames in one second) in a large share of the UDP download runs: a burst tail loss that nothing repaired in time, and frames that slid out of the ack window unjudged.
- **Result:** pooled stall rate 0.64 -> 0.17 per run (9 stall seconds in 14 runs before, 5 in 30 after); the residual is about one stall second per 6 runs, 100-600 frames each, with the line clean. Lab burst (10 ms loss on all four lanes every 3 s): p95 about 500 -> 54 ms, 0 skipped, goodput 98.5 % of the no-burst run. Gates on build 0.0.58dev4 (same source): guard 389 Mbit T3 (p50 31.8, p95 39.6); up-then-down 389 Mbit T3; fault suites 18/18. Cross traffic: no regression against 0.0.57 in paired rounds (median ratio to TCP lanes 0.88 against 0.71); the absolute 0.95x bar rests on the TCP-lane arm's swing (94-230 Mbit) and is not met by either build in the repeat. Latency under a wandering delay is the open point (reported, not a gate).

## 0.0.57 (2026-11-09)
- **What:** `-lane-gso` defaults to 1 (UDP lanes send runs of equal-size datagrams as one UDP_SEGMENT message; the code falls
  back for good when the kernel refuses it, `-lane-gso 0` switches it off). Removed: the experimental rate law 4 and
  `-delay-target`, `-lane-retx-cap`, `-rcvlowat`, `-poll` (now a 25 ms constant), `-test-rest`, lab mask bit 32 and the
  `retx_capped` metric. The code is formatted and clippy-clean (`-D warnings`, now a blocking CI job).
- **Why:** on a 2 vCPU host UDP lanes carried 0.67-0.70x of TCP lanes because the receiver got one datagram per message;
  with sender GSO it gets 8.8 and the lanes reach TCP-lane level. The removed flags had no test, no recipe and no measurement
  that supports them.
- **Result (netns, five gates on one build, 0.0.57 sha256 68943d1e):** guard 389 Mbit, p50 31.5 / p95 39.2 ms, 613 cuts;
  cross traffic first run UDP 187 / 135 against TCP lanes 201 / 151 (0.93x / 0.89x, below the bar), repeat in three paired
  rounds UDP 0.0.57 / TCP lanes 1.44 / 2.03 / 1.65 and 0.0.56 / TCP lanes 1.53 / 2.70 / 1.45; up-then-down 390 Mbit
  31.0 / 40.5 ms; wander 15 / 40 UDP 109 / 106 Mbit against TCP lanes 114 / 112 (p50 144 / 137 ms against plain 141 / 166);
  fault suites 18/18; 36 unit tests. 2 vCPU host: UDP 387-396 Mbit with GSO against 251-258 without (TCP lanes 383-399).
  Open: the single flow at 130 Mbit is bimodal (p50 about 50 ms or 110-226 ms, both with and without GSO), and the latency
  under wandering delay.

## 0.0.56 (2026-11-09)
- **What:** the UDP lane cap restores a delay cut that did not lower the delay within its drain time (the queue was not
  ours); after two such cuts, and only with real loss on some lane, a 30 s loss-only mode stops delay cuts and ends at once
  when the shared queue grows past twice its entry value; the cap's loss judgement counts retransmits minus spurious ones;
  the git short hash is in `--version`; experimental mask bits 512..8192.
- **Why:** with cross traffic through the same bottleneck the cap kept cutting against a queue other flows built, and
  spurious retransmits under wandering delay were read as loss.
- **Result (netns, five-gate repeat on one build):** guard 388 Mbit, p50 31.1 / p95 38.6 ms; cross traffic UDP lanes
  203 / 181 Mbit against TCP lanes 110 / 133; up-then-down 388 Mbit 31.6 / 40.4 ms; wander (one stream) 21-23 -> 85-109 Mbit
  from the spurious-retransmit fix; fault suites 9/9 on UDP and TCP lanes; 40 unit tests. Latency under wandering delay is
  still open.

## 0.0.55 (2026-11-08)
- **What:** lane cap rule 4 without the stale-floor blind spot: the floor falls any time and rises only through an unlimited
  5 s slot or a drain probe; every cap timing in floor-RTT units; a session-wide shared cut is built but off by default; re-dial
  share without spurious retransmits (new counters `lane_udp_spurious_total`, `_bytes_total`), no strike while the lane's queue
  estimate is above its threshold.
- **Why:** a floor learnt once could stay stale for 60 s and let a standing queue build.
- **Result (netns, 450 Mbit, 8 streams):** 180 s download 388 Mbit, p50 31.1 / p95 38.3 ms flat over the three minutes (the
  old rule drifted from 31.4 / 42.8 to 67.9 / 113.0); fault suites 9/9 on UDP and TCP lanes. The shared cut left a standing
  queue in a bisect, hence off.

## 0.0.54 (2026-11-08)
- **What:** `-udp-wait-auto` (off by default): reorder wait = clamp(6 x max RTT, 120..500 ms) when every live lane is UDP.
- **Result (netns, 1 % loss, 200 Mbit):** wait 0.12 s, p50/p95 unchanged (39.4/48.4 against 39.3/48.8 ms), 2 skipped.

## 0.0.53 (2026-11-08)
- **What:** lane cap rule 4 (default): a jitter-robust delay signal (3 windows above max(5 ms, 2 x jitter)), a mute after a cut
  takes effect, floor 0.5 x delivery rate, growth bounded to 1.1 x delivery rate; queue, jitter, threshold and bandwidth
  estimate metrics.
- **Result (netns):** tbf 395 Mbit at p50 34 ms; wandering delay 241 Mbit where rule 2 gave 35. A router reading taken with
  this build (8-stream download 373 Mbit against plain WireGuard 368-378) was later found void: the lane counters were zero,
  WireGuard had roamed to the direct path, so it measured plain WireGuard. The valid router numbers (0.0.58) are in
  docs/handbook/limits.md: the lane carries about 200 Mbit on 8 streams on that router.

## 0.0.52 (2026-11-08)
- **What:** UDP lane security: a stateless cookie (SipHash) as the challenge, an ephemeral X25519 exchange bound into the
  Ed25519 transcripts, a SipHash-2-4 tag on every datagram header verified before parsing. Both ends must match.
- **Why:** a public UDP port must not let unauthenticated packets cost signature checks or state, and the lane token, acks and
  migration must not be forgeable.
- **Result:** fault suites 9/9 on TCP and UDP lanes; 40 unit tests; CPU at 200 Mbit unchanged; handshake floods at 50 kpps
  leave a 200 Mbit session untouched (+11 points of one core).

## 0.0.51 (2026-11-08)
- **What:** the cap cuts on loss only together with a delay rise or above 10 % loss (`-cap-rule 2`, default; 1 = fast climb
  after any cut; 0 = the 0.0.50 rule), with a fast climb back after loss cuts.
- **Result:** fault suites 9/9 on TCP and UDP lanes.

## 0.0.50 (2026-11-08)
- **What:** acks sent at once on a gap and on a 2 ms timer; lane counters stay monotonic across re-dials; frames that arrive
  after their gap was skipped are attributed (`late_after_skip_*`). **Result:** fault suites pass.

## 0.0.49 (2026-11-08)
- **What:** a lane re-dialed 3 times in 5 minutes without a cure is parked for 10 minutes (with metrics).
- **Result:** fault suites 9/9 on TCP and UDP lanes.

## 0.0.48 (2026-11-08)
- **What:** UDP joins the transport tiers (udp > tcp > ws > wss, with a UDP probe; `-transport udp|auto`); mixed sessions
  (`-lanes-udp K`); the cap's loss rule needs 1 MB and two judgements in a row above 2 %.
- **Result:** fault suites 9/9 on TCP and UDP lanes; with UDP blocked the session moves to TCP without a dip and back to UDP
  when it returns; on a healthy 1 % line no loss cuts at 200 Mbit.

## 0.0.47 (2026-11-08)
- **What:** per-lane send-rate cap for UDP lanes (loss/delay rule with a raw-RTT floor, x1.2 growth, session bucket = sum of
  caps, default on, queue bounded to `-queue-ms`); a missed wake-up fixed.
- **Why:** without TCP's congestion control a UDP lane fills the bottleneck queue. **Result (netns):** tbf 100 Mbit loaded
  ping 29 ms against 161 ms; 1 Gbit, 8 streams 840 Mbit against 903 for plain WireGuard.

## 0.0.46 (2026-11-08)
- **What:** UDP lanes report sent, acked and retransmitted bytes, so the lane-weight and re-dial rules of TCP lanes run on
  them. **Result (netns):** 1 % loss 205 Mbit (1 stream), 200 (8 streams); a bad lane re-dialed with 0 skipped.

## 0.0.45 (2026-11-08)
- **What:** a skip notice for frames given up (control channel 255), so the receiver does not wait for them. Both ends must
  match. **Result:** fault suites over UDP 9/9; 34 unit tests.

## 0.0.44 (2026-11-08)
- **What:** loss repair for the UDP lane: inflight store, 256-bit ack window, loss judging (packet threshold 3, time threshold
  9/8 RTT), retransmission on another lane charged to the bucket, a probe timeout for tail loss, hand-over when a lane
  ends; adaptive gather; `-lane-retx-cap` (off). Both ends must match.
- **Result (netns, 200 Mbit offered):** 1 % loss per direction 209 Mbit; 8 streams 211 against TCP lanes 199; one lane at
  30 % loss 210 Mbit; fault suites over UDP 9/9.

## 0.0.43 (2026-11-08)
- **What:** repair step one: a per-lane inflight store (frames kept until judged, freed on ack), no retransmission yet.
- **Result (x86, 200 Mbit):** tool CPU ticks 478 / 511 against 492 / 541 for 0.0.42.

## 0.0.42 (2026-11-08)
- **What:** `-lane-gather-us`: on thin flowing traffic the UDP lane writer waits up to N us or 8 datagrams to batch (off).
- **Result (x86 netns, 30 Mbit):** datagrams per sendmmsg 1.41 -> 3.19 at 1000 us, ping +1.6 ms.

## 0.0.41 (2026-11-08)
- **What:** `-udp-gso` on by default (GSO towards the local WireGuard socket, falls back by itself).
- **Result (aarch64 router):** busy time per Mbit 0.50 -> 0.36 %; the loopback hop to WireGuard was the cost.

## 0.0.40 (2026-11-07)
- **What:** received frames reuse pooled buffers, no allocation per frame in steady state.

## 0.0.39 (2026-11-07)
- **What:** `-lane-gro` (UDP_GRO on the lane sockets, segments split in user space), batch counters.
- **Result (router):** 1.9-2.0 datagrams per message, 5-8 % of the tool's CPU saved.

## 0.0.38 (2026-11-07)
- **What:** `-lane-gso` falls back to plain sendmmsg on kernels without UDP_SEGMENT.
- **Result (router CPU gate):** the datagram lane without repair cost 2.4x plain WireGuard per Mbit; this started the CPU work
  of 0.0.39-0.0.42.

## 0.0.37 (2026-11-07)
- **What:** UDP lanes, step 2: a lane carried in UDP datagrams without repair (`-listen-udp`, `-connect-udp`, `-lane-gso`),
  sendmmsg/recvmmsg batches, reset, metrics. **Result:** the fault suite runs over UDP lanes (recovery tests not expected to
  pass before repair).

## 0.0.36 (2026-11-07)
- **What:** process CPU and WireGuard packet counters in the metrics, as the baseline for the UDP lane.

## 0.0.35 (2026-11-07)
- **What:** `-transport auto`: fallback after two failed connects and probe-back to the better transport; `-behind-proxy 1`;
  transport and ws overhead metrics.
- **Result:** fault suite 9/9 over ws; netns: tcp blocked -> ws -> wss and back, 20,000 frames/s received in every phase. Real link:
  ws lanes as fast and as cheap per packet as TCP lanes; a per-flow WebSocket tunnel collapsed to 50 / 119 Mbit upload on the
  same lossy line.

## 0.0.34 (2026-11-07)
- **What:** wss transport (rustls with ring, pinned self-signed certificate or CA), `-listen-wss`, `-connect-wss`.
- **Result (real link):** wss holds the TCP-lane numbers; TLS costs about 10-15 % CPU per packet on the download side.

## 0.0.33 (2026-11-07)
- **What:** generic lane I/O and the ws transport (`-listen-ws`, `-connect-ws`), tested through a reverse proxy.
- **Result:** 120,000 / 120,000 packets direct, through the proxy and with a lane reset through the proxy; the proxy adds about
  0.3 ms to the median.

## 0.0.32 (2026-11-07)
- **What:** `-threads` default 1; the reader reads into one buffer; `-rcvlowat`; `-udp-gso`.
- **Why:** on the real link one worker cost 15-17 us per received packet against 20-33 with two. **Result:** fault suite 9/9.

## 0.0.31 (2026-11-07)
- **What:** `-listen-chan K:PORT[:HOST:WGPORT]`: a relay client can send frames to its WireGuard before WireGuard has sent
  anything; `-udp-gso` code (not yet on); the reader without a buffered wrapper.

## 0.0.30 (2026-11-07)
- **What:** `route_down` counts frames for a site whose lanes are all down; relay test scripts for the second-hop cost and
  relay faults (relay restart, site client kill, black-holed lane).

## 0.0.29 (2026-11-07)
- **What:** device ports: a dual-stack public UDP port per site on the relay, dynamic channels 64..255, `-device-forward`,
  roaming by new source address, per-source bucket and allocation limiter, per-port metrics; `-threads N`.
- **Result:** fault suite check 9 (device ports and roaming) passes.

## 0.0.28 (2026-11-07)
- **What:** `-metrics` endpoint (Prometheus text, histograms, per-lane labels, relay counters, site addresses); static
  aarch64 musl build. **Result:** fault suite checks 7 (relay) and 8 (metrics) pass.

## 0.0.27 (2026-11-07)
- **What:** Ed25519 identities (U2N4 handshake; `-key-file`, `-server-key`, `-peers`; `genkey`, `pubkey`); relay mode with
  static routes (`-listen-chan`, per-site rate and intake, takeover log); a client can hold a list of sessions. Both ends must
  match.
- **Result:** identity checks pass (unknown key 0 delivered, wrong server key 0); relay routes 3000 / 3000 in order.

## 0.0.26 (2026-11-07)
- **What:** renamed udp2ntcp -> udp2nlane; per-client keys (U2N3 handshake with key id, `-keys FILE`, `-key-id N`); a channel
  byte reserved in the frame header (bit 14); `chan_drop` counter. Both ends must match.

## 0.0.25 (2026-11-07)
- **What:** `-rate-law 4`, an experimental rate controller (cruise / probe / emergency) with simulator tests, `-delay-target`.
- **Result:** fails against the netns policer; kept experimental.

## 0.0.24 (2026-11-07)
- **What:** re-dial and lane weight need at least 2 MB in a window of up to 15 s and at least 30 retransmitted segments.
- **Why:** at 20 Mbit the re-dial fired about once a minute on noise.

## 0.0.23 (2026-11-07)
- **What:** an epoch reset also clears the lossless ring, parked frames and the channels of unconnected lanes.
- **Why:** since 0.0.16, a server restart under load with `-lossless 1` replayed the old session's frames into the new one and
  lost most of the traffic for seconds. **Result:** server restart under load 70,016 / 70,016 delivered.

## 0.0.22 (2026-11-07)
- **What:** cleanup: defaults = the reference recipe; `-psk-file`; queue and lowat sized from the smoothed delivery rate; one
  loss-share estimator; bounded fast path; `udp_out_drop` and `fast_drop` counters; `-qdelay` and `-qmax` removed.

## 0.0.21 (2026-11-07)
- **What:** `-lane-weight`: traffic leaves a degrading lane before a re-dial fires.
- **Result (netns):** p50 back to the clean value with the weight alone.

## 0.0.20 (2026-11-07)
- **What:** the rate-auto law back to v2; the `-rtt-auto` reorder-wait floor raised to 500 ms.
- **Why:** a 200 ms floor caused skips and slow single streams during BBR ProbeRTT stalls (200-290 ms).

## 0.0.19 (2026-11-07) - failed experiment
- **What:** rate-auto law v3 with a ceiling at the last bad rate. **Result:** failed in netns; reverted in 0.0.20.

## 0.0.18 (2026-11-07)
- **What:** rate-auto law v2 (500 ms steps, +2 % / +5 %).

## 0.0.17 (2026-11-07)
- **What:** sizes as time: `-queue-ms`, `-lowat-ms`, `-udpbuf-ms`, `-rtt-auto`; the reorder ring grows with the packet rate
  (`-hold` overrides).
- **Why:** fixed-size queues meant latency rose as the rate fell.

## 0.0.16 (2026-11-06)
- **What:** `-lane-redial 1`: a lane whose retransmitted share over 3 s is above 1 % and 3x the others' median twice in a row is
  reset and dialled again from a new source port. **Result (netns):** 3 % loss on one lane gone in about 3 s, 0 skipped.

## 0.0.15 (2026-11-06)
- **What:** `-lossless 1`: a per-lane ring of written frames trimmed by the bytes TCP has acknowledged, replayed on lane death;
  `-test-kill-rst`. **Result:** hard lane kill: 0 lost.

## 0.0.14 (2026-11-06)
- **What:** session epoch, handshake nonce and client reset (`-epoch 1`), `-test-seq-start`.
- **Result:** sequence wrap 30,016 / 30,016; a server restart under load resumes in under 1 s.

## 0.0.13 (2026-11-06)
- **What:** `-lane-rest 1`: a lane rests (gets no new frames) across its BBR min-RTT probe. Tagged after 0.0.14 and 0.0.15,
  whose code it contains behind flags.
- **Result (later, netns):** p99 one-way delay 194 -> 40 ms.

## 0.0.12 (2026-11-06)
- **What:** `-rate-auto MIN:MAX` with `-loss-target`: the bucket follows the lanes' retransmitted share. A limiter, not a tuner.

## 0.0.11 (2026-11-06)
- **What:** a user-space intake queue with CoDel (`-intake-delay`), the one place where latency is spent on purpose.
- **Result (netns, 1 % upload loss):** 409/416 Mbit where a 1 MB buffer gave 234-278.

## 0.0.10 (2026-11-06)
- **What:** `-rate-total MBIT`: one token bucket for all lanes at the intake, so a weak lane's share moves to the others.
- **Result:** removes the 2-3 s upload collapses of equal per-lane caps.

## 0.0.9 (2026-11-06)
- **What:** cleanup: removed the features that did not help (soft queue length, replay on recovery, lane health, adaptive
  wait); defaults = the tested configuration (4 lanes, fast path at 150 bytes, hedge on, batch 32, wait 500 ms). Shares a
  commit with 0.0.10. A stall-evacuation experiment was rejected (source kept in `.agent/research/experiments/`).

## 0.0.8 (2026-11-06)
- **What:** robustness: dead-peer detection, one-pass gap expiry, requeue fixes, input checks, session expiry, lane-state
  counters, allocator limits; parity removed.
- **Result:** 100 client restarts x 4 rounds without leaking file descriptors or sessions.

## 0.0.7 (2026-11-06)
- **What:** hold-time histogram, overflow and retransmit counters, `-pacing-total`.

## 0.0.6 (2026-11-06)
- **What:** experiments behind flags: `-soft-qlen`, `-parity N` (XOR), `-replay-on-recovery`, `-test-drop-every`.
- **Result:** judged the wrong approach after review and removed in 0.0.8 / 0.0.9 (replay copied the wrong frames, parity
  cannot repair a lane stall and costs its overhead).

## 0.0.5 (2026-11-06)
- **What:** backpressure instead of tail drop; never skip a gap by default; late and duplicate datagrams dropped at the receiver.
- **Result (real link, alternating with per-flow lanes, 36 runs each, medians):** 1 stream 406 / 459 Mbit up / down against
  294 / 442; loaded ping 24 / 40 ms against 39 / 50.

## 0.0.4 (2026-11-06)
- **What:** the writer puts frames straight into the socket in batches; the reorder timer is armed from arrival times; requeue
  on lane death.

## 0.0.3 (2026-11-06)
- **What:** one tokio channel per lane; the reorder buffer owned by one task (no mutex).

## 0.0.2 (2026-11-06)
- **What:** buffer reuse, `--version`; lane health, adaptive reorder wait, small-packet fast path, hedging, recvmmsg/sendmmsg.
- **Result (real link, 4 lanes, 8 streams):** 238 / 370 Mbit up / down with the 0.0.1 flags, 392 / 460 with all features.

## 0.0.1 (2026-11-06)
- **What:** the Rust port of the Go prototype, wire-compatible with it.
