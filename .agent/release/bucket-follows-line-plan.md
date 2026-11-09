# Implementation plan: the bucket follows the line (for review, no code written)

Design and evidence: `.agent/kb/BUCKET-FOLLOWS-LINE.md` (the problem, both arguments, the controller item's gate). This file is the plan for building it as `-rate-follow 1`, default off, for 0.0.60 or later.

## 1. What exists that the plan uses
- `rate_kbit` (atomic, `Session`): the session bucket's rate. `bucket_take(cost, exempt)` takes tokens from it; depth is 5 ms of the rate. `-rate-total MBIT` sets it once; `rate_auto_loop` (loss-share law, `-rate-auto MIN:MAX`) already moves it every 500 ms from retransmitted share, and keeps `ra_changes`, `ra_min`, `ra_max`. The new loop is a sibling of `rate_auto_loop`, not a replacement; the two cannot run at once (rate-follow refuses `-rate-auto`).
- The intake queue: `dispatcher()` pops the head, computes `sojourn = now - arrival`, feeds the `iq_hist` buckets and CoDel (`drop_head`), then `send_wait` takes the sequence number and the bucket tokens. `iq_bytes` is the queue's backlog; `iq_peak` and `iq_codel` are in the stats line.
- Per-lane delivered rate: `d_bsent` / `d_back` counters and the lane `dr` field; the sum is the delivered rate the follower compares with the bucket.

## 2. The controller
One task, `rate_follow_loop`, started with the other session tasks when `-rate-follow 1` and `-rate-total` is given (`-rate-total` becomes the ceiling).
- **Window:** `max(100 ms, 1 x the largest live lane RTT)` (the RTT of `max_rtt_us`, already kept).
- **Signal "the bucket is above the line":** in the window the minimum sojourn of the intake queue stayed at or above the CoDel target (a standing queue, the CoDel definition: the queue never emptied below target), measured in `dispatcher()` as a per-window minimum kept in an atomic (`iq_min_sojourn_ns`, reset by the loop each window).
- **Signal "the bucket is at or below the line":** the intake queue was empty (sojourn below 1 ms) for the whole window and the bucket was binding (`bucket_blocked_ns` rose) or the lanes were limited by the bucket.
- **Down:** after N = 3 consecutive "above" windows, `rate = max(rate x 0.98, floor)`; **up:** after M = 5 consecutive "at or below" windows, `rate = min(rate x 1.01, ceiling)`. Windows with no traffic (delivered rate under 5 % of the bucket) leave the rate unchanged. Floor: 30 % of the ceiling and at least 5 Mbit per live lane.
- **Why asymmetric 2 % / 1 %:** a standing queue costs latency at once, spare line capacity costs only goodput; the follower should settle slightly under the line (the held-cut state near the line) rather than oscillate over it.
- **State exposed:** metrics `udp2nlane_rate_follow_kbit` (current bucket), `_ceiling_kbit`, `_down_total`, `_up_total`, and a stats-line field `rf_now`; the cap trace line gets `bucket=` already.

## 3. Interaction with the lane cap
The lane cap (rule 4) measures per-lane delay and loss; it sat at its ceiling in every real-line run (cap sum 2000 Mbit against 416 delivered) because the queue was in the intake and the bucket, before the lanes. The follower removes that queue, so the cap should see even less. Risk: the follower holds the sum near the line and the cap's own cuts stack on it (two controllers lowering the rate). Mitigation: the follower never reads the cap state; the cap's floor (`max(5 Mbit, 0.5 x best delivery rate)`) already bounds the cap from below. The two-state behaviour on a wandering path (UDPLANE 24) is the reason for the follower; whether it fixes it is the gate.

## 4. Tests, in the order they would run
1. Unit: the window logic as a pure function (`follow_next(cur, ceiling, floor, above_run, below_run) -> (next, runs)`), with the simulator cases of `auto_next`: standing queue, empty queue, idle, floor, ceiling.
2. Lab, clean line: 450 Mbit shaped, `-rate-total 520`: the bucket must settle within 10 s at 95-100 % of the line, p50 within T3, goodput within 3 % of the best static value.
3. Lab, stepped line (`STEP="370,500"` style): the bucket follows both steps within two windows of 10 s each, goodput within 3 % of the best static value of each step.
4. Lab, the controller item's gate (smooth wander 40, four runs): every run goodput >= 0.85 x TCP lanes and T3 or better at the median with the tail rule.
5. Lab, policed uplink (`SHAPE_A=58`, upload): the follower must not collapse the bucket (the removed rate law 4 failed against the policer in 0.0.25).
6. Lab, cross traffic (the gate-2 form, paired against the previous tag): no regression.
7. Real line: 8 rounds of [plain | TCP lanes | UDP static 520 | UDP following], the tiers with W.
8. The five release gates on the build.

## 5. Open choices for the review
- N = 3 / M = 5 windows and 2 % / 1 % are starting values from the argument above, not measurements; the lab step test (3) is where they get tuned.
- Whether the ceiling `-rate-total` stays mandatory (yes in this plan: without a ceiling there is no safe upper bound), or `-rate-follow` can start from the first delivered rate measured in 10 s (a later option).
- Whether the follower belongs to the session or to the intake of each site in relay mode (per `site` bucket; the first version: session bucket only).

## 6. What the 0.0.59 evidence adds (2026-11-10)
- **The two states are real and position-dependent in the lab's cross-traffic cell.** Over 18 paired gate-2 rounds both 0.0.58 and 0.0.59 drew a low state of 40-80 Mbit (held-cut cap, a whole run) only in the arm right after a plain-WireGuard arm (4 of 18 after-plain arms, 0 of 18 after-TCP arms); the per-second goodput of the first 10 s is the same ramp in every arm, the low arm stays low from the start. What the follower must show: the low state does not occur after a plain arm (the gate-2 form with balanced arm order, section 4 test 6), so the test is the paired rounds with NEW and PREV alternating the after-plain slot.
- **The router is CPU-bound, not cap-bound.** Round 202: the lane carries 177-220 Mbit on 8 streams at 84-91 % router busy; the caps (sum 260-330 Mbit) sit above that, and with the cap off the same lane gives 220 Mbit at p50 121 ms against 194 Mbit at p50 58 ms. The follower must not push a CPU-bound host above its own ceiling: its signal is the intake queue, which sees a CPU limit as a standing queue, and it settles at the host's rate; test 7 gets a router arm (8 streams, one cell per arm, with the plain neighbours) and the bar is p50 within plain + 10 ms at the rate the router can carry.
- **The floor and spurious-retransmit work is separate.** The cap floor reading (a floor 3 ms below the idle ack RTT) and the 23-34 % spurious retransmits on 5G are not the limiter on the router; they stay as the CAP-FLOOR-AND-SPURIOUS note, with -lane-reorder-adapt as an experimental flag (four lab variants did not lower the spurious share, its real test is the 5G round).
- **Sizing of the review.** Nothing starts on the lane code until the lean router round has read the tag build; this plan is reviewed, not built.

