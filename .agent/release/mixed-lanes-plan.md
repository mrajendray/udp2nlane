# Mixed lanes and the UDP policer: plan (for review, no code)

Status: plan only. Nothing here starts on lane code before the owner's word; v0.1 stays as it is. Facts first, then inferences marked as such.

## 1. What was measured

All on the second fibre path (the far end of the second path), real line, temporary server only.

- **UDP upload is policed at about 58-60 Mbit.** Raw path, no tunnel: UDP upload lost 56-89 % at 133-532 Mbit offered, UDP download 0.02-0.05 % up to 518 Mbit. The police acts upstream only.
- **UDP lanes upstream (0.0.55-0.0.58 cells):** 46-58 Mbit whatever the stream count (1 or 8), the per-lane cap and the tail repair on or off; 5-7 retransmits per 15 s run at 1 stream, 110-401 at 8; full-size ping p95 99-539 ms. Job 184 (policed-path upload, 0.0.58): TCP lanes 451 Mbit, UDP lanes 59 Mbit, p50 55.7 / p95 108 ms.
- **TCP lanes through the same path:** 457-475 Mbit up and down at the idle RTT.
- **UDP download:** 326-362 Mbit against 457-475 for TCP lanes. Not the police (it acts upstream). Unexplained: no cap trace of that arm exists.
- **Host ceiling (job 172, with `-rate-total 950`):** TCP lanes 803 down / 781 up; UDP up 54-57 (the police again), UDP down about 612-617. So the host and its NIC are not what holds UDP at 58 up.
- **Loss pattern under the police (what the code sees):** the police drops UDP above its rate with no queue, so the lane's loss share is high (above 10 % whenever it offers more than about 58 Mbit) while the ack round-trip time does not rise. A congested path drops after a queue has built, so loss comes with a delay rise.
- **What the tool does today:** `-transport auto` falls back only on failed connects (two failures within 10 s) and ranks UDP above TCP by default. The cap rule (`cap_rule` 4, default) cuts a lane's cap x0.8 per window when loss exceeds 2 % with a delay rise, or when loss exceeds 10 % in two judgements (`pol_run` in `lane_cap_loop`); so under a police the cap does converge to about the police rate and stays there. That is the measured "held at the police". It does not detect the police, it adapts to it, and nothing compares it with what TCP lanes would carry.
- **Mixed sessions exist since 0.0.48:** `-lanes-udp K` (lanes 0..K-1 UDP, the rest TCP), one reorder buffer, `pick()` scores by queued frames plus the weight penalty. Measured then (x86 netns, 200 Mbit, one stream): 2 UDP + 2 TCP, no loss: 200 Mbit, p50 20.4 / p95 24.1; 3 % loss on the UDP pair only: 200 Mbit, p50 20.4, p95 105 in the settling second, 5 re-dials in 20 s. In a mixed session the UDP lane cap rule is off (it runs only while every live lane is UDP), so there is no cap-driven bucket; `-rate-total` alone applies.

## 2. Detecting a policed UDP path (rule, inference from the facts)

Policed and congested differ in one thing the tool already measures: **where the loss sits relative to delay.**

| | policed | congested |
|---|---|---|
| loss | high (above 10 %) as soon as the offered rate passes the police rate | starts after a queue has built |
| ack RTT above the lane's 60 s floor | flat (under 5 ms) | rises before and during loss |
| delivery rate after cuts | pinned at one value, whatever the cap | follows the competing traffic and moves |
| the other lane type | TCP lanes on the same path carry far more | TCP lanes share the same bottleneck and carry the same or less |

Rule: a UDP lane is judged **policed** when BOTH conditions hold (neither alone is enough), over a window of N cap judgements (proposed 8, about 4-8 s), its cap has been cut for loss with the delay flat (the existing `pol_run` branch) in most judgements, and its delivery rate stayed within ±10 % of one value while the cap fell below it and probed up again. Why both: radio loss on the 5G (handover, interference) is also loss with a flat delay for a few seconds, so the first condition alone would read it as a police; only a delivery rate pinned within 10 % while the cap probes up and down separates a police from a radio dip. The decisive and cheaper test, which needs no waiting for a pattern: **offer a short TCP-lane burst** and compare (see section 3).

Counters that exist today: `lane_cap_cuts_loss_total`, `lane_cap_cuts_delay_total` (the split between loss cuts and delay cuts), `lane_udp_lost_total`, the per-lane cap and delivery-rate gauges, the RTT floor slot gauges, `lane_transport`.
The one missing: **a count of loss cuts judged with the delay flat** (the `pol_run` branch has no counter of its own; `cap_cuts_loss` mixes it with congestion cuts). Without it the dashboard cannot say "policed", and a lab run cannot separate the two cases. It is one counter and one gauge for the pinned delivery rate.

## 3. Mixed-lane behaviour (what the session should do)

- **Weight rule.** Treated per lane type today: the weight rule (retransmitted share against the median of the others) and the re-dial rule work on both kinds. A policed UDP lane has a high share against clean TCP lanes, so it is weighted down; re-dials do not help (the police is on the path, not the slot), the park rule (three re-dials within 2 minutes, 10 minutes parked) ends it. Inference: that already keeps most traffic on TCP in a mixed session, at the cost of a lane that keeps retransmitting.
- **Cap per lane type.** UDP lanes keep the per-lane cap; TCP lanes need none (the kernel's BBR). The open piece is the cap-off state of a mixed session: the cap rule stops when any live lane is TCP, so a UDP lane in a mixed session has no cap and sends into the police at whatever `pick()` gives it. Proposed: keep the UDP cap rule running per UDP lane in a mixed session, with the session bucket as `-rate-total` plus nothing derived from the caps (the cap-driven bucket stays off, as now).
- **Fallback UDP to TCP when the police is detected.** Per session, not per lane: when all UDP lanes read policed (section 2), the session moves its UDP lanes to TCP exactly as `-transport auto` does on failed connects (same `fall_back` path, reason logged as "policed"), and an alarm gauge says why.
- **The way back.** The existing probe (`-probe-s`, doubling to 10x) only checks that UDP connects, which a police does not break. A policed fallback needs a probe that measures: send a rate-limited UDP load (above 80 Mbit for 2 s) on one lane and read loss and delivery; return to UDP only if the delivery passes the TCP lanes' rate times 0.8 or the loss stays under 2 %. Backoff 1 min, doubling and stopping at 2 h, and probing only while the session carries traffic. Cost: 2 s of 80 Mbit is about 20 MB per probe; at the 2 h ceiling that is at most 12 probes a day, about 240 MB a day worst case on a metered link that stays policed (a 30 min ceiling would be about 1 GB a day, which is why it is not used).
- **Mixed as the middle state.** Fallback does not have to be all or nothing: with `-lanes-udp K` the session can keep one UDP lane as the sentinel (probing at low rate) while the others are TCP. Cost: one lane that always retransmits when policed. Not recommended for v0.2; the burst probe above is simpler.

## 4. Recipe outcome

- **Today (v0.1):** on a path with a UDP police, the recipe is TCP lanes (457-475 Mbit measured). That is already in `limits.md` and `docs/howto/transports.md`. Nothing changes for v0.1.
- **What would make UDP lanes safe** (not just fast): (1) the detector of section 2 with its counter, (2) the policed fallback and the measuring probe of section 3, (3) UDP stays first (the owner's decision: UDP lanes with fallback), the bad case is bounded by the detector and the fallback, and an up-front measurement of both transports (a short TCP burst and a UDP burst, compared) is an optional flag, not the default: it would delay first traffic and gives a one-shot snapshot of a path that changes by time of day; and (4) the explained UDP-download shortfall (326-362 vs 457-475), which the police does not account for, with a cap trace. Item 4 is a measurement, not code, and can run first.
- Where UDP lanes win (small routers: 1.5x the TCP lanes on the 5G router, lower CPU per Mbit) the policy stays UDP-first; the detector exists so that the loss of a bad path is bounded to seconds.

## 5. Lab model of a policer

- **Not the existing shaper.** The `SHAPE_A=58` case in `repair_test.sh` (a `tbf` with a buffer of `SHBUF`, default 1500 kB) is a shaper: it queues, the delay rises, and loss is congestion-shaped. It models a congested slow uplink, not a police. `ns_pol.sh` is not a police test either (it changes a `tbf` rate to look for ProbeRTT episodes).
- **The model:** in the client's netns, on the uplink egress, a token-bucket **police** that drops over the rate and never queues: `tc filter add dev vA ... protocol ip u32 match ip protocol 17 0xff police rate 58mbit burst 64k drop`, matching UDP only so TCP lanes pass at the full rate. Two arms to separate the cases: (a) police only (the policed-path shape), (b) tbf shaper at 58 Mbit with the buffer (the congested shape). Same upload, 8 streams, 15 s cells.
- **Detector expectations, stated before running:** in (a) the lane shows loss above 10 %, flat delay, delivery pinned near 58, the "loss cut with delay flat" counter rises, TCP lanes carry about the line rate; in (b) delay rises before loss and the delay-cut counter dominates. If the counter cannot tell (a) from (b) in the lab, the rule of section 2 is wrong and is changed before any real-line test.
- Also in the lab: mixed session `-lanes-udp 2` of 4 under (a): the goodput should approach the TCP lanes' share, the UDP lanes' loss should not raise the p95 beyond what the weight rule costs; measure that, do not assume it.

## 6. The real policed-path test that decides

After v0.1, through the queue, with the owner's standing approval for policed-path tests (temporary server only, nothing persistent, exact PIDs, router budget guard unaffected because the test is not on the router). One job, upload and download, 15 s cells, alternating order:

1. TCP lanes (control), 2. UDP lanes (today's behaviour), 3. mixed `-lanes-udp 2` of 4, 4. the policed fallback and measuring probe (when built), plus plain WireGuard as the reference arm of the latency bar.
Counters read per cell (path check, as in the verdict script): lane transports, loss cuts with the delay flat, cap and delivery gauges, lane_udp_lost, and the UDP download cap trace (`CAPTRACE`) that is missing from the earlier download arm.
Decision: the policed detector goes into a release only if (a) the policed-path upload reads policed in the first N seconds in at least 9 of 10 runs, (b) negative controls: no "policed" reading in 10 of 10 runs each on the policed host's UDP download AND on the owner's production-shaped paths, the home line to the test server and the 5G router, with UDP lanes (a false positive on the router would drop it from about 200 to about 140 Mbit), and (c) the session after fallback carries at least 0.9 of the TCP-lane rate. Otherwise TCP stays the documented answer for policed paths.

Open before any of this: whether the UDP download shortfall is a policer, a host limit, or the cap (item 4 of section 4). It decides how much of the detector is needed in the download direction.

## 7. What runs first, at no code cost (queue jobs, lab harness stays in the lab repo)
- (a) The UDP download shortfall (326-362 vs 457-475 Mbit) with a cap trace, on the policed path if the far-end temporary server is available.
- (b) The lab police model of section 5, both arms, against the current binary: what the existing counters (`cap_cuts_loss`, `cap_cuts_delay`, delivery, `lane_udp_lost`) already show before the new counter exists. If they separate the two arms, the new counter is a refinement; if not, it is required.
