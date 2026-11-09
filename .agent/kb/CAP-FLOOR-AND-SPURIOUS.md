# Cap floor and spurious retransmits on a drifting mobile path (design, nothing built)

## What the router round showed (0.0.58, aarch64 router on a mobile line, 8 streams down)
- 0.5x of plain WireGuard (177 and 214 Mbit against 358-379), loaded p50 55-77 ms against plain 46; one stream is fine (217-222 Mbit).
- The cap saw-tooths: 51-63 delay cuts in 25 s, the bucket 420 -> 114-215 -> 420 Mbit; the floor was learnt at 23-24 ms while the
  raw idle ping is 30 ms (full-size packets); 29-44 % of the server's retransmits were spurious, 14.6k late frames on the router.
- (Corrected 2026-11-10, round 202: the 0.0.53 read of 373 Mbit was plain WireGuard; the 0.0.53 build gives 197 Mbit on the same router today. There is no regression: the router is CPU-bound, the lane costs 1.7-1.9x plain per Mbit. Flags 1 and 2 below are therefore not needed; flag 3 (reorder-aware tail repair) is: 23-34 % of the retransmits were spurious.)

## Reading of the code (src/main.rs, the cap rule 4 loop and the drain probe)
- The floor (`fkeep`) is the minimum of the raw ack RTT samples; it may fall at any time (one sample), and rises only through an unlimited
  5 s slot or a drain probe. `delay = srtt - floor`; a delay cut needs 3 windows above max(5 ms, 2 x jitter) (so one dip does not cut,
  but a floor that is a few ms below the typical minimum turns a steady loaded RTT into a standing "queue" of 20 ms).
- Two separate things can be true at once and the round must tell them apart: (a) the floor is below the path's usual minimum
  (a single dip, or small ack datagrams measuring a few ms less than full-size pings); (b) the line itself queues at its full rate
  (plain WireGuard's loaded ping is 46 ms at 360 Mbit), so any delay target near the floor holds the cap below the line rate by design.
  (a) is a measurement error, (b) is the trade-off the cap makes; only (a) is a defect.

## Proposed fixes (each behind its own flag, off until its gate)
1. `-cap-floor-robust 1`: the floor is the second-lowest of the finite 5 s slot minima (about the 10th percentile of 60 s), not the lowest
   single sample; a floor that fell by more than 3 ms within the last 5 s does not support a cut until it has been confirmed by a
   second slot. Counter to show it: `lane_cap_floor` against the slot minima and the raw idle ping; cuts per minute.
2. A throughput guard on delay cuts: a delay cut may not take the cap below 0.85 x the best delivered rate of the last 60 s unless the
   queue estimate is above 3 x the threshold or there is loss; latency is only worth a throughput loss when it buys a real queue.
   (Rule 4 of 0.0.53 had the floor at 0.5 x delivery; this raises it while the line is not queueing badly.) Counter: cap sum
   against delivered rate, held-cut fraction.
3. `-lane-reorder-adapt 1`: the tail repair's time threshold srtt x 9/8 + 5 ms gets an allowance per lane: when more than 20 % of the
   retransmits of the last 10 s were spurious, the threshold grows by 0.25 x srtt per window up to +1.0 x srtt and decays by half
   per quiet window. Counter: spurious share, late frames, retransmitted bytes charged to the bucket.

## Which discriminating arms say what (router round, same files)
- cap off restores the rate: the cap is the cause; then 1 and 2 decide whether the saw-tooth is (a) or (b).
- tail repair off restores part of it: the spurious share costs bucket and feeds the loss judgement; 3 is worth building.
- the 0.0.53 build restores the rate: the 0.0.55 floor handling (not the target) is the change that matters; 1 first.
- Build only after the round; gate: the router round again (8 streams >= 0.9x plain, p50 within plain + 10 ms), then the five lab gates.
