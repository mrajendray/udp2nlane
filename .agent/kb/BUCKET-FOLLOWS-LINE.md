# 0.0.59 candidate: the bucket follows the line (design note, not built)

Status: a design for the version after 0.0.58, written down so that it is judged on its evidence. Nothing here is implemented. Spec words follow
`docs/handbook/limits.md` (the latency bar: B, L, W, tiers T1-T3).

## The problem, with the measurement
The session bucket (`-rate-total`) is the one line-specific setting and it is fixed. On the fibre line of site-a it was set to 520 Mbit while the
line delivered 370-500 Mbit over one day. When the bucket runs above the line, the surplus waits in queues that sit **before** the per-lane cap: the
intake queue (CoDel target 5 ms, `-intake-delay`) and the lane queues (`-queue-ms`, 25 ms of the lane's rate). The lane cap sees no delay signal
above its 5 ms threshold and never cuts.

Evidence (lab jobs 145-147, real line site-a to a VPS, 8 rounds x 30 s, 8 streams down, `udp2nlane 0.0.58` with `-lane-tail-repair 1`):

| Arm | Goodput | p50 | p95 | p50 above B |
|---|---|---|---|---|
| plain WireGuard (no tool) | 498 Mbit | 56.7 ms | 61.4 | +36 (the line's own queue) |
| TCP lanes, bucket 520 | 423 | 36.8 | 68.5 | +16 |
| UDP lanes, bucket 520 | 416 | 37.0 | 73.2 | +17 |
| UDP lanes, bucket 400 | 348 | 33.4 | 57.8 | +13 |

The sum of the four lane caps in the server's trace was 2019 Mbit (520 arm) and 1589 Mbit (400 arm) against 416 and 348 delivered: the caps sat near
their ceilings and did not shape anything; the bucket and the intake did. Lowering the bucket to the line's rate cut the delay by 4 ms but cost 16 % of the goodput:
a static value is wrong in one direction or the other for most of the day.

## The idea
Make `-rate-total` a **ceiling** and let the bucket move under it, on the signal the tool already has at the intake:
- **Down:** while the intake queue stands at or above its target for N consecutive windows (the bucket is above the line), lower the bucket by 2 % per window.
- **Up:** while the intake stays empty (the bucket is below the line or equal to it), raise it by 1 % per window toward the ceiling.
- Windows: one RTT of the slowest live lane, at least 100 ms, so the loop acts on what a flow can feel.
- A floor of 5 Mbit per lane (the cap's own floor) so that the bucket cannot collapse.

## What exists and what failed before
- `-rate-auto MIN:MAX` (the loss-share law) already moves the bucket, on **loss**: a limiter, useless on a line with a loss floor (see the handbook).
- The experimental rate law 4 (`ratectl.rs`: cruise / probe / emergency on delay and loss) was removed in 0.0.57; it was marked experimental and failed against the
  UDP policer in 0.0.25. A delay-driven bucket must therefore be gated on the policed-uplink case from the start (`SHAPE_A=58`, upload), not only on a clean line.

## Risks to test, not to assume
1. Oscillation: 2 % down / 1 % up is asymmetric on purpose; the lab step test (`STEP`) is the check.
2. Interaction with the lane cap: the cap must keep seeing no signal on a clean line; and cut as before in the standing-queue cases of jobs 82-94.
3. A policer: the delay signal does not exist under a policer (drops, not queue); the loss rule of the lane cap must still hold the rate.
4. Cross traffic: the intake sees the shared queue; the bucket falling for a queue that other flows build gives away share; the shared-bottleneck rule of the latency bar applies (no worse than plain and TCP lanes).

## Gates before it can ship
Flag `-rate-follow 1`, default off. Lab: a line that steps 370 <-> 500 Mbit (`STEP`), 60 s cells, 8 streams: p50 within T2, goodput within 3 % of the best static value of each step. Policed uplink and cross-traffic cells as above. Real line: 8 rounds of [plain | TCP lanes | UDP static | UDP following], the line's tiers decide.

## Expectation, written before the build so the gate is honest
The 400 arm sat **below** the line (goodput 348 Mbit against a line that delivered 400-500) and still read B + 13 ms. A bucket that follows the line is
therefore expected to land near **T3** on its own, not at T2: the remainder is the intake target and the tool's own path. The T2 candidate is the follower **plus**
the 2 ms intake target (job 149: about 2 ms of p50 for no clear goodput cost). The gate for the follower alone is T3 or better with goodput within 3 % of the best static value; the gate for follower plus intake 2 ms is T2 on the absolute bars (B + 10 + A), not through the line-limited escape.

## Second argument: the cap has two states on a wandering path
Measured in the namespace lab on a wandering delay (UDPLANE section 24): the lane cap lands, run to run, in one of two states. **Held-cut** (the caps stay near the line, delay below plain's, goodput 40-90 % of plain's) or **released** (the caps sit at their ceiling and the lane inherits the standing queue of the buffer, p50 175-226 ms like plain's). Neither is T2. The behaviour the owner's bar asks for is a held-cut state that settles near the line: delay held, goodput about 0.9 of the line. Which state a run lands in is not decided by anything the cap measures per second (all correlations are within +-0.2), so the choice between the two is the controller question: a bucket that follows the line would hold the sum near the delivered rate and make the held-cut state the one the lane converges to, instead of a coin flip between the two attractors. The router round on 0.0.58 on the real mobile line shows whether the real path produces the released state at all.

## The controller item's own gate
On the **smooth wander 40** cell (130 Mbit line, 3 MB buffer, one stream down, 60 s; `tests/netns/release_gates.d/gate4_wander.tpl`), four runs, every run must meet **both**: goodput at least 0.85 x TCP lanes, and T3 or better at the median with the tail rule (p95 within 10 ms of the tier bar). That is the held-cut state settled near the line; the two attractors of UDPLANE section 24 are the problem statement. Today (tag v0.0.58) the same cell draws held-cut (goodput 0.44-0.48 x TCP lanes, p50 below plain's) or released (goodput at the line, p50 at plain's 175-218 ms): neither run meets both. Gate 4 itself stays as written; its FAIL on the smooth model is recorded against the tag as pre-existing on every build.

