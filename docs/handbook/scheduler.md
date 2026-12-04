# Scheduler

## Intake queue

User-space queue in front of all lanes, with CoDel (RFC 8289): target `-intake-delay` (default 5 ms), interval
max(100 ms, 5 x RTT). Datagrams that stay longer than the target for an interval are dropped gradually, which is the signal the
inner TCP needs. Fast-path datagrams bypass it. Measured on the real link: full-size ping under load 52 -> 23-27 ms.

## Token bucket

`-rate-total MBIT`: one bucket for the whole session, 5 ms deep, at the intake. The lanes stay uncapped, so when one lane weakens,
the others take its share instead of the session slowing to the weakest lane. This removed the 2-3 s upload collapses of equal
per-lane caps. It is the one line-specific setting. `-rate-auto MIN:MAX` lets the bucket follow the lanes' retransmitted
share; it is a limiter only (on a line with a loss floor it keeps cutting), so set MAX to a known-good rate.

## Lane choice

Each frame goes to the live lane with the lowest score = queued frames + `-lane-weight` x (the lane's retransmitted share over
3 s relative to the median, capped at 20). Resting, dead and parked lanes are skipped. Since 0.1.1-weightfix a UDP lane gets no such
penalty while the lane cap is on (every live lane UDP): the cap already reacts to that lane's loss and delay, and the penalty on top
kept such a lane starved for up to 18 s after a burst of retransmits (lab job 276). TCP and WebSocket lanes keep it.

## Fast path

Datagrams of at most `-fast` bytes (150) are sent at once, without a sequence number, on the two least loaded lanes (`-hedge 1`)
and served first at the receiver. WireGuard handshakes and keepalives therefore never wait behind bulk data. A TCP lane queue of
2,048 frames or more drops further fast frames (`fast_drop`).

## Reorder buffer

The receiver holds out-of-order frames in a ring sized to 0.5 s of packets (8,192..65,536 slots; `-hold` overrides) and
delivers in order. A gap is skipped after the reorder wait: clamp(8 x RTT, 500 ms, 1 s) with `-rtt-auto 1`. The 500 ms floor must
stay above BBR ProbeRTT stalls (200-290 ms): a 200 ms floor caused skips and slow single streams. With only UDP lanes,
`-udp-wait-auto 1` (off by default) uses clamp(6 x max RTT, 120..500 ms); in netns at 1 % loss this gave a 0.12 s wait with
unchanged p50/p95. A frame that arrives after
its gap was skipped is dropped (`late`).

## Sizes are time

Queues, the not-sent low-water mark and buffers are sized as time at the lane's measured rate (`-queue-ms`, `-lowat-ms`,
`-udpbuf-ms`), so the same settings work on different line speeds.
