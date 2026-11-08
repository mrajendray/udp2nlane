# UDP lane, step 3: loss repair. DRAFT for review (2026-11-08), no code yet

Starting point (0.0.42, ulane.rs): per-lane datagram numbers `pn`, ack block (largest pn, ack delay, 64-bit window) sent every 8 ack-eliciting datagrams or 5 ms, an RTT sample per ack, `on_ack` already **judges** datagrams 3 or more behind the largest ack (in the window = acked, not in it = lost) and only COUNTS them (`acked`, `lost`). A lost datagram is a lost frame; the session reorder buffer skips the gap after its wait (the same as plain WireGuard over a lossy line). `sent_ns[pn % 4096]` keeps only the send time, not the frames.

Goal (UDPLANE section 3 / step 3): the inner CUBIC stream keeps >= 90 % of the lossless goodput at 1 % loss, with no repair cost above 10 % of the tool's per-datagram CPU on the router.

## 1. What is added (and nothing else)

1. **Inflight store per lane.** The writer already builds each datagram from a `Vec<Vec<u8>>` of frames (`done`) that are dropped after the sendmmsg. Instead they are MOVED (no copy) into a per-lane `VecDeque<Sent { pn, sent_ns, frames }>` (cap 4096 datagrams, the existing RING; ~6 MB worst case per lane) behind one mutex that the writer takes once per batch, not per datagram. This store is also the lossless ring for lane death (spec line 34), so the unacked frames of a dead UDP lane are requeued from it.
2. **Ack processing frees and judges.** `on_ack` (reader task) pops every entry the ack window marks received (frees the frame buffers back to the `fpool` that 0.0.40 introduced) and marks as LOST: (a) entries >= 3 pn behind the largest ack and not in the window (packet threshold 3, already coded for the counters), (b) entries older than 9/8 x max(srtt, latest rtt) behind the newest acked send time (time threshold), (c) entries that fell out of the 64-bit window without ever being seen acked (an ack is sent about every 8 datagrams so the windows overlap about 8 times; a pn missed by 8 consecutive lost acks is retransmitted and the duplicate is dropped by the reorder buffer).
3. **Retransmission.** Frames of a lost datagram go to the FRONT queue of the best lane other than the lane they were lost on (`pick(Some(idx), true)` + `enqueue(front)`, the path `requeue` already uses), with their original session seq, so the receiver's reorder buffer places them; a duplicate is already counted (`dup_dropped`). They are not charged to the session bucket (they were charged once, like TCP-lane retransmissions); they do count on the wire, so `-rate-total` keeps its headroom: at 3 % loss the wire carries 3 % more than the bucket.
4. **Probe timeout (tail loss).** Timer srtt + 4 rttvar + max ack delay (5 ms), armed by the writer when it has unacked ack-eliciting datagrams and nothing new is arriving; it retransmits the oldest unacked entry as a probe (RFC 9002 section 6.2). Lane death rule unchanged (3 PTOs without any ack, 2 s no-ack, 20 s silence).
5. **Metrics:** `udp2nlane_udp_retx_datagrams_total`, `udp2nlane_udp_retx_frames_total`, `udp2nlane_udp_spurious_total` (a duplicate arrives for a seq that was already delivered), `udp2nlane_udp_pto_total`, inflight datagrams gauge.

## 2. Decisions I want the review to make

- **A. Age cutoff.** A frame older than the receiver's reorder wait (`wait_ns`, 500 ms at start, RTT-based after) is useless: the receiver already skipped it. Proposal: never retransmit a frame older than `wait_ns` / 2, and drop it from the store. Bounds retransmit storms on a dead path and bounds memory.
- **B. Small latency-critical frames.** Repair costs one RTT (about 25-30 ms here) and holds every later frame in the reorder buffer for that time (head-of-line, the same as the TCP lanes). The existing hedge (frames under `-fast` bytes sent on two lanes) already covers small frames; proposal: repair applies to everything, hedged frames are additionally not retransmitted if their twin was acked.
- **C. Retransmit attempts per frame:** at most 2 (the second one on a different lane than the first), then give up and let the reorder skip.
- **D. Spurious retransmissions** from lane-local reorder are possible (3-datagram threshold, 5G reorders little); cost is a duplicate frame; counted, not tuned until measured.
- **E. FEC stays step 5**, off here. Congestion rule stays step 4: this step adds no pacing, so repair bursts can add to a queue; the bucket plus `-rate-total` is the only limiter, as today.

## 3. CPU budget and measurement

Per datagram the new work is: one `VecDeque` push (writer, mutex once per batch), one pop and buffer recycle (reader, once per acked datagram, mutex once per ack), a few integer compares in `on_ack`. No allocation, no copy. Expected cost: below 1 us per datagram on x86 against about 20 us now (tool CPU per datagram on the router, 0.0.40). Gate (reviewer order): the router per-datagram cost must grow by no more than 10 % (22 us) over 0.0.42; if more, optimize before step 4. Measured at three points: (a) store + ack free without retransmission (bookkeeping cost alone), (b) with loss detection and retransmit under 0 % loss (idle cost), (c) under 1 % and 3 % loss.

## 4. Test plan, x86 netns (design first, then code)

1. Unit tests on the pure parts: `judge(inflight, ack) -> (acked, lost)` for the packet threshold, the time threshold, a window that slid past an entry, an old ack, a pn wrap; PTO timer arithmetic.
2. `udp_test.sh` with `tc netem` loss 0.3 %, 1 %, 3 %, a Gilbert-Elliott burst model, reorder 5 %, delay 10-50 ms each way: UDP 120,000 datagrams must arrive with 0 lost at 1 % (without repair: about 1 % lost).
3. The 90 % criterion: iperf3 TCP (one CUBIC stream, then 8) through WireGuard over (a) the UDP lane without repair, (b) with repair, (c) plain WireGuard, (d) the TCP lanes, at 0 % and 1 % loss, 25 ms RTT. Goal: (b) at 1 % >= 90 % of (b) at 0 %.
4. `faults.sh` with `FAULT_TRANSPORT=udp`: hard lane kill, black hole, server restart, client restart, sequence wrap must all still pass; a killed UDP lane must hand its inflight frames to the other lanes with 0 loss.
5. Loaded latency (full-size ping under load) at 0 % loss must not rise (the repair path is idle); p99 under 1 % loss reported.
6. The existing 25 unit tests and the rest of the netns suites.

## 5. Steps and the stop rule

(a) inflight store + free on ack, metrics, no retransmit: x86 CPU delta, unit tests. (b) loss detection + retransmit + age cutoff: tests 1-3. (c) PTO + lane-death hand-over from the store: tests 4-5. (d) router gate (UDPLANE step 5 of the reviewer order) with 0.0.4x on site-b: per-datagram cost <= 1.10 x 0.0.42 or optimize first. One build and one commit per step, tag as 0.0.43 (a), 0.0.44 (b)... or one tag per working step, as with the 0.0.3x series.

## 6. Risks

- Memory: 4096 x 1450 bytes per lane in the worst case; bounded by the cap, and the age cutoff A frees stale entries.
- Retransmit amplification when a lane is black-holed but not yet declared dead (2 s): bounded by the age cutoff and attempt limit C; the lane is judged dead on the same timers as today.
- Reader/writer contention on the store mutex: one lock per batch on the writer, one per ack on the reader; a batch is 4-32 datagrams, an ack every 8 datagrams or 5 ms; expected to be uncontended at the measured rates (2.6-37 kpps per lane).
- The server side runs the same code for its downlink sends (the download is the heavy direction on the router): both ends need the same version; a mixed pair falls back to no repair because the ack format is unchanged and an old peer simply never gets retransmissions requested (acks flow either way).

## 7. Review decisions (reviewer, 2026-11-08 05:30) - these replace sections 1 and 2 where they differ
- **A.** No retransmit of a frame older than wait_ns/2, and no hand-over of such frames on lane death either. The receiver's reorder wait must stay >= 2.5 RTT so one PTO retransmit can land (the 500 ms floor covers it today): the receiver logs ONCE if wait < srtt + 4 rttvar + 5 ms + srtt.
- **B.** Fast-path frames (no session seq) are never retransmitted while `-hedge 1` (their twin is the repair). With `-hedge 0` (router profile) they are retransmitted like any frame; duplicates are harmless (WireGuard's replay window drops them). No cross-lane twin bookkeeping.
- **C.** Two attempts per frame, the second on a different lane than the first, then give up and count.
- **D.** Spurious retransmissions are counted only.
- **E.** No pacing or congestion change in this step.
- **F. (changed from section 1.3)** Retransmits ARE charged to the bucket: they go to the front of the best other lane's queue and take tokens when dequeued, so new data waits instead of the wire exceeding `-rate-total` (the bucket is the latency guard on the site-a upload at 95 % of the line; same as the approved FEC rule). A 3 % goodput cost at 3 % loss is the right price. Metric: retransmitted bytes.
- **G.** Storm bound independent of F: retransmit bytes per lane-second capped at 10 % of that lane's current send rate (1 s window); above it, retransmits from that lane are dropped and counted (`retx_capped`). A lane losing > 10 % is a step-4 problem (rest, re-dial), not a repair problem.
- **Tests added:** asymmetric loss (10 % on the ack direction only: spurious retransmits stay bounded, goodput unchanged) and the capped case (30 % loss on one lane: the other lanes keep their latency). The 90 % CUBIC criterion at 1 % loss stays the headline.
- **Gate:** router per-datagram cost <= 1.10 x 0.0.42 after (c); step (a) is measured alone on x86 first so the bookkeeping cost is known before detection is added.

## 8. Decision G revised (reviewer, 2026-11-08 07:30) - the retransmit cap is OFF by default
Measured (x86 netns, 200 Mbit paced, one CUBIC stream, 30 % loss on ONE of four lanes by an iptables random drop on that lane's source port): cap 10 % -> 3 Mbit, cap 30 % -> 3 Mbit, cap "100 %" (previous second's lane bytes, 30 kB floor) -> 131 and 39 Mbit, **no cap -> 210 and 211 Mbit**. Mechanism: a frame the cap refuses to retransmit is never repaired, and every unrepaired frame stalls the SESSION reorder buffer for the whole 500 ms wait (cap 10 %: 155 skipped frames = ~77 s of stalls in a 20 s run), so one bad lane starves all the others. The cap was redundant: retransmits are charged to the bucket (F), limited to two attempts and the age cutoff (A), and their volume is bounded by the bad lane's share of the session times two. `-lane-retx-cap PERCENT` stays as a flag (0 = off, the default). The bad-lane problem belongs to step 4: a UDP lane whose loss over a window exceeds a threshold is weighted down, rested and re-dialed, so the fix is sending LESS on that lane, not repairing less.
Open from this test: a frame that was given up (aged, two attempts used) still costs the receiver a 500 ms wait; telling the receiver "skip seq X" from the sender would shorten that (step 4 item).

## 9. Skip notice (v0.0.45)
A frame the repair gives up on (aged beyond wait_ns/2, two attempts used, or refused by the optional cap) is announced to the peer: the sender puts the sequence numbers in a **control frame** (fast flag, reserved channel 255 = `CHAN_SKIP`, payload = u32 big endian sequence numbers, up to 256 per frame) on the front queue of the best lane. The receiver's reorder buffer handles `Msg::Skip(seq)`: the head gap is skipped at once and the buffer flushes; a gap further ahead goes into a bounded `dead` set that `flush` honours when it reaches that number; a sequence number already passed is ignored. Both ends must run 0.0.45 or later (an older receiver would drop the control frame as an unknown channel and fall back to the 500 ms wait). Metrics: `udp2nlane_skip_notices_sent_total`, `udp2nlane_skip_notices_applied_total`.
Measured (x86 netns, 200 Mbit, 30 % loss on one of four lanes): with the 10 % cap 247 of the 270 skips came from notices instead of the 500 ms wait, but the stream still got 3 Mbit (each capped frame still costs a detection round trip plus the notice transit, and 270 of them in 20 s keep the stream stalled); with no cap (the default) nothing is given up, 0 notices, 203 Mbit; 1 % loss per direction: 200 Mbit. faults.sh over UDP 9/9 PASS. The notice shortens the stall of a given-up frame from 500 ms to about 1.5 RTT; it does not make a policy that gives up many frames viable (the fix for that is sending less on the bad lane: step 4 weighting).
