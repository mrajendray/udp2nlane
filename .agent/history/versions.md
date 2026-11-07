# udp2ntcp: one UDP flow over N TCP lanes (custom tool, prototype)

Code: `.agent/history/prototype-go/` (Go, standard library only, static binary `bin/udp2ntcp`).

## Why
Per-flow lanes pin one stream to one lane, so a single stream is limited by one lane's buffer (small buffers = low latency but
slow single streams, big buffers = fast but 200 ms ping under load). Per-packet striping with plain WireGuard failed because packets
arrive out of order over independent TCP connections. MPTCP did not reach the speed. udp2ntcp stripes **and** puts the packets back in
order, with the lane buffers kept small.

## What it does
```
WireGuard ->UDP-> client ==N outbound TCP lanes==> server ->UDP-> WireGuard
```
- Every datagram gets a frame header (length u16, sequence u32) and goes to the **least loaded live lane** (queue length), so one flow uses all lanes.
- The receiver holds out-of-order datagrams and delivers them **in order** to the UDP socket. A gap is skipped after `-wait` (default 30 ms) or when `-hold` datagrams are waiting; a datagram arriving after its gap was skipped is still delivered (WireGuard accepts reordering).
- A full queue (`-queue` frames per lane, all lanes full) **drops** the datagram: bounded delay, and the loss signal makes the inner CUBIC back off.
- All lanes are opened by the client (outbound only, no inbound port at site-a). The first bytes on a lane are a handshake with the session id, lane index and an HMAC of the shared key; the server groups lanes into one session and gives each session its own UDP socket towards the WireGuard server.
- A dead lane is re-dialled with backoff; frames queued for it are lost (TCP lost them anyway); the other lanes carry on.
- Socket options are **per socket**, not system-wide: `TCP_CONGESTION` (default bbr), `TCP_NODELAY`, `TCP_NOTSENT_LOWAT` (`-lowat`, default 64 KB), `SO_SNDBUF`/`SO_RCVBUF` (`-sndbuf`, `-rcvbuf`, default autotune). This removes the system-wide `tcp_notsent_lowat` risk.
- `-stats 10s` prints per lane: sent, received, queue length, full count, reconnects; and per session: delivered, reordered, late, skipped, drops.

## Usage
```
udp2ntcp client -listen 127.0.0.1:3400 -connect relay:8300 -lanes 8 -psk KEY
udp2ntcp server -listen 0.0.0.0:8300 -forward 127.0.0.1:51820 -psk KEY
```
WireGuard on the client uses `Endpoint = 127.0.0.1:3400`. MTU: the frame adds 6 bytes per datagram (about 0.4%).

## Known limits of the prototype
- No flow awareness: the packets are already encrypted, so it cannot do per-flow fairness. Put CAKE or fq_codel on the WireGuard interface (before encryption) if that is needed.
- The reorder wait adds up to `-wait` of delay when a lane stalls (loss on that lane). Too small = reordering reaches the inner TCP, too large = spikes. To be tuned.
- Lane choice is by queue length only; no use of `TCP_INFO` (rtt, delivery rate) yet.
- The queue limit is in frames, not bytes or time (no CoDel-style drop by sojourn time yet).
- One goroutine per lane direction and a mutex around the reorder buffer: fine for 500 Mbps on this hardware as far as tested on loopback, not yet profiled.
- No fixed lane count adaptation, no admin socket, no metrics endpoint.

## Status
- Loopback test: 4 lanes, 20,000 datagrams, none lost, all in order. 1 lane with a 50-packet burst drops 4.5% (queue of 16 frames).
- Next: lab runs over the real link (site-a to vps-a) with WireGuard on top, 1 and 8 streams, against per-flow lanes (matrix `u2n`).

## Rust build (`udp2ntcp-rs`, binary `bin/udp2ntcp-rs`)
Same protocol and flags as the Go prototype (they interoperate: Go client with Rust server and the reverse were tested on loopback,
20,000 datagrams in order, none lost). tokio multi-thread runtime; options per socket via `setsockopt` before connect; the reorder buffer is a fixed
ring of 8192 slots (no hash map); no garbage collector. Built with `cargo build --release` (lto, panic=abort). Reason for the port: removing the
Go runtime (GC pauses, scheduler) from the packet path; the lab runs both builds on identical setups (matrices `u2n` and `u2nrs`).
Bug found while testing: session creation must be under one lock, otherwise lanes that connect at the same moment each create their own session.

## Feedback from the reviewer, 2026-11-06 (implemented in the Rust build behind switches)
| Suggestion | Switch | Notes |
|---|---|---|
| Lane health from TCP_INFO: penalty after new retransmits, skip lanes in RTO recovery | `-health 1` | polled every 25 ms; score = queued frames + penalty (8, halves every 25 ms) |
| Adaptive reorder wait from the RTT spread between lanes | `-adaptive 1 -waitmin 5ms -wait 15ms` | wait = 2 ms + 1.5 x spread, clamped to [waitmin, wait] |
| Small-packet fast path: no sequence number, no reorder wait, front of the least loaded lane | `-fast 150` | flag in bit 15 of the length field (not understood by the Go build) |
| Hedged copies of small packets on two lanes | `-hedge 1` | WireGuard's replay window drops the second copy |
| recvmmsg / sendmmsg batching, no global send lock | `-batch 32` | send state is lock-free now (atomic sequence counter) |
| Lane count 4, lowat 128 KB, queue 8-10 | `-lowat 131072 -queue 10` | configuration only |
Not taken as written: "queue of 10 ms = 10-15 frames". At 120 Mbps per lane, 10 ms is about 150 KB, roughly 100 frames; the 16-frame queue is only about 1.5 ms. The standing delay is more likely the kernel's unsent bytes (lowat 64 KB is about 4 ms at 120 Mbps), the reorder wait, and BBR's own in-flight queue.
Lab matrix `u2nx` runs the features one at a time (baseline, +fast, +hedge, +adaptive wait, +health, +batching) on 4 lanes, then 8 and 16 lanes.

## Versions
- **v0.0.1** (git tag): the first Rust port.
- **v0.0.2** (tag): sequence numbers are not used up by dropped datagrams; per-lane time-budget queue (`-qdelay`); lane health, adaptive reorder wait, small-packet fast path, hedging, `recvmmsg`/`sendmmsg` batching; lock-free send path; recycled packet buffers; `--version`.
  Real link, 4 lanes, queue 16, wait 15 ms, mean Mbps up/down: v0.0.1 8 streams 125/255, v0.0.2 same flags 238/370, v0.0.2 all features 392/460 (1 stream 264/395, ping p50 22/42 ms).
  Loopback CPU per packet (both ends): v0.0.1 14.9 us, v0.0.2 14.7 us, v0.0.2 with batching 13.8 us: buffer reuse is worth about 1%, batching about 7%.
- **v0.0.3**: one tokio channel pair per lane instead of a mutex-protected queue (fast frames have their own channel, served first); the reorder buffer is owned by one task fed by a channel (no mutex).
  Loopback CPU per packet: 15.2 us plain, 13.4 us with batching: no change expected, and none seen.
- **v0.0.3 test** (real link, 4 lanes, queue 16, wait 15 ms, all features, mean Mbps up/down): v0.0.2 rerun 8 streams 232/450, v0.0.3 430/450; v0.0.3 without the fast path 237/436 with a worse ping. The fast path is safe with WireGuard and helps. Run-to-run drift on this link is large (the same v0.0.2 setup gave 392 up an hour earlier), so later comparisons alternate the builds.
- **v0.0.4** (from the agent's notes, checked against the source): the writer puts frames straight into the socket in batches of up to 14 KB and the queue count drops only after the kernel accepted them (a 64 KB BufWriter used to hide the backlog); the reorder timer is re-armed from the arrival time of the next waiting packet instead of "now"; lane health reads the TCP congestion state (Recovery and Loss count as head-of-line blocked) and a lane flag no longer drops packets when every lane is flagged; frames left on a lane that ended go to the other lanes; new flags `-poll` (TCP_INFO interval) and `-qmax` (ceiling for the time-budget queue). Point 5 of the notes (reorder lock held during sendmmsg) does not apply to v0.0.3 and later.
- **v0.0.4 findings** (alternating tests, see `SYNCUP-udp2ntcp.md`): never skipping a gap (wait 500 ms) makes single-stream download stable (456-468 Mbps) and removes the late packets that trigger the inner CUBIC's slow runs; lane health hurts; a 15 ms wait multiplies late packets by 5.
- **v0.0.5** ("zero self-inflicted loss"): defaults are now wait 500 ms, queue 256, UDP socket buffer 1 MB. A full lane queue no longer drops: the UDP reader waits for room (`send_wait`), so the pressure goes back into the kernel's UDP buffer, and a datagram never burns a sequence number. Late (after a skipped gap) and duplicate datagrams are dropped at the receiver instead of delivered, so the inner TCP never sees out-of-order or repeated packets. A fresh session expects sequence 0 (not the first number seen). New test flag `-kill-lane0-after N` (lane 0 closes its connection after N frames): 50,000 packets on loopback with N = 10,000 arrive complete, with drops 0, skipped 0, late 0 on both ends, so the lane-death re-queue now works and is verified.
- Corrections to the v0.0.6 notes: in `tcp_info` on this kernel `tcpi_lost` is at offset 32 (not 20), `tcpi_notsent_bytes` at 144 (not 180), `tcpi_unacked` 24, `tcpi_sacked` 28, `tcpi_retrans` 36.
- **v0.0.5 result** (alternating with 4 per-flow lanes, 36 runs each, medians [Q1-Q3], Mbps up/down): 1 stream 406 [369-412] / 459 [455-464] against 294 [248-416] / 442 [370-455]; 8 streams 403 [376-415] / 462 against 462 / 484; loaded ping 24/40 ms against 39/50, worst reply 83/117 against 199/225, relay CPU 37% against 48%. Tail drops 0, late 0, skipped 0 on both ends in all runs. The remaining gap is 8-stream upload (403 vs 462).
- **v0.0.6** (three switchable features on top of v0.0.5; build verified on loopback and in an isolated lossy network namespace, not yet on the real link):
  - `-soft-qlen`: lane score = queued frames + kernel backlog (`tcpi_notsent_bytes`/1400) + congestion-state penalty; never a hard skip except a running RTO.
  - `-parity N` (2, 4, 8, 16): one XOR frame per N data frames (wire: `len | 0x4000`, seq = base of the block). The receiver keeps a running XOR per block (the earlier frames of a block are already delivered and their slots freed, so the XOR is accumulated on arrival) and rebuilds the single missing frame at once. Costs 1/N extra traffic: 25% for N = 4 is too much on a 520 Mbps link for a 450 Mbps goal; N = 8 costs 12.5%.
  - `-replay-on-recovery`: when a lane enters TCP recovery or `tcpi_lost` rises (25 ms cooldown), copies of its last up to 32 frames go to the best other lane; the receiver drops the second copy. About 2% extra traffic.
  - Test-only flags: `-kill-lane0-after N`, `-test-drop-every N` (the writer skips every Nth data frame).
  - Netns test (20 ms RTT, 0.3% loss each way, 30,000 packets/s, delay of delivered packets): baseline p99 72.8 ms and 179 packets over 100 ms; parity 4: 61.6 ms and 2; replay: 53.8 ms and 47; soft-qlen: 70.6 ms and 51; all three: 59.2 ms and 14. No reordering, 99.9% delivered in all.
  - Offsets used for `tcp_info` (checked against linux/tcp.h): unacked 24, lost 32, rtt 68, total_retrans 100, notsent_bytes 144.
- **v0.0.6 verdict** (reviewer, answer A: wrong approach, replace): replay copies the newest 32 frames while the lost segment is ~200 frames older and arrives after TCP's own retransmit; parity 8 on 4 lanes cannot repair a lane stall and costs exactly its 12.5% overhead; soft-qlen cannot decide under saturation; the lab's 56-byte ping (128 B in WireGuard) takes the fast path, so no result so far measured the delay of full-size packets. Remaining 8-stream gap hypothesis: always-saturated BBR lanes overshoot (udp2ntcp lanes retransmit ~2x more). Known bugs to fix before v0.1: server restart black-holes full-size downstream packets; a hard lane death loses ~260 kernel-held frames then waits 500 ms (the kill test used a clean FIN); no TCP_USER_TIMEOUT/keepalive; server sessions never expire. Full answer: `the review notes`.
- **v0.0.7** (measurement version, no defaults changed, no wire change): receiver hold-time histogram per delivered packet (`hold_hist`, buckets <1,<2,<5,<10,<20,<50,<100,<200,<500, >=500 ms; `hold_max_ms`), window-overflow skips (`overflow`), retransmitted segments and bytes per lane from TCP_INFO (`retx_segs`, `retx_bytes`, read at each stats print), and a new switch `-pacing-total MBIT` (SO_MAX_PACING_RATE on every lane = total / lanes, off by default). Lab: a 1200-byte ping next to the 56-byte one (`ping_full`) and iperf3's sender RTT (`rtt_ms`).
- **v0.0.8** (robustness bundle, built on the frozen v0.0.7, no wire change, no change to the per-packet send path, no performance default changed):
  parity deleted; `TCP_USER_TIMEOUT` 5 s (`-user-timeout MS`) + keepalive on every lane; every expired reorder gap is skipped in one pass; `requeue` marks the lane dead first and subtracts the drained count; a lane keeps its backlog when no other lane is up; datagrams over 16,383 bytes are refused (`oversize` counter), `-lanes` over 64 refused, a failed `TCP_CONGESTION` is fatal (use `-cc ""` for the system default); server session expiry (`-session-idle`, default 24 h: a 3-minute default would let a client resume with old sequence state); lane-state counters (`cwnd4_ep`, `cwnd4_max_ms`, `loss_entries`, `recov_entries`; the poll task always runs); `sessions_live`; startup `mallopt` (2 arenas, 64 KB mmap threshold, set before the runtime starts) because glibc fragmentation grew server RSS 7-12 MB per 100 client restarts.
  Tests: 5 unit tests; loopback correctness; 100 client restarts x 4 rounds (fds 7 -> 61 -> 7, RSS 14.5/16.9/20.5/20.5 MB, live sessions 58 -> 0, so no leak); netns black-hole of one lane under 20,000 pps (lane declared dead after about 5-6 s, replaced the next second, 99.8% delivered, 1,071 packets skipped = the kernel-held frames of the dead lane, 5.4% of packets delayed >100 ms, max 1 s); netns 32 s saturated run at 480 Mbit, 20 ms RTT: 12 BBR cwnd<=4 episodes (longest 287 ms), 1,267 packets held >=200 ms (max 242 ms), 0 Loss entries: the long holds are ProbeRTT-shaped, not loss recovery.
- **Session 3/4 results (v0.0.7/v0.0.8, real link, peak hours, ABAB):** the total pacing cap (`-pacing-total 530`, SO_MAX_PACING_RATE = total/lanes) is the first setting to bring all four cells near/above 450: session 3 medians 472/474/466/475 (1-up/1-down/8-up/8-down), session 4 on v0.0.8 449/466/436/468 against pooled no-cap ~399/455/399/463. Lane retransmissions fall ~85-99%. 500 is clearly lower; 560 is within ~1.4% of 530. One-lane dips (381, 367, 90 Mbit runs) remain: equal per-lane caps cannot cover a weak lane. Queue 32 collapses upload (-33/-35%); lowat 32K alone gives nothing.
- **v0.0.9 evacuation, rejected** (source kept in `.agent/research/experiments/main_v009_evacuation_rejected.rs`): netns ProbeRTT test got worse (skipped 0 -> 354, late 0 -> 4,839, holds >=200 ms 1.7k -> 15k) and black-hole still skipped 546 / max 1.0 s. Lanes collapse together (restall 111 of 125 resting polls), so there is no healthy lane to copy to; copies only add load.
- **v0.0.9** (cleanup, no wire change): deleted `-soft-qlen`, `-replay-on-recovery`, `-health`, `-adaptive`, `-waitmin`, `-hold`, the replay ring and lane penalties; `pick` is plain least-queued. Defaults are now the tested configuration: 4 lanes, `-fast 150`, hedge on, `-batch 32`, lowat 64K, wait 500 ms, queue 256. `mallopt` is gated on glibc. The documented cap for this link is `-pacing-total 530` (flag default stays 0).
- **v0.0.10** (shared rate budget): `-rate-total MBIT` = one token bucket at the intake (frame bytes, depth 5 ms of the rate, waits under 1 ms skipped, reservation so senders queue fairly); lanes stay uncapped, so the scheduler can give a weak lane's share to the others; fast-path packets never wait but are counted; `rate_blocked_ms` counter; exclusive with `-pacing-total`. Netns weak-lane test (one lane throttled to 60 Mbit at t=8 s, 480 Mbit link, 44,000 pkt/s offered): `-rate-total 470` holds ~467 Mbit after the throttle (mean 462 over t=10..26 s), `-pacing-total 470` falls to ~395 (-16%); delay p50 54 vs 94 ms. 6 unit tests. Real-link session 5 (B, C530, R470, PF, R485, B) running.

## Night of 2026-11-06 (peak hours, lab tunnels only, production untouched)
Targets as relayed by the reviewer (maintainer's words, not heard directly by this session): >= 450 Mbit up and down, full-size (1200 B, no fast path) latency under load 25 ms goal / ~30 ms at most with an idle RTT of ~21 ms. v0.0.9 + `-pacing-total 530` (full-size p50 ~52-58 ms) is the **speed milestone**, not the latency goal.
Versions (all flags default off; one tag each; no wire change unless `-epoch 1`):
- **v0.0.11** `-intake-delay MS`: user-space intake queue, CoDel (target = flag, interval 100 ms), safety tail drop at 250 ms of the rate or 16 MB, kernel UDP buffer 4 MB when on; fast-path datagrams bypass it. `-rate-total` and `-pacing-total` may be combined. Netns (WireGuard + iperf3, 1% upload loss): 409/416 Mbit where a 1 MB buffer gave 234-278.
- **v0.0.12** `-rate-auto MIN:MAX` + `-loss-target PCT`: the bucket rate follows the lanes' retransmitted share (x0.85 above 2x target, x0.97 above target, +1% of MAX when clean and binding). Law unit-tested; netns/link acceptance still open.
- **v0.0.13** `-lane-rest 1` (speculative): rest a lane across its BBR min-RTT timer (TCP_CC_INFO bbr_min_rtt changes). Compiles; E1 showed the mechanism once in 3 (skipped one collapse); acceptance open.
- **v0.0.14** `-epoch 1` (both ends, magic U2N2, server nonce, server epoch, client reset once) and `-test-seq-start`: loopback wrap test 30,016/30,016, server restart under load resumes < 1 s with one reset.
- **v0.0.15** `-lossless 1`: per-lane ring of written frames trimmed by tcpi_bytes_acked, re-sent on lane death; `-test-kill-rst`. Loopback: 0 skipped, 72 counted duplicates. Netns black-hole/hard-kill acceptance open.
- **v0.0.16** `-lane-redial 1` (client): a lane whose retransmitted share over 3 s is > 1% and > 3x the others' median twice in a row is closed with a reset and dialled again from a new source port (limits: one at a time, 5 s cooldown, 10/min). Netns (3% loss on one lane's port): re-dialled within ~3 s, all lanes 0.00% afterwards, 0 skipped. Real link at 22:52 (clean line): 0 re-dials, equal to C530 within noise.
- Rejected: v0.0.9 stall evacuation (copies add load; lanes collapse together), source in `.agent/research/experiments/`.
Real-link findings (medians, peak hours):
- Pacing cap 530 confirmed three times (sessions 3-5): all four cells >= 450 at best; retransmissions -85..-99%. Latency of the cap setup rises as the cap falls (P1: 52/75/89/141 ms at 530/350/250/150) because the fixed-size queues (4 x 256 frames + 1 MB intake) are measured in time: "sizes as time".
- Small queues / a held-back token bucket collapse upload because the 1 MB kernel UDP buffer overflows (netns reproduced it with WireGuard + iperf3; 8 MB cures it at +85 ms latency). The intake queue (v0.0.11) is the fix: D1: full-size p50 53 -> 42-45 (I20), 34-35 (I10), download 27-33 (I5) at 407-452 Mbit; I5 broke upload (bad lane state).
- **Download target reached at peak** (A2/A3, 22:27-22:36): server `-rate-total 520 -pacing-total 650 -intake-delay 5`, client cap 530 (A2) or bucket 520 + cap 650 + intake 10 (A3): 453-460 Mbit at full-size p50 25-30 ms.
- Upload: A3 443/442 Mbit 1/8 streams, full-size p50 30 ms (1 stream) / 52 ms (8 streams): speed rule met, 8-stream latency not.
- Upload collapses are a per-connection effect: one lane in Recovery 61-78% of seconds (T1), canary flows (raw 20 Mbit UDP, one source port per 290 s chunk) kept a fixed loss for their whole life (0.45 / 4.92 / 0.25 / 1.59 / 0.43 / 2.97 %). Retracted readings: "bucket alone is a bad neighbour" (the 4.92% canary chunk began before the bucket setup) and "the line was in a 3% phase" during T1 (that was the canary's own port). Raw uplink probe U1: 0.13-0.25% flat from 100 to 500 Mbit; fixed-port many-flow probe at 22:44 (16 x 5 Mbit twice, 4 x 100): 0-0.12% per port, no bad port. Status: supported at peak, not confirmed; the probe (with 8 x 50 Mbit and TCP variants, `lab/manyflow_probe.py`) is to be repeated tomorrow evening 19:00-21:30.
- Tools: `analyze_peak.py`, `analyze_t1.py`, `analyze_r1.py`, `canary.py` (kept stopped), `uplink_probe.py`, `manyflow_probe.py`; the lab records lane ports and per-lane retransmitted share (`lane_ports`, `lane_retx_pct`, binary >= 0.0.13c) and the sweep log has the full-size ping; the dashboard shows small and full-size ping side by side.
Morning plan (off-peak): M1 regression (C530 v0.0.9 vs latest), download recipe with and without `-pacing-total 650`, upload intake 5/10 with `-lane-redial 1 -lossless 1`, then `-rate-auto`, then `-lane-rest`; the evening: many-flow probe and re-dial under a lossy line.
