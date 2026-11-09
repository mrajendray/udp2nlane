# Re-dial skips (design for 0.0.59, nothing built yet)

## What is known (2026-11-09, lab and one real-line run)
- Trigger: the re-dial rule (`redial_loop`) fires when one lane's retransmit share is above 1 %, above 3 x the median of the other lanes,
  at least `MIN_RETX_BYTES` retransmitted, twice in a row, and the lane has no standing queue (cap queue estimate under its threshold).
  With the other lanes clean the median is 0, so "3 x" is no test: any lane at 2.5-4 % fires.
- The client's own retransmit counters in a download are its upstream packets (acks, small frames). In the lab, loss of 3 % of one lane's
  client-to-server packets, dropped on arrival at the server (a drop in the sender's own output chain is not counted as a retransmission),
  reproduces the firing exactly once per run at 15 s (share 2.5-3.1 %, others 0.00 %), 0 times in controls, at 370 and 390 Mbit.
- Cost in the lab: 0 skipped, 0 late. The hand-over moves 383 unacked frames to the other lanes within 7-10 ms of the re-dial; the receiver's
  longest hold jumps to 215-256 ms (one case 549 ms, no skip) and the wait is 500 ms.
- Cost on the real line (earlier run): 4 of 7 re-dials cost 280-417 skipped frames, all replayed frames arrived after the wait. Re-dial holds
  measured earlier on that line were 355-369 ms, so about 130-150 ms more delay on the receiving lanes crosses 500.

## Design (two flags, off by default until gated)
1. `-lane-redial-wait` : when the receiver learns that a lane ended (its own re-dial, or the sender's hand-over notice / lane state), the reorder
   wait for gaps that exist at that moment is 2 x the normal wait, once. Implementation sketch: the reorder state keeps `ext_until` (the lane end + 3 x wait); the skip timer uses 2 x wait for a gap whose oldest held frame arrived
   before `ext_until`. (The first version keyed on the highest sequence held at the lane end and missed the usual case: the gap opens AFTER
   the lane end, when the frames in flight on the dead connection are found missing; job 201 round 9 skipped 286 frames at 684 ms.) Costs nothing when nobody re-dials.
2. `-lane-redial-floor` : the median term of the rule becomes max(median of the others, the session's own loss floor over the last 60 s, 0.5 %),
   so a lane must be clearly worse than the line, not only than a median of zero.
   Open: for a download the lane's quality is the sender's direction; the sender can report its per-lane retransmit share on the ack path or in
   its stats, so the rule could judge the direction that carries the data. Decide after the real-line trace.

## Measure first
- Print the receiving lanes' queue depth (`qlen`) in the hand-over line, to see whether replayed frames wait behind full lane queues; if they do,
  the replayed frames bypass the queue bound (they are already marked front=true; check `enqueue`'s 2048 limit and the lane writer order).
- `late_after_skip_*` counters already give the delay since the skip of each late frame; a real-line run with late frames at 500-1000 ms
  after the skip would confirm the extension is enough.

## Gate
The traced real-line TCP matrix (one sweep, intake 5 against 2, a plain arm every third round) repeated with both flags on:
skipped frames per re-dial 0, re-dials per run at least halved, goodput within 2 %, p50 within 1 ms; plus the lab reproduction still firing
exactly once per loss run with the floor on (the rule still catches a truly bad lane: 3 % on one lane is above max(0, 0.5 %)).

## After v0.1
- Where do the 215-256 ms of the hand-over go in the lab when the receiving lanes' queues are empty (depths 0 at 370 Mbit) and the RTT is 20 ms?
  Timestamps on the sender for: the reset seen -> the lane task ended -> the requeue done -> the first replayed frame written, will show whether the
  death detection or the writer's exit holds it. A faster hand-over would make the wait extension rarely needed.
- The server-direction retransmit share (the sender reports its per-lane share) for fewer needless re-dials: once a re-dial costs nothing, a re-dial
  of an ordinary lane is neutral, so this is an improvement, not a release condition.
