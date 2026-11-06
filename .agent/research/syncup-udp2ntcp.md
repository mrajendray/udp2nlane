# Sync-up: udp2ntcp (our own UDP-over-N-TCP tool), state at v0.0.4

## 1. Goal and link
Unconfigured CUBIC devices behind a site-a gateway should get **>=450 Mbps up and down** through a WireGuard tunnel to a relay VPS, with low latency under load (ideal median ping ~20 ms, <100 ms acceptable). No inbound ports at site-a, no endpoint changes, no split-TCP proxy.
Link site-a <-> relay: 21 ms idle RTT, ~520 Mbps fibre, **upload direction is lossy** (worse at evening peak), download clean. Relay: 4 vCPU. All numbers below are off-peak (08:50-10:45 local), site-a <-> relay only.

## 2. Why a custom tool
Per-flow lanes pin one stream to one TCP lane, so a single stream is limited by one lane's buffer (small buffers = low latency but slow single streams; big buffers = fast but ~200 ms loaded ping). Per-packet striping with plain WireGuard failed (reordering breaks the inner TCP); MPTCP did not reach the speed. udp2ntcp stripes each packet over N TCP lanes and restores the order at the far end.

## 3. How it works (v0.0.4, Rust, tokio)
```
WireGuard --UDP--> client ==N outbound TCP lanes (BBR)==> server --UDP--> WireGuard
```
- Frame = length u16 (bit 15 = fast-path flag) + sequence u32 + payload. One session = N lanes (handshake: session id, lane index, HMAC of a shared key).
- **Send:** a datagram goes to the lane with the lowest score = queued frames + health penalty. Lanes in RTO or TCP Recovery/Loss are skipped (if all are flagged, the least loaded is used). A lane's queue limit is `-queue` frames, or a time budget (`-qdelay`) at the lane's BBR pacing rate (floor `-queue`, ceiling `-qmax`). Over the limit on every lane = **tail drop** (a dropped datagram does not take a sequence number). Datagrams <= `-fast` bytes (150) skip the sequence number and the reorder buffer, go to the front of the least loaded lane, optionally also to a second lane (`-hedge`; WireGuard's replay window drops the copy).
- **Writer:** per lane, frames are batched (<=14 KB) straight into the socket; the queue count drops only after the kernel accepted the bytes. Socket options per socket: BBR, TCP_NODELAY, TCP_NOTSENT_LOWAT (`-lowat`, 64 KB), buffers autotuned.
- **Receive:** lane readers send (seq, payload) to one reorder task (no lock) that owns a fixed ring of 8192 slots. In-order packets are delivered at once (batched with sendmmsg); the others wait. A gap is skipped after the wait (`-wait` 15 ms; `-adaptive` makes it 2 ms + 1.5 x lane RTT spread, clamped to [`-waitmin`, `-wait`]); packets arriving after their gap was skipped are still delivered ("late"). The timer is armed from the waiting packet's arrival time.
- **Health:** every `-poll` (25 ms) TCP_INFO is read per lane: new retransmits -> penalty, ca_state Recovery/Loss -> large penalty and skip, RTT -> reorder wait, pacing rate -> queue budget.
- **Lane death:** frames left on a dead lane are re-queued on the other lanes (implemented, NOT verified: both loopback attempts to reset a single lane failed to do so).
- Other: recvmmsg/sendmmsg batching (`-batch 32`), lock-free send path, recycled packet buffers.

## 4. Versions and results (real link, 4 lanes, queue 16, wait 15 ms, 15 s runs with 3 s omitted, 3 repeats, mean Mbps up/down)
| Version | What changed | 1 stream | 8 streams | ping p50 8 str. (up/down) | relay CPU |
|---|---|---|---|---|---|
| v0.0.1 | first Rust port (base flags) | 189/244 | 125/255 | 32/20 | 30% |
| v0.0.2 | no sequence number burnt by a drop, time-budget queue, health, adaptive wait, fast path, hedging, batching, buffer reuse. Same flags as v0.0.1 | 217/231 | 238/370 | 20/20 | 39% |
| v0.0.2 | all features, run A (09:42) | 264/395 | 392/460 | 22/42 | 41% |
| v0.0.2 | all features, run B (10:00) | 81/451 | 232/450 | 19/52 | 34% |
| v0.0.3 | tokio channel per lane, reorder task without mutex | 260/291 | 430/450 | 32/44 | 40% |
| v0.0.3 | same, fast path off | 86/336 | 237/436 | 44/49 | 27% |
| v0.0.3 | alternating test, 2 runs combined | 97/404 | 240/449 | 18/37 (worst reply 59/142) | 33% |
| **v0.0.4** | socket-direct batch writer, reorder timer from arrival time, ca_state health, requeue on lane death; alternating test, 2 runs combined | **186/289** | **362/463** | 19/42 (worst 62/120) | 41% |
| v0.0.4 | + `-poll 5ms -qmax 64` (1 run) | 86/233 | 227/447 | **17/26 (p95 27/44, worst 49/58)** | 38% |

Alternating-test individual runs (v0.0.3 / v0.0.4 / v0.0.3 / v0.0.4), 8-stream upload: 216 / 313 / 264 / 410; 1-stream upload: 56 / 132 / 139 / 239. 1-stream download: 360 / 238 / 449 / 339.
Loopback CPU per delivered packet (both ends, 4 lanes, 100k pps x 1380 B): v0.0.1 14.9 us, v0.0.2 14.7 us (13.8 with batching), v0.0.3 15.2 us (13.4 with batching). Busiest core on the real link: 7-10% site-a, 34-53% relay. **CPU is not the limit.**

## 5. Other approaches measured on the same link (mean Mbps up/down)
- Production today (4 per-flow lanes, big buffers): 1 stream 454/449, 8 streams 478/483, loaded ping ~220/200 ms.
- Separate buffers (4 per-flow lanes, tcp 64M / udp 1M / lowat 64K): 422/432 and 446/481, ping 30/49 ms.
- Shared CAKE in front of the lanes (505 Mbps, rtt 150, 64M/2M/128K): 320/269 and 443/461, ping 21/19 ms, but relay CPU 69%.
- MPTCP carrier: 1 lane x 8 subflows reaches ~20 ms ping but only 160-260 Mbps; 4 lanes x 2-4 subflows 320-390. Per-packet striping: 9-80 Mbps (failed).

## 6. What we know
- v0.0.1 -> v0.0.2 is a clear gain (8 streams 125/255 -> 238/370 with identical flags); the largest single cause was dropped datagrams burning sequence numbers (the receiver waited for packets that never existed). Features add a further ~60%.
- The fast path is safe with WireGuard and helps (v0.0.3 without it: 237/436, worse ping).
- v0.0.4 vs v0.0.3 (alternating): clearly better 8-stream and 1-stream upload, same 8-stream download, **worse 1-stream download** (289 vs 404; cause unknown). `-poll 5ms -qmax 64` gives the best latency of any run but lower upload.
- Run-to-run noise on this link is large (same build: 1-stream upload 56..139 or 132..239 between two runs); single comparisons are unreliable, hence the alternating (ABAB) method.
- **The tool is still behind tuned per-flow lanes for a single stream** (best 1-stream upload 264 vs 422-454) and behind the 450 goal for upload. It is ahead for loaded latency (18-45 ms vs ~220 ms without tuning) and its 8-stream numbers (362-430 up, ~460 down) are near the goal.

## 7. Open questions
1. Why is single-stream **upload** so much weaker than 8-stream upload (186 vs 362)? Candidates: a single CUBIC flow reacts to every late/dropped packet; per-lane head-of-line stalls on the lossy uplink; the tail drop of an encrypted packet at the lane queue. Counters to read: late, skipped, drops per run (the tool prints them with `-stats`).
2. Why did 1-stream **download** get worse in v0.0.4 (404 -> 289)? Which of the four changes (writer, timer, ca_state skip, poll) is responsible?
3. `-qmax 64 -poll 5ms`: good latency, poor upload. Is there a setting between (qmax, qdelay) that keeps the latency and recovers the speed, or is this a real trade-off?
4. Is it worth continuing the custom tool, or should the same effort go into per-flow lanes with tuned buffers plus a shared CAKE (which already reaches ~443/461 with 8 streams at ~20 ms)? What would make udp2ntcp clearly better than that?
5. Test method: what number of alternating repeats gives a trustworthy comparison on a link with this drift, and should tests be stratified by time of day (all runs so far are off-peak)?
6. Lane-death re-queue is untested; a way to reset exactly one TCP lane on loopback (or in the lab) is needed.

## 8. Files
`.agent/history/prototype-go/` (Go prototype), `udp2ntcp-rs` (Rust, v0.0.1-v0.0.4, git tags v0.0.1-v0.0.4), `.agent/history/UDP2NTCP.md` (design and version notes), `lab/lab.py` + `bufexp2.py` (lab and test matrices), dashboard tab Exploration.

---

# Update 2 (12:50): what the last tests showed

Method for all of this: site-a <-> relay, 4 lanes, 15 s runs with 3 s omitted, 3 repeats per cell, `-P 1` and `-P 8`, setups ALTERNATED (ABAB) wherever possible, medians with quartile range [Q1-Q3], the tool's own counters recorded per run (late, skipped, drops on both ends). All runs off-peak (08:50-12:50 local, +07). Mbps up/down. Binary: v0.0.4 unless noted.

## A. Loose against tuned (alternating, 24 runs per row)
Tuned = queue 16, wait 15 ms, lane health on. Loose = queue 256, wait 50 ms, no health.
| | 1 str up | 1 str down | 8 str up | 8 str down | ping8 p50 |
|---|---|---|---|---|---|
| tuned | 215 [38-282] | 125 [102-451] | 309 [295-364] | 471 | 27 ms |
| loose | 176 [50-344] | 456 [285-460] | 388 [323-432] | 466 | 29 ms |
Loose has 4-10x fewer late/skipped packets and the same latency: the kernel's own TCP_NOTSENT_LOWAT limit, not the tool's tight queue, keeps the backlog small.

## B. One factor at a time from the loose base (two alternating rounds, 24 runs per row)
| setup | 1 str up | 1 str down | 8 str up | 8 str down | late packets | tail drops |
|---|---|---|---|---|---|---|
| loose base | 308 [243-406] | 207 [161-457] | 369 [307-430] | 461 | 27,000 | 7,500 |
| + lane health | 160 [32-426] | 157 [126-240] | 283 [195-411] | 468 | 48,000 | 6,500 |
| + wait 15 ms | 144 [110-304] | 300 [140-459] | 350 [266-414] | 468 | 132,000 | 18,000 |
| + queue 16 | 354 [285-420] | 221 [160-462] | 402 [390-412] | 471 | 25,000 | 14,000 |
Lane health is the worst feature (single-stream upload down to 25-46 Mbps in one round). A short wait multiplies late packets by 5. Latency (ping8 p50 20-22 up) is unaffected by any of them.

## C. Why single-stream download flips between two speeds (23 runs)
Fast runs (451-467 Mbps): loaded ping 28-56 ms, relay lane retransmits median 87,383 (the pipe was full and the lanes absorbed the loss). Slow runs (96-290): ping idle 18 ms, lane retransmits median 145, no tail drops, no kernel UDP buffer errors on either host, but the inner iperf retransmitted 6x more (95 vs 15 segments). The pipe was empty: the inner CUBIC flow sat at a low window. Hypothesis: one loss/reordering event at full rate costs CUBIC ~9 s to recover at 450 Mbps x 21 ms, which is most of a 15 s run, so a run is either event-free (~460) or event-hit (~130-250). 8 streams hide this.

## D. Never skip a gap (wait 500 ms), alternating against wait 50 ms (queue 16, 24 runs per row)
| | 1 str up | 1 str down | 8 str up | 8 str down | late packets | ping8 p50 (worst) |
|---|---|---|---|---|---|---|
| wait 50 ms | 191 [113-360] | 253 [185-410] | 238 [179-378] | 463 | 28,233 | 18/48 (-) |
| wait 500 ms (never skip) | **407 [383-442]** | **468 [462-474]** | **393 [357-407]** | 468 | **446** | 19/53 |
Single-stream download became stable: all six runs 460-475. Confirms: a skipped gap becomes a late packet, the inner CUBIC reacts, and the run is lost.

## E. Never skip: queue 16 against queue 128 (alternating, 12:15-12:36), and a same-day per-flow control (12:36-12:47)
| | 1 str up | 1 str down | 8 str up | 8 str down | ping8 p50 (worst) | relay CPU |
|---|---|---|---|---|---|---|
| udp2ntcp never skip, queue 16 | 235 [171-273] | 464 [462-469] | 203 [193-214] | 465 | 18/50 (54/220) | 30% |
| udp2ntcp never skip, queue 128 | 302 [215-358] | 456 [451-469] | 261 [176-350] | 401 [338-461] | 18/43 (70/156) | 32% |
| 4 per-flow lanes, tcp 64M / udp 1M / lowat 64K | 343 [294-416] | 359 [295-462] | **461 [429-466]** | **484** | 52/57 (194/256) | 50% |
Per round (1 str up): queue 16 171, 298, 270 then 273, 199, 142; queue 128 430, 358, 355 then 249, 215, 134. The second round is lower for both, so the link degraded between rounds and the queue effect is not separable. The same build gave 1-stream upload 407 [383-442] in test D one hour earlier. Tail drops stay at ~0.2% of packets (12-15k per 24 runs) even with queue 128 and the 8 ms time budget.

## F. Fair comparison: per-flow lanes and udp2ntcp v0.0.4 alternating inside one sweep (12:48-13:18, 36 runs each)
| | 1 str up | 1 str down | 8 str up | 8 str down | ping8 p50 (worst) | relay CPU | late / tail drops |
|---|---|---|---|---|---|---|---|
| 4 per-flow lanes (64M/1M/64K) | 297 [136-432] | 381 [350-452] | **456 [450-458]** | **484** | 36/48 (106/207) | 50% | - |
| udp2ntcp v0.0.4, never skip, queue 128 | 205 [175-377] | **463 [457-469]** | 255 [226-336] | 467 | **19**/51 (**49**/140) | 34% | 650 / **47,902** |
Per setup in order (1 str up | 1 str down | 8 str up | 8 str down): per-flow [297,432,95] [367,296,294] [452,442,450] [484,481,484]; udp2ntcp [180,172,205] [469,476,457] [256,255,236] [471,471,467]; per-flow [272,437,443] [350,427,452] [444,457,464] [486,487,471]; udp2ntcp [278,173,175] [449,461,466] [186,193,226] [467,466,464]; per-flow [136,386,82] [381,471,480] [470,458,456] [474,484,473]; udp2ntcp [386,402,377] [438,469,463] [395,336,358] [473,473,461].
Reading: udp2ntcp wins single-stream download (463 vs 381) and loaded latency; per-flow wins upload (8 str 456 vs 255). The udp2ntcp upload deficit coincides with ~48,000 tail drops, so v0.0.5 (backpressure instead of drop) is the next measurement; one udp2ntcp round (the third) reached 386/402/377 and 395/336/358 on upload.

## G. What we now believe
1. Download is solved in udp2ntcp: never skipping gives a steady 456-468 Mbps for one stream and ~465 for eight, better and steadier than per-flow (359 [295-462] for one stream).
2. Reordering (skipped gaps -> late packets) is what ruins single-stream CUBIC; counters of late packets, not drops, track the slow runs.
3. Lane health (TCP_INFO penalty/skip) hurts; the 15 ms wait hurts; the queue size is unresolved.
4. Upload is the unsolved problem: 203-407 for udp2ntcp depending on the hour, against 461 for eight per-flow streams in the same afternoon. Likely cause: on the lossy uplink one lane stalls in TCP recovery and, with a shared sequence and no skipping, every lane waits for it (per-flow lanes only stall the flows on that lane).
5. Latency under load favours udp2ntcp on upload (18 ms vs 52 ms), similar on download.
6. Link drift is large within an hour; single comparisons are unreliable.

## H. Open questions
1. How should the upload stall be avoided without skipping? Options: reorder per group of lanes, parity/XOR or replay so a stalled lane's packets are covered by another lane, hedging data packets (not only small ones) when a lane enters recovery, or a wait that adapts to the lane's loss state.
2. Where do the ~0.2% tail drops come from even with queue 128 + 8 ms budget (bursts from TSO/GSO?), and should drop be replaced by backpressure on the UDP socket?
3. Planned v0.0.5: reorder wait 500 ms by default (with a bound for a dead lane), remove lane health, queue to be chosen. Anything else to include before the evening-peak test?
4. Is it reasonable to stop here and use udp2ntcp for download and latency, per-flow lanes for upload, or must one tool do both?
5. Test design for the evening peak (19:00-22:00): which comparisons and how many alternating rounds?
6. Lane-death re-queue is still unverified (a deterministic fault-injection flag, e.g. kill lane 0 after N packets, is the planned way).

---

# Update 3 (14:50): v0.0.5, v0.0.6 and the alternating results

## v0.0.5 against 4 per-flow lanes (alternating, 13:18-13:48, 36 runs each, medians [Q1-Q3], Mbps up/down)
| | 1 str up | 1 str down | 8 str up | 8 str down | ping8 p50 (worst) | relay CPU |
|---|---|---|---|---|---|---|
| 4 per-flow lanes | 294 [248-416] | 442 [370-455] | 462 [460-464] | 484 | 39/50 (199/225) | 48% |
| udp2ntcp v0.0.5 (`-lowat 65536 -fast 150 -batch 32 -hedge 1`) | **406 [369-412]** | **459 [455-464]** | 403 [376-415] | 462 | **24/40 (83/117)** | **37%** |
Counters: tail drops 0, late 0, skipped 0 on both ends in all 36 runs. v0.0.5 = backpressure instead of tail drop (a full lane queue makes the UDP reader wait; the kernel UDP buffer, 1 MB, is the only place packets are lost), default wait 500 ms (never skip), late and duplicate frames dropped at the receiver, fresh session expects sequence 0, queue 256, `-kill-lane0-after N` (lane-death re-queue verified: 50,000 packets, drops 0, skipped 0, late 0).

## v0.0.6 (three switchable features) built and tested
- `-soft-qlen`: lane score = queued frames + kernel backlog (notsent_bytes/1400, offset 144) + congestion-state penalty; no hard skip except a running RTO.
- `-parity N`: one XOR frame per N data frames (len bit 14, seq = block base); the receiver keeps a running XOR per block and rebuilds the single missing frame at once. Cost 1/N extra traffic.
- `-replay-on-recovery`: when a lane enters TCP recovery or `tcpi_lost` rises (offset 32; 25 ms cooldown), copies of its last up to 32 frames (`tcpi_unacked`, offset 24) go to the best other lane.
- Netns test (20 ms RTT, 0.3% loss each way, 30,000 packets/s, 4 BBR lanes, 240,000 packets, nothing reordered, 99.9% delivered): delay p99 / packets over 100 ms: baseline 72.8 ms / 179, parity 4 61.6 / 2 (+25% traffic), replay 53.8 / 47 (+2%), soft-qlen 70.6 / 51, all three 59.2 / 14. A 1 s maximum delay remained in every variant.

## v0.0.5 alternating with each v0.0.6 feature on the real link (14:03-14:44, off-peak, 3 repeats per setup, medians [Q1-Q3], Mbps up/down)
| setup | n | 1 str up | 1 str down | 8 str up | 8 str down | ping8 p50 up/down | relay CPU |
|---|---|---|---|---|---|---|---|
| v0.0.5 (4 occurrences) | 48 | 422 [414-432] | 456 [452-465] | 419 [417-427] | 461 [454-463] | 28/41 | 39% |
| v0.0.6 `-soft-qlen` | 12 | 439 [417-445] | 423 [414-472] | 418 [411-429] | 463 [449-471] | 30/31 | 38% |
| v0.0.6 `-replay-on-recovery` | 12 | 414 [373-437] | 450 [447-451] | 411 [399-422] | 459 [450-464] | 27/38 | 39% |
| v0.0.6 `-parity 8` | 12 | 354 [344-364] | 416 [410-416] | 337 [336-346] | 406 [391-413] | 22/39 | 35% |
| 4 per-flow lanes (control, 1 occurrence) | 12 | 415 [279-429] | 450 [437-466] | 452 [417-454] | 483 [463-486] | 37/50 | 51% |
Counters (sums over all runs): replay: 199,931 frames replayed, 113,990 late-dropped, 85,941 duplicates dropped; parity 8: 925,450 parity frames, 575,718 "recoveries" (mostly speculative: the original arrived afterwards), 484,567 late-dropped; soft-qlen and base: all zero.

## Reading
v0.0.5 is as good as or better than per-flow lanes on single streams and latency, and within ~7% of it on 8-stream upload (419 vs 452). None of the v0.0.6 features beats v0.0.5 off-peak; parity 8 is clearly worse; replay sends a lot of redundant data for no gain; soft-qlen is neutral. Untested: evening peak (19:00-22:00), where uplink loss is much more frequent and these features might matter.

## Questions for the review
1. Is the verdict "freeze v0.0.5, shelve the v0.0.6 features, test them once at peak" right, or is there a flaw in how the features were implemented or tested (please read `src/main.rs`)?
2. What explains the remaining 7% 8-stream upload gap to per-flow lanes, and is it worth closing (6/8 lanes, lowat 32K, per-lane sequence groups)?
3. Design for the evening-peak test: comparisons, repeats, thresholds.
4. Is the tool worth maintaining vs per-flow lanes + tuned buffers (+ CAKE)? What would make it clearly better?
5. Any bugs, races or protocol risks in the code that we should fix before relying on it (lane death, session resync, parity/replay interaction, memory growth)?
