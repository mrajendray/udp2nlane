# The lane cap (UDP lanes)

A TCP lane has the kernel's congestion control. A UDP lane would fill the bottleneck queue without one, so each UDP lane has a
**send-rate cap**: the session bucket is the sum of the lanes' caps, and each cap moves with that lane's delay and loss
(`-lane-cap 1`, on by default; `-cap-rule 4`, the default since 0.0.53).

## Rule 4, in short

- **Delay signal:** the lane's smoothed RTT above its floor (the minimum RTT) for 3 windows by more than max(5 ms, 2 x jitter).
  A cut is only made when this lane is the bottleneck, and the effect of a cut is awaited (mute) before the next.
- **Loss signal:** a loss judgement needs volume (1 MB) and two judgements in a row; since 0.0.56 it counts retransmits minus
  spurious ones.
- **Floor:** max(5 Mbit, 0.5 x best delivery rate). Growth is bounded to 1.1 x the delivery rate.
- **Floor RTT (0.0.55):** the floor falls at any time and rises only through an unlimited 5 s slot or a drain probe (half the
  delivered rate for 2 queue times + 2 RTT; also every 10 s while the lane is limited with an old floor). Without this, a queue
  that stood longer than 60 s became the floor and the cap went blind. Every cap timing (window, hold, mute) is in floor-RTT
  units.
- **Not our queue (0.0.56):** a delay cut that did not lower the delay within its drain time is restored; after two such cuts,
  and only with real loss on some lane, delay cuts pause for 30 s (loss-only mode), ending at once if the shared queue doubles.

## Measured (netns)

| Setup | Result |
|---|---|
| tbf 100 Mbit | loaded ping 29 ms with the cap, 161 ms without (0.0.47) |
| 450 Mbit tbf, 8 streams, 180 s download | 388 Mbit, p50 31.1 / p95 38.3 ms, flat; the rule before 0.0.55 drifted to 67.9 / 113.0 |
| cross traffic (0.0.56 build) | UDP lanes 203 / 181 Mbit against TCP lanes 110 / 133 |
| aarch64 router over a mobile line (0.0.53) | 8-stream download 373 Mbit, plain WireGuard 368-378 in the same minutes; cap off gave 257 |

Keep the cap on. A standing queue built by other flows through the same bottleneck is still the weak case (see
[limits](limits.md)). The full chain of findings is in `.agent/kb/UDPLANE.md` sections 22 and 23.
