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
