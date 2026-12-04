# Limits

Known limits at 0.1.0, updated for 0.1.1-burstfix. "Open" means there is no fix yet. Items fixed since 0.1.0 are listed at the end.

- **No flow fairness.** The traffic is encrypted, so the tool cannot tell flows apart. Shape inside WireGuard (CAKE or fq_codel
  on the WireGuard interface) if you need fairness.
- **UDP-policed paths.** A path that polices UDP upload holds UDP lanes to the police rate (measured: about 58 Mbit where TCP lanes
  got 457-475), and the tool does not detect it; `-transport auto` only falls back on failed connects. Use TCP lanes there. A
  detector for a rate-flat upstream is open.
- **Reordering above about 5 %** is read as loss on UDP lanes (10 %: 58 Mbit, 25 %: 17 Mbit in netns). Open.
- **Cross traffic and wandering delay.** Through a bottleneck shared with other flows the shipped UDP lane's p95 is above plain WireGuard's (350-414 ms against 272 ms in netns, a pre-existing MISS of the tail bar, measured on every build) and its share has two states (see "Two states under cross traffic"). Under wandering delay the open question is goodput, not latency: the held-cut state draws 44-77 % of TCP lanes in the lab (0.0.58: 0.75 and 0.44, 0.0.59: 0.63 and 0.77), the real line drew the released state; the latency against plain WireGuard is T1. Open. On the merged build a8e93cb (jobs 259 and 261, `.agent/measurements/netns.md`) the cross-traffic gate and the wander goodput gate both FAIL their bars, as the 0.0.59 tag build did: cross traffic -20.2 Mbit paired difference (standard error 34.2, 8 rounds, bar -18.6), wander goodput 70 Mbit at 15 ms and 95 at 40 ms against 114 and 104 for TCP lanes. The tag build read the same on the same gates (job 215: wander 15 UDP 71 against TCP lanes 113, wander 40 UDP 86 against 112; gate 2 failed its own bar in most of its runs), and the cross-traffic difference of -20.2 Mbit is inside one standard error (34.2). They are known limits carried over from 0.0.59, not regressions of the 0.0.60 changes.
- **TCP lane black hole:** a black-holed TCP lane costs its in-flight bytes (about 1.5 MB at the tested rate); they are replayed
  after the 5 s detection, later than the reorder wait, so they count as loss. A re-dial costs a few hundred packets
  (0.015 %) even with `-lossless`. Open. UDP lanes repair instead.
- **`-rate-auto` is a limiter only**; set `-rate-total` per line.
- **Fast-path frames** bypass CoDel and the bucket (they are counted).
- **CPU on small hosts.** On a 2 vCPU VPS the kernel, not the tool, is the limit: UDP lanes with `-lane-gso 0` (the default until 0.0.56) carried 0.67-0.70x of TCP lanes at 480 Mbit (the receiver gets 1.0 datagram per message); with `-lane-gso 1`, now the default, 387-396 against 383-399 Mbit. The tool itself stays below half a core.
- **CPU on small routers (accepted for 0.1).** On a two-core MT7981B router the lane tops out near 200 Mbit (177-220) on many
  streams where plain WireGuard reaches 321-371; a single stream matches plain, and it is about 1.5x what TCP lanes reach on
  the same router. The cause: every packet is received twice by the kernel (once as the lane's UDP datagram, once as the
  WireGuard datagram looped back to the local socket), with a user-space hop in between, so the lane costs 0.44 % of the
  router's CPU per Mbit against 0.24-0.26 % for plain WireGuard (1.7-1.9x). An in-kernel data path, which removes both the
  second receive and the user-space hop, is the exploration after 0.1.
  A full round on 0.0.59 (8 streams down, 15 s cells alternating with plain): in the two default cells plain carried 375 / 335 Mbit
  at p50 45-47 ms and the lanes 196 / 216 Mbit at p50 71-73 ms (p95 114-147), so the lanes carry 0.52-0.64 of plain and add
  24-28 ms of p50: DEGRADED under the latency bar, the same ceiling as 0.0.58. The router cannot drain the lane socket as fast
  as the line fills it (its receive queue peaked at 1.75-2.0 MB with no drops; the router was 84-89 % busy), so the delay is
  queueing on the router. The third cell, with the experimental `-lane-reorder-adapt`, carried 230 Mbit against plain 336 (0.68)
  at p50 +45 ms, its queue peaked at 4.5 MB and 148 datagrams were dropped. One stream is at or above plain, but that round is
  not comparable (plain fell from 130 to 49 Mbit during it). A client that follows the line's and the router's drain rate is
  the fix after 0.1.
- **Residual download stalls on UDP lanes.** With the tail repair (default since 0.0.58) a UDP download still shows a stall second (more than 20 skipped frames in one second) about once in 6 runs on the real line, 100-600 frames each, with the line clean; before the repair it was about once in 1.6 runs.
- **Needless re-dials.** A TCP lane whose retransmit share is 2-4 % against others near zero is re-dialed, even when the cause is the client's own lossy uplink (a download's client-side counters are its upstream packets). Since 0.0.59 a re-dial no longer costs frames (the reorder wait for the gaps it opens is doubled once), but each one still restarts a connection, and a lane is parked for 10 minutes after three re-dials within two minutes (a quarter of a four-lane session's capacity and a raised tail while parked; seen once in 12 real-line rounds). Open: judge the lane by the retransmit share of the direction that carries the data.
- **Two states under cross traffic.** With competing flows through the same bottleneck the UDP lane draws either a normal share of the line or a low state of 40-80 Mbit, from a held-cut cap, for a whole run. Both 0.0.58 and 0.0.59 draw it, in about one cell in seven (7 of 48 gate-2 arms: 0.0.59 4 of 24, 0.0.58 3 of 24); over the 24 paired rounds the two builds are indistinguishable (means 156.8 and 156.0 Mbit, paired difference +0.8 Mbit with a standard error of 14.5). It was seen somewhat more often right after a plain-WireGuard arm (5 of 24 arms) than after a TCP-lane arm (2 of 24; not significant), and a 10 s idle gap between arms did not remove it. Open: a cap that follows the line (`.agent/kb/BUCKET-FOLLOWS-LINE.md`).
- **Wire version.** The UDP lane's HELLO names a wire version (1 in this build); two builds with different versions refuse each other at the first datagram: the server answers a 7-byte refusal and counts it (`udp2nlane_udp_wire_mismatch_total`), the client stops with "wire version mismatch ... both ends must be the same udp2nlane build". A client of this build against a server from before the wire version fails the signature check instead and says so. Both ends must run the same build; any later change of the datagram, the ack block or the handshake bumps the version.
- **Extra median delay of UDP lanes on the fibre line.** At the same goodput, UDP lanes carry about 20 ms more median delay than TCP lanes on the home fibre line (job 252, one rep per cell, two passes, build with the 1024-packet window: p50 55.7 and 48.5 ms against 28.5 and 30.5 ms for TCP lanes; `.agent/measurements/real-link.md` section 23). The cause is a standing queue at the sender's intake and in the reorder ring; it is a known limit of this release, not something the fix removes.
- **Duplicate retransmits (5G router and the home fibre line).** The tail repair (default since 0.0.58) retransmits frames that then arrive as copies. On the 5G router (most likely because its acks arrive late and bunched): 2.3 % of the downlink datagrams in one 8-stream cell (lane GSO off, cap on) and 0.4-0.9 % on one stream (11.8 % with the cap off). On the home ~520 Mbit fibre line to the data-centre host, 8 streams down on 0.0.59: UDP lanes carried 358-393 Mbit against 456-464 for TCP lanes, and 92-98 % of the server's retransmitted frames (19.8-81.6 thousand per cell) arrived as copies of frames already delivered, while real loss was 0.1-0.3 % of the frames (`.agent/measurements/real-link.md` section 22). Two rules of the tail repair make them: a datagram that slid out of the ack window unacked is judged lost (12-29 % of the retransmitted frames on the fibre line, 40-57 % on the router, 64 % in the experimental reorder-adapt cell; the window was 256 packets in the measured 0.0.59 build, about 30 ms of a lane's traffic at that rate, and is 1024 since), and a probe after an ack gap judges every stored datagram older than the probe time, up to 512 (the rest; the packet and time thresholds are not separated from it by the counters). It costs bytes and receive CPU; how much of the gap to TCP lanes it explains has not been separated, and no cost to goodput or latency was measured on the router. The repair buys the real line's stall rate, 0.64 down to 0.17 stall seconds per run. Since the unreleased instrumentation: counters per judging rule, two ack-gap histograms and the attribution switches `-lane-slid-repair` and `-lane-probe-run` (defaults unchanged). The fix (the probe judges its two oldest datagrams first, a 1024-packet ack window) is in 0.0.60 and 0.1.0 (`.agent/release/spurious-fix.md`); telling a slid-but-delivered datagram from a lost one exactly needs the receiver to report what it delivered (a wire change, held back unless the counters call for it).
- **Linux only.** `TCP_INFO` field offsets are hard-coded for 6.x/7.0 kernels.
- **MTU.** No path MTU discovery: the UDP lane datagram size is a constant (at most 1450 bytes, `MTU` in `ulane.rs`) and the tool does not probe the path; keep the WireGuard MTU at 1380.
- **Same version on both ends.** The wire format changed in several 0.0.x versions. 0.1.0 and 0.0.60 share wire version 1 and
  work together.
- **Router latency on 0.0.60 and 0.1.0 (below the T3 floor in the default cells).** On the two-core 5G router, 8 streams down,
  the lanes carried 238 / 231 Mbit against plain 335-358 at a p50 65-78 ms above plain WireGuard (lab job 269). The spurious-repair
  fix removed the accidental loss cuts that held 0.0.59 at +24 / +28 ms; the cap's delay cut alone does not hold the router's
  receive queue (`.agent/release/standing-queue-cap-delay-cut.md`). Recipe for such a router: a fixed server rate below its
  drain rate, `-rate-total 220` (job 242: p50 +5.8 ms). 0.1.0 ships with these default cells below the floor of the bar
  below, as a known exception decided by the maintainer. Open: the delay cut and growth clamp, after 0.1.
- **A UDP lane can stay cut to the floor.** After delay cuts take one lane's cap to the 5 Mbit floor, the lane carries too little
  to count as cap-limited, its delivery estimate reads 0 and the level-up to the session mean (which needs an estimate above
  1 Mbit) never runs, so it stays starved until a re-dial resets it. Seen on a 300/300 fibre line at 56 ms, 3 UDP lanes: one
  lane starved in 24 % of the seconds of a 300 s download, 200 Mbit against 306 for plain TCP with 4 streams. A Raspberry Pi 4
  on the same line reached 217 Mbit on one stream and hit the floor for only 2 s, so the trigger is likely the two-core router's
  receive path. TCP lanes avoid the trap (264 Mbit on that line) but cost the router CPU and latency (loaded p50 +34 ms over the
  idle tunnel ping). Open, after 0.1, together with the delay cut.
- **Not yet in long production use.**

Fixed since 0.1.0:
- **`-udpbuf` clamped by the kernel without a warning (fixed in 0.1.1-3fix: now a warning).** The socket buffer the tool asks for
  (4 MiB) is capped at `net.core.rmem_max` / `net.core.wmem_max`; on a stock Ubuntu host (212992) the socket gets about 416 KB
  and drops datagrams under load (`UdpRcvbufErrors`, the `d` field of `ss -ulm`). Since 0.1.1-3fix the tool reads the buffer back
  and prints one warning at start (`warning: -udpbuf asked N bytes, the kernel granted M ...`, M as the kernel reports it,
  double the effective size), and the gauge `udp2nlane_socket_rcvbuf_bytes` shows the grant. The clamp itself is the host's:
  raise both, for example `sysctl -w net.core.rmem_max=16777216 net.core.wmem_max=16777216` (persist in `/etc/sysctl.d/`).
- **Packet-number wrap on a UDP lane (fixed in 0.1.1-3fix).** After 2^32 datagrams on one lane connection (about 5.5 days at 9
  thousand a second) every ack was ignored and the lane re-dialled by the no-ack rule, a hiccup of about 2 s.
- **Idle UDP lane declared dead on its first send (fixed in 0.1.1).**

## The latency bar

How much delay the tool may add is judged against what the user would otherwise have: plain WireGuard under the same load.
In the maintainer's words: if plain WireGuard is above the raw latency under some condition, udp2nlane should not be far from
it; ours = WireGuard + the tier value. A person barely notices 10 ms, so T2 is where more improvement stops mattering, and T3
is the most a release accepts.

**Inputs of every run.**
- **R**, the reference: plain WireGuard's loaded ping under the same load in the same run (the plain arm: its p50 for the
  tiers, its p95 **R95** for the tail). Without a plain arm (production monitors, for example) R = B, and the verdict says so;
  idle through plain WireGuard is B within a millisecond.
  A plain arm that carries less than half the lane's goodput in the same cell is not a comparable reference (at 1 % loss
  plain WireGuard crawls at a few Mbit with a low ping): then R = B with the loss allowance, and the verdict says
  "plain arm not comparable (goodput X vs Y Mbit)".
- **B**: the idle ping of the raw line, no tunnel: the median of 50 full-size pings at 10 per second right before the run.
- **L**: the raw line loss during the run, in the loaded direction, from a full-size ping stream at 10 per second beside the
  run (150 or more probes per 15 s cell).

**Loss allowance A** (only without a plain arm). 0 up to 0.1 % raw loss; +5 ms up to 1 %; +10 ms up to 2 %; above 2 % the run
is void. It applies only when at least 3 probes were lost: one lost probe in a hundred is noise. With a plain arm there is
no allowance: plain WireGuard under the same load has already paid for the line's loss (the 2 % void rule still holds).

**Tiers, on the lane's p50 of full-size pings.**

| Tier | Meaning | Loaded (any full-rate transfer of 15 s or more) | Idle (tunnel up, no load) |
|---|---|---|---|
| T1 line-level | within the line's own jitter | R + 5 (without a plain arm: B + 5 + A) | B + 1 |
| T2 transparent | a person cannot tell the tunnel is there | R + 10 (B + 10 + A) | B + 2 |
| T3 tolerable | the limit: visible in a measurement, fine in use | R + 15 (B + 15 + A) | B + 3 |
| degraded | above T3 | | |

- **Tail:** a tier counts only if the lane's p95 is at most R95 + the tier's offset + 10 ms; without a plain arm (and for
  the idle tier), at most the tier's p50 bar + 10 ms, as before.
- **Standing queue** (3 min or more at the bottleneck): the loaded tiers, and no drift: the last minute within 2 ms of the
  first.
- **Shared bottleneck (cross traffic):** the same rule; plain WireGuard under the same cross traffic is the reference.
- **Distance to raw:** every verdict also prints the lane's p50 minus B. In the maintainer's words: distance to raw is a
  measurement only, never a gate: better if we can, not blocking if not. It keeps the ambition visible: transparent against
  the raw line itself.
- **Goal and floor:** the goal for v0.1 is T2 in every measured cell; a release ships only with T3 or better in every cell;
  T1 is what the cap is tuned toward. Every real-line and release-gate run therefore carries a plain arm in the same run.

Verdict lines print R and its source (plain or raw), B, L, A, the tier and the distance to raw. Example: a line with B 20.1 ms
and no loss, plain WireGuard at p50 26.0 / p95 34.0 under the load: the bars are T1 31.0, T2 36.0, T3 41.0 ms; a lane at
p50 33.5 / p95 47.0 is T2 (tail limit 34.0 + 10 + 10 = 54.0), 13.4 ms from raw.

The rules are implemented in `tests/netns/latency_bar.py` (`--selftest` checks them).

### How the cross-traffic cell is judged in a release
The cross-traffic cell (a shaped line, two competing TCP flows through the same bottleneck, 4 streams down) is judged **in paired rounds against the previous tag**,
not against a fixed ratio. Each round runs the new build, TCP lanes, the previous tag's build and plain WireGuard; the new build and the previous tag alternate the slot right behind the plain arm from round to round. The rules are on the **paired difference** of the goodput (new minus previous, per round), not on a median of ratios, because the median of ratios moves on the low cells alone (0.0.59: 0.86 against 0.925 while the means over 24 paired rounds were equal). The cell passes when:
- the mean paired difference is not below -10 % of the previous tag's mean goodput, and the new build has at most one more low cell (a cell under 0.5x of the TCP lanes) than the previous tag; the standard error of the difference is always printed;
- INCONCLUSIVE after four rounds (the difference below -10 % but within one standard error of zero, or the low-cell count exactly two above the previous tag's) runs four more rounds once and re-judges the pooled eight with the same two conditions: below -10 % after the pool, or the low cells still two or more above, is a fail;
- the new build's median p50 is not above plain WireGuard's, and its median p95 is not above TCP lanes';
- the absolute ratio (UDP goodput / TCP-lane goodput, the older bar of 0.95) is **reported**, not gated: the TCP-lane arm swings between 94 and 230 Mbit from hour to hour in this cell, so a fixed ratio against it measures the swing;
- the **tail against plain WireGuard is part of the bar** (the lane's p95 not above plain's) and is **open**: UDP lanes' p95 under cross traffic (350-414 ms) sits above plain's (272 ms) in every build measured, so the verdict line shows it as a MISS marked pre-existing, not a regression of the release being judged.
