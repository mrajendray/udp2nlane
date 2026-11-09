# Limits

Known limits at 0.0.58. "Open" means there is no fix yet.

- **No flow fairness.** The traffic is encrypted, so the tool cannot tell flows apart. Shape inside WireGuard (CAKE or fq_codel
  on the WireGuard interface) if you need fairness.
- **UDP-policed paths.** A path that polices UDP upload holds UDP lanes to the police rate (measured: about 58 Mbit where TCP lanes
  got 464-475), and the tool does not detect it; `-transport auto` only falls back on failed connects. Use TCP lanes there. A
  detector for a rate-flat upstream is open.
- **Reordering above about 5 %** is read as loss on UDP lanes (10 %: 58 Mbit, 25 %: 17 Mbit in netns). Open.
- **A standing queue shared with other flows.** With cross traffic through the same bottleneck, 0.0.56 brought UDP lanes to
  203 / 181 Mbit against 110 / 133 for TCP lanes in netns, but latency under wandering delay is still open.
- **TCP lane black hole:** a black-holed TCP lane costs its in-flight bytes (about 1.5 MB at the tested rate); they are replayed
  after the 5 s detection, later than the reorder wait, so they count as loss. A re-dial costs a few hundred packets
  (0.015 %) even with `-lossless`. Open. UDP lanes repair instead.
- **`-rate-auto` is a limiter only**; set `-rate-total` per line.
- **Fast-path frames** bypass CoDel and the bucket (they are counted).
- **CPU on small hosts.** On a 2 vCPU VPS the kernel, not the tool, is the limit: UDP lanes with `-lane-gso 0` (the default until 0.0.56) carried 0.67-0.70x of TCP lanes at 480 Mbit (the receiver gets 1.0 datagram per message); with `-lane-gso 1`, now the default, 387-396 against 383-399 Mbit. The tool itself stays below half a core.
- **CPU on small routers.** On an MT7981B the UDP lane costs about 1.7x plain WireGuard per Mbit, duplex ceiling about 250-265
  Mbit; user space is at its limit there. An in-kernel (eBPF) data path is a planned item, not built.
- **Residual download stalls on UDP lanes.** With the tail repair (default since 0.0.58) a UDP download still shows a stall second (more than 20 skipped frames in one second) about once in 6 runs on the real line, 100-600 frames each, with the line clean; before the repair it was about once in 1.6 runs.
- **Linux only.** `TCP_INFO` field offsets are hard-coded for 6.x/7.0 kernels.
- **MTU.** No path MTU discovery: the UDP lane datagram size is a constant (at most 1450 bytes, `MTU` in `ulane.rs`) and the tool does not probe the path; keep the WireGuard MTU at 1380.
- **Same version on both ends.** The wire format changed in several 0.0.x versions.
- **Not yet in long production use**; there is no 0.1 release.

## The latency bar

How much extra delay the tool may add under load is judged by one rule, decided by the maintainer (2026-11-09), in tiers. A person barely notices 10 ms over the
baseline: T2 is where more improvement stops mattering, and T3 is the most we accept.

**Inputs of every run.**
- **B**: the idle ping of the raw line, no tunnel: the median of 50 full-size pings at 10 per second right before the run.
- **L**: the raw line loss during the run, in the loaded direction, from a full-size ping stream at 10 per second beside the run (150 or more probes per 15 s cell).
- **W**: plain WireGuard's loaded ping under the same load, when the test has a control arm.

**Loss allowance A.** 0 up to 0.1 % raw loss; +5 ms up to 1 %; +10 ms up to 2 %; above 2 % the run is void. The allowance applies only when at least 3 probes were lost: one lost probe in a hundred is noise (`latency_bar.py` takes the count as its ninth argument).

**Tiers, on the p50 of full-size pings.**

| Tier | Meaning | Loaded (any full-rate transfer of 15 s or more) | Idle (tunnel up, no load) |
|---|---|---|---|
| T1 line-level | within the line's own jitter | B + 5 + A | B + 1 |
| T2 transparent | a person cannot tell the tunnel is there | B + 10 + A | B + 2 |
| T3 tolerable | the limit: visible in a measurement, fine in use | B + 15 + A | B + 3 |
| degraded | above T3 | | |

For a standing queue (3 min or more at the bottleneck) the loaded tiers apply and there is no drift: the last minute within 2 ms of the first.

- **Goal and floor:** the goal for v0.1 is T2 in every measured cell; a release ships only with T3 or better in every cell. T1 is what the cap is tuned toward.
- **Tail:** the p95 must stay within 10 ms of the p50 tier reached (read as: p95 not above the tier's bar + 10 ms); the tier counts only if the tail holds.
- **Line-limited escape:** where W itself is above a tier's bar, the cell passes at that tier if the lane's p50 is within 5 ms of W. Inside the escape the tail is compared like with like: the lane's p95 within 10 ms of plain WireGuard's own p95 in the same round (W95 + 10).
- **Shared bottleneck (cross traffic):** no absolute bar; the lane's p50 and p95 must not be above plain WireGuard and not above TCP lanes under the same load.

The rules are implemented in `tests/netns/latency_bar.py` (`tier()`, CLI `latency_bar.py B L P50 P95 [loaded|idle|standing] [W] [DRIFT] [W95]`, rule checks with `--selftest`).

Test results name the tier per cell (T1, T2, T3, DEGRADED or VOID) together with B, L and A. Measured example: a 450 Mbit shaped line with an idle raw ping of 20.1 ms
and no loss has the bars T1 25.1, T2 30.1 and T3 35.1 ms; a loaded p50 of 31.5 ms is T3, with a p95 limit of 45.1 ms. The test scripts (`tests/netns/`) print B
(`idle_raw=`) and L (`line_loss=`) beside every loaded ping result.

### How the cross-traffic cell is judged in a release
The cross-traffic cell (a shaped line, two competing TCP flows through the same bottleneck, 4 streams down) is judged **in paired rounds against the previous tag**,
not against a fixed ratio. Each round runs, in the same order: the new build, TCP lanes, the previous tag's build, plain WireGuard. The cell passes when:
- the median over three rounds of (new build / TCP lanes) is not below the previous tag's median by more than 0.05;
- the new build's median p50 is not above plain WireGuard's, and its median p95 is not above TCP lanes';
- the absolute ratio (UDP goodput / TCP-lane goodput, the older bar of 0.95) is **reported**, not gated: the TCP-lane arm swings between 94 and 230 Mbit from hour to hour in this cell, so a fixed ratio against it measures the swing;
- the **tail against plain WireGuard is part of the bar** (the lane's p95 not above plain's) and is **open**: UDP lanes' p95 under cross traffic (350-414 ms) sits above plain's (272 ms) in every build measured, so the verdict line shows it as a MISS marked pre-existing, not a regression of the release being judged.
