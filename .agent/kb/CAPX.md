# CAPX: the lab bit mask of the UDP lane cap switches

`U2N_CAPX=<decimal mask>` (environment of the process, read once when the lane cap loop starts) switches single pieces of the
lane cap rule on or off. It exists to bisect a behaviour in the lab: build once, run the same test with different masks, compare.
It is not a user setting and is not in the handbook. The default when the variable is unset is **464 = 16 + 64 + 128 + 256**.

| Bit | Value | Effect when the bit is set | In the default | Where measured |
|---|---|---|---|---|
| 1 | per-lane mute | no session-wide mute after a cut; each lane has its own | no | UDPLANE 22 mask table |
| 2 | no level-up | growth does not step to the next level after a clean stretch | no | UDPLANE 22 |
| 4 | no hold | no hold between two shared cuts | no | UDPLANE 22 |
| 8 | no age probe | no by-age drain probe | no | UDPLANE 22 |
| 16 | no shared cut | the session-wide cut (all lanes together) is off; with 128 set and 256 clear the lanes cut synchronously by 20 % each | yes | UDPLANE 22; the 0.0.55 default was 80 = 16 + 64 |
| 64 | floor-RTT timings | cap windows, mute and hold are measured in the floor RTT instead of fixed times | yes | UDPLANE 22 |
| 128 | restore and loss-only | a delay cut that did not lower the delay within the effect window is undone; after two such cuts the loss-only mode (30 s) switches delay cuts and drain probes off; loss is judged as retransmitted minus spurious bytes | yes | UDPLANE 23a-23f |
| 256 | no synchronised cut | with 128: lanes are not cut together | yes | UDPLANE 23a |
| 512 | floor only when unlimited | the lane delay floor falls only while the lane is not cap-limited | no | UDPLANE 23f: no better than the default |
| 1024 | floor from raw minimum | the floor is the minimum of the last 1-2 s of raw samples | no | UDPLANE 23f: no better than the default |
| 2048 | effect on all lanes | the cut effect is judged on the queue of all live lanes, waiting a drain time | no | UDPLANE 23a: worse (99 against 138 Mbit under cross traffic) |
| 4096 | no loss-only | disables the loss-only mode of bit 128 (keeps the restore) | no | the guard bisect of 0.0.56 |
| 8192 | no restore | disables the restore of bit 128 (keeps the loss-only mode) | no | the guard bisect of 0.0.56 (UDPLANE 23a) |
| 32768 | weight on UDP lanes | the 0.1.1 rule: the `-lane-weight` penalty applies to UDP lanes under the lane cap too (0.1.1-weightfix exempts them) | no | for the A/B of the 0.1.2 gate (lab jobs 276, 278, 279); delete after that gate |
| 131072 | unpaced writer | the 0.1.1 UDP lane writer: batches of up to 32 datagrams back to back (one GSO skb at line rate), no pacer; the paced writer sends runs of at most `U2N_PACE` (8) at 1.25 x the lane cap (`.agent/release/udp-pacing.md`) | no | for the A/B of the pacing change; delete after its gate |

Removed: bit 32 (pure proportional split of the cut over the lanes) is gone in 0.0.57. It starved the lane that was cut first,
whose delivered rate shrinks with its cap, so it never recovered (lanes at 10-20 Mbit against 200-400 Mbit in a 180 s run).

Rules for a new bit: it needs a measured reason in UDPLANE.md, a line in this table, and it is deleted when the test it was made
for is closed and nobody has run it for a release.
