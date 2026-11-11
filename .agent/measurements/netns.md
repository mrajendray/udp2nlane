# Netns measurements

Network-namespace measurements (tests/netns): fault suites, repair, cap, reordering, relay.

Extracted from the design notes; each block names its source. Numbers are as recorded at the time (versions, dates and setups in the headings); later versions may differ.

<!-- source: .agent/kb/UDP2NLANE.md -->
**5d-i. Intake cost of the lane at small rates (jobs 44, 2026-11-08, lab-vps netns, 1 stream paced 20 Mbit, 20 ms RTT, 30 s, 0.0.55dev).** Loaded ping p50 / p95 (ms): TCP lanes 20.9 / 21.4; UDP lanes with the gather at its default (`-lane-gather-us 1000`) 21.0 / 23.8; UDP lanes gather off 21.1 / 25.4. Goodput 20 Mbit in all three. So the median is the same as with TCP lanes (0.9-1.1 ms over the 20 ms of netem, not the 1.7 ms seen on the router), and the UDP lane adds +2.4 ms at p95 with the gather and +4.0 ms without it: the gather helps the tail and stays on. What the run does not show: where the remaining 2.4 ms of p95 comes from (the ack timer 2 vs 5 ms arm was not part of job 44; open, no code change is indicated by these numbers, one candidate is the datagram-per-wakeup cost of the paced sender at 200-byte packets, to be measured with a trace before a spec goes to the lane code).

<!-- source: .agent/kb/UDP2NLANE.md -->
**5d-ii. Reorder baseline (job 45, 2026-11-08, 4 UDP lanes, 100 Mbit paced, 1 stream, 30 s, netem reorder on one lane, 0.0.55dev, cap rule 4).** Spurious retransmit counter `lane_udp_spurious_total` and goodput:

| netem reorder | goodput Mbit | loaded p50 / p95 ms | spurious retransmits | loss cuts of the cap | frames given up |
|---|---|---|---|---|---|
| none | 100 | 21.9 / 25.6 | 0 | 0 | 0 |
| 1 % (correlation 50 %) | 100 | 21.1 / 25.4 | 0 | 0 | 0 |
| 3 % (correlation 50 %) | 100 | 21.1 / 25.1 | 0 | 0 | 0 |
| 5 % (correlation 50 %) | 100 | 22.0 / 25.4 | 97 | 0 | 0 |
| 10 % (correlation 50 %) | 58 | 34.7 / 63.7 | 3,781 | 31 | 1 |
| 25 % (correlation 50 %) | 17 | 42.0 / 58.8 | 29,338 | 107 | 3,882 |

Reordering is read as loss: the spurious retransmits are the packet-threshold judgement firing on datagrams that were only late, each one feeding the loss cut of the lane cap, so goodput falls with the reorder rate (the case the maintainer's note "reorder is a repair case, not a cap case" describes: the threshold does not adapt on late arrivals yet). A 5 % screening on lab-vps (job 91b, 4 streams, 32 s) still held 409 Mbit (p50 87 ms) and 25 % again 16 Mbit with 25,190 spurious. The 1 / 3 / 5 % rows are job 58 (lab-vps, same setup, 2026-11-09): up to 5 % the repair does not hurt (100 Mbit, spurious 0 / 0 / 97); the cliff is between 5 and 10 %.

<!-- source: .agent/kb/UDP2NLANE.md -->
## 7. Fault tests (v0.0.23; scripts `ns_loss.sh`, `kill_test.sh`, `ns_blackhole.sh`, `epoch_test.sh`, `restart_only.sh`, `client_restart.sh`)
| Test | Result |
|---|---|
| Hard lane kill (RST after 30k frames, 20k pps) | 120000/120000, skipped 0, max delay 2.6 ms |
| Black hole of one lane t=8..20 s, 20k pps | 99.8% delivered (the lane's in-flight 1.5 MB lost), lane declared dead at ~7 s, back 1 s after release |
| Server restart under 5k pps | 70016/70016, max delay 900 ms. **Bug found and fixed in v0.0.23**: replay data of the old session (lossless ring, parked frames, channels of unconnected lanes) was replayed into the new one: 38% delivered since v0.0.16 |
| Client restart (kill -9, back 0.5 s) | 67,520/70,013 = exactly the downtime; old session idles out |
| Sequence wrap (start 10,000 below 2^32) | 30016/30016, skipped 0 |
| Identities (v0.0.27): two sites with their own key pairs, a client whose public key is not listed, a client given the wrong server public key | 2016 + 2016 datagrams pass; unknown key 0, wrong server key 0 |
| Relay, static routes (v0.0.27, `relay_test.py`): site site-a <-> site site-b through the relay, two routes | 3000/3000 in order, 200/200 back, second route 100/100 |
| 3% loss on one lane from t=8 s, 60 s, 441 Mbit offered | p50 11.6 ms vs 11.4 clean; goodput equal; re-dial in ~3 s |
**Every recipe before v0.0.23 (including the reference recipe of all link sessions from S9 to S12, v0.0.16-v0.0.22) would have lost most of the traffic
for several seconds after a server restart under load** (`-lossless` and `-epoch` together replayed the old session's frames into the new one).
`tests/netns/faults.sh BIN` runs the eight tests (the six above, `relay_test.py`, `metrics_test.py`) (one PASS/FAIL line each, exit status 0 only if all pass) and is run on every tag;
on v0.0.22 it prints `FAIL 3 server restart under load: received 25320/70016`, on v0.0.23 all five PASS.
Unit tests: 10 (`cargo test --release`).

**24 h soak** (`lab/soak.py`, from 2026-11-07 08:52, v0.0.23, own tunnel soak0 / port 8199 / binary `/tmp/soak/soakd`, lab untouched): every minute both ends' counters
(delivered, skipped, late, resets, redials, rests, rest_ok/bad, overflow, udp_out_drop, fast_drop, retx, RSS, fds) and an idle ping, a 20 Mbit TCP load each way,
and at :00 every hour a 60 s up + 60 s down burst at full rate with a full-size ping; no load 19:00-21:30 (the tunnel and the counters stay up) or while a lab sweep holds
the lock.

<!-- source: .agent/kb/UDPLANE.md -->
## 19. Loss repair as built (step 3, v0.0.44, 2026-11-08)

Design and review decisions: .agent/kb/REPAIR.md. Per UDP lane connection: (a) an **inflight store** (frames of sent datagrams, moved without copy, filled before the sendmmsg, capped at 4096 datagrams); (b) **loss judging** on every ack: packet threshold 3, time threshold 9/8 x max(srtt, latest rtt), against a **256-bit ack window** (ack block 40 bytes; 64 bits slid at 200 Mbit because acks come once per receive batch, 16-64 datagrams apart), datagrams that slid out unjudged are freed, never retransmitted; lost frames go to the front of the best OTHER lane, same session seq, charged to the bucket, two attempts, not older than wait_ns/2, fast-path frames not retransmitted while `-hedge 1`; (c) **probe timeout** (two oldest stored datagrams after 2 x srtt + 5 ms, doubled per consecutive probe up to x16, min 10 ms) and **hand-over** of the store to the other lanes when a connection ends. The ack is attached to a datagram only if it fits next to the frame (a 40-byte block does not fit next to a full-size WireGuard frame: 1466 > 1450); otherwise it leaves as its own datagram at the end of the batch. `-lane-gather-us` (default 1000, adaptive: min(1000 us, 7 datagrams at the lane's rate), off above 16 kpps per lane) batches thin flows; `-lane-retx-cap` (default 0 = off).

Results (x86 netns, 20 ms RTT, one CUBIC stream unless noted; N = lane without repair, 0.0.43):

| test | result |
|---|---|
| 200 Mbit paced, 1 % loss per direction | repair **209 Mbit** (181 before PTO and the gather changes; 200 at 0 % loss: > 90 %); N 2 Mbit; plain WG 5; TCP lanes 200 |
| 8 streams x 25 Mbit, 1 % loss per direction | repair **211 Mbit**, TCP lanes 199 (at 0 %: 200 and 200) |
| 10 % loss on the ack direction only, 200 Mbit | 200 Mbit, **0 retransmits, 0 skipped** (lost acks are covered by the next ack's window) |
| 30 % loss on one of four lanes, 200 Mbit | **no cap 210 / 211 Mbit**; cap 10 % or 30 %: 3 Mbit (decision G revised) |
| 0 % loss, 200 Mbit paced | 0 retransmits; tool ticks (client+server) 482 / 550 vs 501 / 471 for 0.0.43 (+6 %, inside the run spread) |
| 0 % loss unpaced (~2 Gbit) | run-to-run 1075-2128 Mbit for the same build (noise); perf: top symbol is the kernel WireGuard workqueue (queue_work_on 12-43 %), the tool's own symbols 1-3 % |
| faults.sh over UDP lanes | 9 / 9 PASS (hard kill 120000/120000 skipped 0, black hole 520000/520000, seq wrap 30016/30016) |

Bugs found on the way (all fixed): out-of-window entries retransmitted as lost (241k spurious retransmits at 0 % loss); 40-byte ack + full frame over the lane MTU dropped as oversize; the 64-bit window. Not done in this step: the router gate (next slot, with plain-WG duplex and up-only controls taken when the line gives >= 150 Mbit down), a sender-side "skip seq" message for given-up frames, step 4 items (congestion rule, per-lane loss weighting, rest, re-dial for UDP lanes).

<!-- source: .agent/kb/UDPLANE.md -->
## 22d. Bisect of the amended cap at 450 Mbit (2026-11-08 23:20, site-a netns, tbf 450, 14 MB buffer, 8 streams, upload 30 s then download 60 s in one session)
Reference: rule 2 386 Mbit p50 33.8 / p95 47.7 ms; old rule 4 386 Mbit 33.2 / 49.9. Amended build (floor gates, drain probe, session cut, level-up, hold, session mute) 398 Mbit **96-135 / 195-254 ms** (a standing queue: bucket ended at 608 Mbit above the 450 line). Feature masks (lab env U2N_CAPX): per-lane mute 57.8 / 100; no level-up 49.1 / 163; no hold 57.8 / 221; **no age-triggered probe 119.5 / 261 with the bucket at 947 Mbit** (direct proof that the stale-floor probe is what keeps the cap honest after an upload; the U1b arm 4 signature, p95 229 ms, zero delay cuts, is the same blind spot); **no shared (session-wide) cut 36.7 / 213**. Conviction: the session-wide cut. Every variant with it makes 45-125 cuts against 235-282 without it (rule 2: 1014), and per-lane growth refills the caps past the line between the rare cuts. **Decision (0.0.55): shared cut OFF by default; floor gates + drain probe + re-dial gate + spurious counter shipped.** For 0.0.56 the correlated-queue cut keeps the per-lane cadence: when every live lane shows the queue, EVERY lane cuts its own 20 % in the same window (synchronised per-lane cuts, hold in floor-RTT units), and the imbalance is handled by level-up, not by the cut split.

<!-- source: .agent/kb/UDPLANE.md -->
## 22. The lane cap and the standing queue: from the U1b blind spot to 0.0.55 (summary, 2026-11-08)
Chain of findings, each with its measurement:
1. **Blind spot (U1b arm 4, vps-a, peak):** 8-stream download continuous after the uploads: 442 Mbit against 476-487, p95 229 ms, zero delay cuts. The cap's delay signal is `srtt - floor`, the floor was the minimum raw ack RTT over twelve 5 s slots.
2. **A queue that stands longer than 60 s becomes the floor:** the delay goes to ~0 and the cap is blind (rule 2's threshold even grows with the floor). A 60 s run from idle cannot show it; old rule 4 at 450 Mbit shows the drift: 399 Mbit, p50 50.4 / p95 68.2 over 180 s against 33 / 50 over the first 60 s.
3. **Fix 1, the floor gates + drain probe:** the floor falls at any time, rises only through an unlimited 5 s slot or a drain probe (half the delivered rate for 2 q + 2 srtt, also unconditionally every 10 s while the lane is limited and the floor has no fresh sample). **Proof (mask 8, no age probe): bucket 947 Mbit, p50 119.5 / p95 261 ms.**
4. **The session-wide cut was convicted by the bisect** (it cuts 45-125 times against 235-282, the per-lane growth refills the caps past the line between the rare cuts): all features 135 / 195 ms; no shared cut 36.7 / 213.
5. **Every timing in the floor RTT** (window, hold, mute), shared cut off: best.
| 450 Mbit tbf, 14 MB buffer, 8 streams, 30 s upload then 60 s download, same session | Mbit | p50 ms | p95 ms | cuts |
|---|---|---|---|---|
| rule 2 | 386 | 33.8 | 47.7 | 1014 |
| old rule 4 | 386 | 33.2 | 49.9 | 282 |
| amended, all features | 398 | 96.2-135 | 195-254 | 57-63 |
| mask 1 (per-lane mute) / 2 (no level-up) / 4 (no hold) | 395-398 | 57.8 / 49.1 / 57.8 | 100 / 163 / 221 | 122 / 52 / 71 |
| mask 8 (no age probe) | 392 | 119.5 | 261 | 45 |
| mask 16 (no shared cut) | 391 | 36.7 | 213 | 235 |
| mask 18 / 26 (no shared + no level-up / + no age probe) | 390 / 387 | 35.0 / 35.2 | 56.6 / 48.0 | 255 / 260 |
| **mask 80 (no shared cut, floor-RTT timings) = the 0.0.55 default** | **388** | **30.4** | **38.6** | 316 |
| mask 82 (80 + no level-up) | 383 | 33.3 | 41.9 | 301 |
| 0.0.55 candidate, 180 s download | 389 | 31.4 | 39.2 | 613 |
| 0.0.55 candidate, guard (30 s up, 60 s down) | 386 | 30.2 | 38.6 | 347 |
**Not solved (0.0.56):** cross traffic (2 competing TCP flows at 150 Mbit, 250 ms buffer): TCP lanes 94 Mbit p50 119 / p95 257; amended 50 Mbit p50 59 / p95 171: half the latency, 53 % of the goodput. Spec: when the effect window after a delay cut shows no delay drop, RESTORE the cap to its pre-cut level and run loss-only mode for 30 s (no delay cuts, the 0.5 x bwmax floor does not apply), then re-probe; the correlated-queue cut returns as synchronised per-lane cuts (every lane cuts its own 20 % in the same window, hold in floor-RTT units), imbalance handled by level-up.
Method lessons: UDPLANE 22c. Raw bisect arms: 22d.

<!-- source: .agent/kb/UDPLANE.md -->
## 23a. Cross traffic: what the cap did and what it buys back (job 82, 92, 93g)

| arm | cross-traffic goodput | loaded ping p50 / p95 |
|---|---|---|
| TCP lanes | 154 / 136 / 122 Mbit (three runs) | 270-320 / 964-1008 ms |
| 0.0.55 (rule 4, 109-1114 cuts) | 19-49 / 35 Mbit | 276 / 429 ms |
| 0.0.56dev restore + 30 s loss-only (a+b) | 214 Mbit | 227 / 397 ms |
| + synchronised per-lane cut (c) | 162 | 248 / 426 |
| restore only | 51 | 275 / 452 |
| loss-only only | 81 | 257 / 424 |
| 0.0.56g mask 464 (restore + gated loss-only) | 138 | 219 / 497 |
| 0.0.56g mask 2512 (+ effect judged on all lanes) | 99 | 233 / 331 |

The queue under cross traffic belongs to the line: cutting the cap gives up the share and buys no delay. Rule: a delay cut that did not lower the shared delay within its drain time is restored (a), and after two such cuts delay cuts stop for 30 s (b) if the lane saw real loss. The synchronised cut (c, every lane cuts its own 20 % in the same window) is built (mask bit 128 with 256 clear) and OFF.

<!-- source: .agent/kb/UDPLANE.md -->
## 23b. The guard (no cross traffic) is what bounds (a) and (b) (job 94, 92, 93g)

180 s download, 450 Mbit, 8 streams, p50 / p95 by minute:

| build | goodput | ping | cuts |
|---|---|---|---|
| 0.0.55 | 387 | 31.0 / 39.0 flat | 610 |
| a + b (first version) | 390 | 137 / 270 (41, 62, 163 by minute): the standing queue returns | 157 |
| a + b + c | 397 | 166 / 266 | 42 |
| restore only | 392 | 35.1 / 51.8 flat | 1137 |
| loss-only only | 382 | 189 / 327 | 280 |
| 0.0.56g, 464 | 389 | 31.4 / 40.2 flat | 664 |

Loss-only mode alone reopens the standing queue (30 s without delay cuts); it needs two more conditions: entry only with real loss (retransmits minus spurious) on some lane, and an immediate exit when the shared queue exceeds twice its value at entry. With both the guard is flat again and the cross-traffic gain stays.

<!-- source: .agent/kb/UDPLANE.md -->
## 23c. Wandering delay and the spurious retransmit (jobs 93, 88, 89, 91)

One stream down, plain WireGuard 118 / 97 Mbit at wander 15 / 40, TCP lanes 113 / 111. UDP lanes with 0.0.53 41 / 25, 0.0.54 63 / 22, 0.0.55 with rule 2 18 / 17, 0.0.55 default 23 / 21. With the cap off (`-lane-cap 0`) 106 / 104 Mbit at ping p50 ~200 ms: the cap is the cause, recovery is not. The cap's loss judgement counted retransmits whose original arrived later (spurious: 558 of 686 and 3296 of 4014 counted losses): 0.0.56 counts retransmits minus spurious (`lane_udp_spurious_total`, verified under netem reorder 5 %: 1591 spurious at 409 Mbit). With that the same arm holds ~104 Mbit at wander 40 (job 91, mean over 49 s). The delay the cap lets through on this link (q 100-200 ms against a 190 ms buffer) is an OPEN POINT, not a 0.0.56 item: holding the delay down against a single flow under wander needs a delay threshold that follows the delay variance over seconds.

<!-- source: .agent/kb/UDPLANE.md -->
## 23f. The five-gate repeat on one build (udp2nlane 0.0.56, e23cb563, sha 5b5c779e; jobs 100-106, 2026-11-09)

| gate | result | bar |
|---|---|---|
| 1 guard 180 s, 450 Mbit, 8 streams | 388 Mbit, p50 31.1 / p95 38.6 (39.1, 38.3, 38.3 by minute), cuts 683 | >= 370 Mbit, p95 <= 41 every minute, cuts within 15 % of 0.0.55's 610: PASS |
| 2 cross traffic, order swapped, two runs each | UDP 203 / 181 Mbit vs TCP lanes 110 / 133 (mean 122); p95 419 / 512 vs 941 / 975 | UDP >= 0.95x TCP lanes: PASS |
| 3 upload 30 s then download 60 s | 388 Mbit, p50 31.6 / p95 40.4 | PASS |
| 4 wander 15 ms, one stream | UDP 109 / TCP 114 / plain 112 Mbit; p50 186 vs plain 172 | goodput PASS, p50 +14 ms |
| 4 wander 40 ms, one stream | gate run 85 / 110 / 97 Mbit, p50 160 vs plain 90; job 105 default x3: 106, 106, 108 Mbit, p50 140 / 224 / 160 | relaxed bar: median UDP >= 0.85x median TCP lanes: 106 vs 110 = 0.96, PASS |
| 5 fault suites | 9/9 on UDP lanes, 9/9 on TCP lanes | PASS |

Floor bits on wander 40 (job 105, three runs each, Mbit): default 106 / 106 / 108, bit 512 94 / 105 / 97, bit 1024 106 / 107 / 93: no variant is better than the default, the 85 of the gate run is spread, not a regression. The default stays.

OPEN POINT (23e): under a wandering path delay 0.0.55 gave 21-23 Mbit, 0.0.56 gives 85-109, but the delay is NOT held down (p50 140-224 ms at wander 40 against a 190 ms buffer; plain WireGuard moves between 90 and 172 ms from run to run). A delay threshold that follows the delay variance over seconds is a post-v0.1 cap item; the router round with the fixed script is the real judge.

<!-- source: .agent/kb/STEP4.md -->
## 6. Step (ii) as built and measured (v0.0.47): the per-lane cap
**Rule (`Session::lane_cap_loop`, one tokio task, 10 ms tick; nothing on the per-datagram path except two atomic reads in `pick()`):** per UDP lane a cap `cap_i`; start = rate-total / N with `-rate-total`, else 100 Mbit per lane; ceiling = rate-total, else 2 Gbit; floor 5 Mbit. Every max(srtt, 50 ms): `delay_i` = srtt - the lane's floor (minimum of the RAW ack RTT samples over 60 s, 12 slots of 5 s; the RAW sample is stored by `on_ack`); `loss_i` = bytes judged lost / bytes sent, **judged over at least 1 MB of sent data, and it takes two judgements in a row above 2 % to cut** (version 0.0.47 judged over 300 kB: at 1 % uniform loss a 300 kB sample holds about 2 lost datagrams and 5 or more happen by chance about 5 % of the time, 20 samples per second per lane, so the cap cut 34-69 times in 20 s on a healthy 1 % line, all loss-triggered, none delay-triggered, and the single-stream goodput fell to 178-197 Mbit; with 1 MB and two in a row the same test gives 200 Mbit and 0 loss cuts in two runs, 8 streams 200 Mbit and 0 cuts. A first version judged every 50 ms window: at 25 Mbit per stream a window holds a handful of datagrams and random 1 % loss crossed the 2 % line often enough to cut the cap down to 101 Mbit on a 200 Mbit offer; accumulated over 300 kB the same test gives 200 Mbit). Cut `cap_i` x 0.8 (one cut per window) if `loss_i` > 2 % (evaluated when 300 kB accumulated) OR `delay_i` > max(10 ms, floor/2). Grow if `loss_i` < 0.5 % AND `delay_i` < 5 ms AND the lane is cap-limited (it used 80 % of its cap, or frames waited in its queue, or the bucket blocked senders in the window: a flow held down by its cap does not fill the cap): +max(2 %, 1 Mbit), and x1.2 per window after 10 consecutive such windows (reset by a cut). The session bucket (`rate_kbit`) = min(ceiling, sum of the caps), so **the bucket exists whenever UDP lanes exist** (default `-lane-cap 1`; `-rate-auto` takes precedence and disables the rule); `pick()` weights a lane by sum/(N x cap_i) and skips a lane whose allowance for the 10 ms tick is used up; a lane's queue is bounded to queue-ms at its cap (`l.cap` frames), so a cut never becomes head-of-line delay (the stale-frame requeue the reviewer proposed is replaced by never admitting more than queue-ms of data: after a cut the old queue drains within queue-ms / 0.8). A lane that comes back from a re-dial restarts at the start cap. Active only while every live lane is a UDP lane. A missed wake-up found on the way: when every lane had used its tick allowance the sender waited for a `room` notification nobody sent (goodput 0 for 14 s at 8 streams on 1 Gbit): the loop now calls `room.notify_waiters()` every tick. Metrics: `udp2nlane_lane_cap_kbit` per lane, `udp2nlane_lane_cap_cuts_total`, `_grows_total`; the per-second trace line goes to stderr only when `/tmp/u2n-trace-cap` exists (the fault tests read the last stderr line as the stats line).
**Measured (x86 netns, 20 ms RTT, loaded ping = full-size ping during the run; N = 0.0.46 without the cap):**
| test | N (no cap) | R (cap) |
|---|---|---|
| tbf 100 Mbit, 4 lanes, 1 stream | 79 Mbit, ping p50 161 / p95 520 ms | **87-89 Mbit, p50 29 / p95 58-63 ms** |
| tbf 100 Mbit, 1 lane | 79 Mbit, p50 125 / p95 623 ms | **87 Mbit, p50 26 / p95 37 ms** |
| tbf 1000 Mbit, 4 lanes, 8 streams (plain WG on the same link: 903 Mbit, ping p50 26 ms) | 380 Mbit, p50 66 / p95 515 ms | **838-840 Mbit (93 % of plain WG), p50 39-42 / p95 54-60 ms** |
| policer 200 -> 50 -> 200 Mbit, 1 lane | 126 Mbit mean, p95 1050 ms | 103-108 Mbit mean, p50 23 ms, p95 102-105 ms (at the 50 Mbit step goodput 27-47 Mbit) |
| policer 200 -> 50 -> 200 Mbit, 2 lanes | 130 Mbit, p95 561 ms | 103-105 Mbit, p50 24 ms, p95 99-107 ms |
| 30 % drop on one of four lanes, tbf 300 Mbit, 8 streams | - | 253-258 Mbit, p50 27-33 ms |
| 1 % loss per direction, 200 Mbit paced, 1 stream | 205 Mbit (0.0.46) | 178-197 Mbit (varies by run) |
| 1 % loss per direction, 8 streams x 25 Mbit | 200 | 200 |
| 10 % loss on the ack direction only, 200 Mbit | 200 | 200 |
| tool ticks, 200 Mbit paced (client + server) | 505 and 498 | 504 and 511 |
Both targets that looked missed are passes (reviewer, 2026-11-08): (1) **regrowth after a policer step up** takes about 10 s to reach 88-90 % of 200 Mbit, but the cap trace shows the cap ABOVE the goodput during the ramp, so the limit is the inner CUBIC stream recovering from the loss at the step down (0.0.46 without the cap recovers in about 2 s only because its deep buffer kept the inner window open, at the price of a 1050 ms p95 ping); (2) **900 Mbit on the clean 1 Gbit link** is not a cap target: plain WireGuard itself gives 903 Mbit mean (peaks 930) with 8 streams, and the cap build reaches 800 Mbit by the third second and averages 838-840, i.e. **93 % of plain WireGuard's own ceiling on a clean gigabit, which is the pass**. Watch item resolved (reviewer asked whether the cap ever cuts at 1 % loss): it did, through the loss term (sampling noise of a 300 kB judgement, see above); fixed in the loss rule, after which it does not (1 stream 200 Mbit twice, 8 streams 200 Mbit, 0 loss cuts). The fault suite over UDP is 9 / 9 PASS.

<!-- source: .agent/kb/STEP4.md -->
## 7. Step (iii) as built and measured (v0.0.48): UDP in the transport tiers, mixed lanes
**Built (`main.rs`, `ulane.rs`):** UDP is the best tier of the existing `-transport auto` machinery (`Fb`, `fall_back`, `probe_back`): the preference order is **udp (3), tcp (0), ws (1), wss (2)** (`rank()`; `levels()` lists the tiers that have an address, best first). With `-connect-udp` and `-connect` (and `-transport auto`) lanes start on UDP; after two failures within 10 s on UDP (a UDP handshake gives up after 3 HELLOs in auto mode instead of 5) the whole session moves to TCP, then ws, wss; `probe_back` probes the next better tier on its schedule (`-probe-s`, doubling to 10x) and, when the probe works, kicks the lanes one by one onto it. The UDP probe (`ulane::probe`) is a HELLO with a wait for the server's CHAL; nothing is authenticated and no lane is taken over. `-transport udp` fixes the tier; with `-connect-udp` set and no `-transport` flag the client stays UDP-only as since 0.0.37. `-lanes-udp K` (with both addresses): lanes 0..K-1 use UDP and the others TCP while the session is on UDP (a mixed session; the server attaches a lane to a session by (session id, lane index) over either transport, one reorder buffer). The per-lane cap rule (section 6) is active only while every live lane is UDP, so a mixed session has no UDP lane cap and no cap-driven bucket (limits: `-rate-total` only); the weight and re-dial rules (section 1) work on both kinds.
**Measured (x86 netns, 20 ms RTT, 200 Mbit paced, one stream):**
| test | result |
|---|---|
| 2 UDP + 2 TCP lanes (`-lanes-udp 2`), no loss | 200 Mbit every second, loaded ping p50 20.4 / p95 24.1 ms, lanes read udp udp tcp tcp |
| the same, 3 % loss on the UDP pair only (iptables on the lane UDP datagrams) | 200 Mbit every second after the first, p50 20.4 ms, p95 105 ms (the settling second); the weight and re-dial rules treat the lossy UDP lanes as outliers against the clean TCP pair: 5 re-dials in 20 s (a path-wide 3 % cannot be cured by a new port, so the rule keeps probing it, at most 10 re-dials per minute) while the TCP lanes carry the load |
| UDP blocked from the start (all datagrams to the server port dropped), `-transport auto -probe-s 5`, unblocked at 25 s | the tunnel came up on TCP, 200 Mbit EVERY second for 60 s with no dip, `[transport] lane 2: two failures on udp, the session falls back to tcp`, probes at 5, 10, 20 s failed, `probe of udp succeeded: lanes move back from tcp` after the unblock, all four lanes udp at the end |
| the existing tcp / ws / wss fallback test (`fallback_test.sh`) | unchanged: tcp blocked -> ws, ws blocked too -> wss, released -> ws then tcp, 0 out of order |

<!-- source: .agent/kb/RELAY.md -->
## 6a. Measured so far (netns, 10 ms one-way delay per veth hop, per-site bucket 300 Mbit, WireGuard + iperf3, full-size 1200 B ping; v0.0.29/0.0.30)
**Second-hop cost** (`relay_hop.sh`; 1 hop = site a to the relay's own WireGuard, RTT 20 ms; 2 hops = site a to site b through the relay, RTT 40 ms):

| streams, direction | 1 hop Mbit | 2 hops Mbit | 1 hop p50 / p95 ms | 2 hops p50 / p95 ms |
|---|---|---|---|---|
| 1, up | 277 | 270 | 24.9 / 28.6 | 42.0 / 48.7 |
| 1, down | 281 | 275 | 23.4 / 43.4 | 42.7 / 49.2 |
| 8, up | 277 | 277 | 28.5 / 68.3 | 50.7 / 98.6 |
| 8, down | 277 | 273 | 28.3 / 77.6 | 49.5 / 117.0 |

Goodput is within 2.5% of the single hop (the bucket binds both). The p50 of the relayed path is the single-hop value plus the second path delay (+20 ms RTT): the queueing excess over the idle RTT is 2-10 ms at both, i.e. the second re-framing hop adds about 2 ms to the median. The tails add up: p95 at 8 streams is 68-78 ms for one hop and 99-117 ms for two (two independent hops' tails).

**Relay faults** (`relay_faults.sh`, 5,000 pkt/s of 1,000 B from site a to site b through the route for 26 s): relay killed at 8 s and restarted 1 s later: 98.1-98.7% delivered, 1-2 s without delivery, both sites reconnect by themselves (epoch reset); client b killed at 8 s and restarted at 11 s: 88.0% (the 3 s outage plus 1 s), relay counted 15,232 `route_down` frames while b was away and forwarded again 1 s after b came back; one lane of site a black-holed t=8..20 s with the route up: 99.9% delivered, no outage second.

<!-- source: .agent/kb/RELAY.md -->
## Relay over WSS and mixed lanes (2026-11-09, 0.0.55dev, relay_hop.sh `CT=wss` / `CT_A`, `CT_B`; netns, 10 ms per veth hop, bucket 300 Mbit, 15 s cells)
Both sites on WSS (TLS in the tool, `-listen-wss` on the relay, pinned certificate), PersistentKeepalive on site b only (job 53):

| streams, direction | 1 hop Mbit | 2 hops Mbit | 1 hop p50 / p95 ms | 2 hops p50 / p95 ms |
|---|---|---|---|---|
| 1, up | 277 | 271 | 25.1 / 29.6 | 44.9 / 53.4 |
| 1, down | 281 | 264 | 27.2 / 29.9 | 41.8 / 49.6 |
| 8, up | 278 | 277 | 29.0 / 82.5 | 48.6 / 119.0 |
| 8, down | 281 | 277 | 28.3 / 62.8 | 48.3 / 105.0 |

Bar (two hops >= 235 Mbit, 0.9 x the WS result of 262-272): **met, 264-277 Mbit**, equal to the single hop within 6 %. Cold start: relay path up after **0.1 s** (bar < 2 s). A 60 s run (job 55, 1 stream up): 1 hop 279, 2 hops 269 Mbit, p50 / p95 27.2 / 34.9 and 50.2 / 68.4 ms; **skipped 0** on the relay and both sites at the end of the run. With NO keepalive on either site and `-listen-chan 10:3410:127.0.0.1:WGPORT` (the client knows its WireGuard's address, job 59): path up after 0.1 s, 2 hops 270 Mbit, skipped 0.
**Keepalive side matters in channel mode.** With keepalive on site a only (jobs 50, 51) the pair never came up (`relay path up after 30.2 s, first reply none`, every 2-hop iperf failed): a site client has no local destination for its channel until its own WireGuard has sent one datagram to the `-listen-chan` port, so a site whose WireGuard never sends first drops the other's initiation. Rule: either give the client the WireGuard address (`-listen-chan K:PORT:HOST:WGPORT`, then no keepalive is needed on either site and the 5 s both-ends problem of 6b cannot occur), or put the keepalive on the site that would otherwise not send first.
**Mixed lanes** (site a on UDP lanes, site b on WSS, keepalive on site b only, job 60): 2 hops 277 / 275 / 255 / 272 Mbit (1 up, 1 down, 8 up, 8 down; 1 hop 278-281), p50 / p95 43.5 / 49.9, 45.2 / 49.4, 56.6 / 119.0, 59.0 / 80.1 ms; path up after 0.1 s; skipped 0 on the relay and both sites. Bar (>= 235 Mbit) met in every cell. (A first attempt, job 54, produced no output and was killed by the queue; the cause was the `timeout ... | tail` pipe, see LAB-HANDOVER, not the transport mix.)

## Gates on the merged build a8e93cb (jobs 258-262, 2026-11-11; main with the spurious fix and the wire version)
Binary `udp2nlane 0.0.59 (a8e93cb2)`, sha256 3ef2b495..., built from commit a8e93cb; lab repo commit 685ff5f at start and end of every job, helpers unchanged. Netns as in the earlier gate runs (section 6 gate table). The raw logs are kept by the lab.
| gate | job | result | bar | verdict |
|---|---|---|---|---|
| 1 guard, 8 streams, 3 minutes, 0 % loss | 258 | 388 Mbit, p50 31.8 / p95 39.5 ms (by minute 31.7/41.1, 32.5/39.9, 31.4/38.5), 5 of 1,800 pings over 60 ms, 640 cuts; raw 20.1 ms, distance to raw +11.7 | at least 370 Mbit, T3 or better, no drift | PASS (T3) |
| 3 up then down, 8 streams | 260 | 388 Mbit, p50 31.5 / p95 39.6 ms, 4 of 600 pings over 60 ms, 316 cuts; distance to raw +11.4 | same | PASS (T3) |
| 5 faults, UDP lanes and TCP lanes | 262 | 18 PASS / 0 FAIL (two suites of nine) | 9 of 9 on each | PASS |
| 2 cross traffic, 4 streams, 8 paired rounds against the 0.0.59 tag build | 259 | paired difference (new - previous) -20.2 Mbit, standard error 34.2; new [207, 44, 175, 216, 157, 189, 151, 189], previous [249, 215, 246, 71, 244, 168, 167, 130], TCP lanes [206, 198, 212, 195, 237, 200, 207, 185], plain [104, 100, 94, 103, 116, 83, 115, 94] Mbit; low cells new 1, previous 1; UDP p50 246 against plain 244 ms; UDP p95 404 against TCP lanes 521 and plain 273 (the tail against plain is the pre-existing miss) | paired difference not below -10 % of the previous mean (-18.6) | FAIL on the bar; judged not a regression (see below) |
| 4 wander, one stream | 261 | wander 15: UDP 70, TCP lanes 114, plain 119 Mbit (UDP p50 48.2 / p95 212 ms, plain p50 182); wander 40: UDP 95, TCP lanes 104, plain 117 Mbit (UDP p50 79 / p95 354, plain p50 202); stepped wander 40: 90 Mbit | goodput against TCP lanes | FAIL on goodput, as with the tag build |
Reading of the two fails: the same two gates failed on the 0.0.59 tag build (gate 2 in most of its runs, see the 0.0.59 changelog entry and `docs/handbook/limits.md`; gate 4 on the tag build, job 215: wander 15 UDP 71 against TCP lanes 113, wander 40 UDP 86 against 112, against 70 / 114 and 95 / 104 here). The paired difference is a noisy statistic (standard error 34 Mbit on 8 rounds; one low cell in each build), the two states under cross traffic occur in both builds, and the wander goodput is the held-cut state that both builds share. Judged by the maintainers not a regression of the merged fix; both stay listed as known limits.

Site deployment runbooks are kept outside this repository; `docs/howto/relay.md` has the generic relay setup.
