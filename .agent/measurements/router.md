# Router measurements

aarch64 router (MT7981B, two Cortex-A53 cores, OpenWrt) on a mobile line: CPU gates and acceptance rounds.

Extracted from the design notes; each block names its source. Numbers are as recorded at the time (versions, dates and setups in the headings); later versions may differ.

<!-- source: .agent/kb/UDPLANE.md -->
## 18. Router CPU gate, 0.0.38 on site-b (2026-11-07 22:38 and 22:56): FAIL at 2.4x

Setup: site-b (MT7981B 2x A53, OpenWrt, kernel 6.12.112, aarch64 musl static build of 0.0.38), server on vps-a, WireGuard (one interface) through the lane or direct; `lab/router/router_gate.sh` / `router_gate_m.sh` (fixedrate.sh: iperf3 TCP CUBIC at 200 Mbit down and 30 Mbit up, 15 s, router busy from /proc/stat over both cores, 4 UDP lanes, `-threads 1`). Arms alternated A B C A B C A: A = plain WireGuard (control), B = UDP lane, C = UDP lane + `-lane-gso 1`. The 5G line moved between 57 and 200 Mbit from one minute to the next, so goodput is not comparable between arms; busy % per delivered Mbit is.

| arm | down Mbit | router busy % | busy %/Mbit | tool share of one core | usr / sys / sirq % |
|---|---|---|---|---|---|
| A | 137 | 24.2 | 0.18 | - | 4.1 / 10.8 / 9.3 |
| B | 76 | 56.8 | 0.75 | 42.6 | 8.7 / 34.0 / 14.1 |
| C | 154 | 83.9 | 0.54 | 57.9 | 7.5 / 53.1 / 23.4 |
| A | 57 | 12.4 | 0.22 | - | 3.5 / 4.9 / 4.0 |
| B | 156 | 83.8 | 0.54 | 57.6 | 8.3 / 52.6 / 22.9 |
| C | 156 | 84.7 | 0.54 | 58.1 | 7.9 / 53.4 / 23.3 |
| A | 200 | 44.4 | 0.22 | - | 3.1 / 27.0 / 14.3 |
| B (metrics pass) | 154 | 84.4 | 0.55 | 58.1 | 8.0 / 52.4 / 24.0 |
| C (metrics pass) | 153 | 82.9 | 0.54 | 56.5 | 8.4 / 51.7 / 22.8 |

The first B (76 Mbit, 0.75) was the line, not the lane: the same arm later read 156 and 154 at 0.54-0.55. Up (30 Mbit target, 6-23 Mbit delivered) is too small to read. Ratio to plain WireGuard: 0.54 / 0.22 = **2.4x** against the gate of 1.3: FAIL. GSO changes nothing on the router (C = B). Rehearsal on x86 (cpu_gate.sh, whole-host core-seconds) looked fine (B and C within 2.5 core-s of the load alone): the A53 is about 9x slower per packet than the x86 core (about 40 us per datagram of tool CPU against 4.4 us), and the x86 rehearsal cannot show that. Note on the rehearsal: three of five spikes of +1..3 cores in the x86 rehearsal landed on UDP-lane arms but one on the plain-WireGuard control, and none reproduced on a quiet host: host noise, not a lane problem.

Tool counters over the whole metrics pass (15 s down + 15 s up, one client, 4 lanes), B / C: UDP datagrams received 242642 / 237316, sent 32534 / 32455, ack datagrams sent 3072 / 3065 (0.09 per data datagram sent: acks are not the cost), lost 293 / 192 (0.12 % / 0.08 %), summed srtt of 4 lanes 128 / 125 ms, late_dropped 0, udp_out_drop 0, delivered 241583 / 235930, wg_in 85512 / 80668, process CPU 11 s, write calls (sendmmsg) 21040 / 21834 = 1.55 / 1.49 datagrams per call on the router's mostly-ack send side. Router /proc/net/snmp Udp: InErrors, RcvbufErrors, SndbufErrors all 0 (absolute, since boot). There is no recvmmsg counter yet (to add in the next round).

Reading: the cost is the structure, not drops or acks. At 154 Mbit the tool takes about 58 % of one of the two cores (about 29 % of the host) and sys goes from 27 % (plain WireGuard at 200 Mbit) to 52 % at 154 Mbit: each datagram is one UDP receive into user space plus one loopback send into the kernel's WireGuard, which plain WireGuard does not have. Decisions (reviewer, accepted): the quinn spike is cancelled (an AEAD per packet on top of the same kernel crossings cannot pass a gate this one failed); one bounded receive-path round next: `-lane-gso`-style `-lane-gro` (UDP_GRO on the lane and WireGuard-side sockets, recvmmsg with the UDP_GRO cmsg, segments split in user space), datagrams-per-recvmmsg and per-sendmmsg counters, no per-datagram allocation on the rx path; x86 first (process CPU per packet must drop there), then one router run A B C'. Read-out there: tool share (now 29 % of host at 154 Mbit) and sys (now 52 %). Bar: 1.3x long term; if the round lands at 1.6x or better (about 0.35 %/Mbit, about 280 Mbit ceiling on this router) the UDP lane is usable on site-b as a clear step over the TCP lanes (0.54 is 25 % below their 0.7); otherwise the choice for the maintainer is a stronger router or an in-kernel data path after v0.1. Repair (step 3) waits for this round.

<!-- source: .agent/kb/UDPLANE.md -->
## 18b. GRO round (v0.0.39, 2026-11-07 23:34): UDP_GRO coalesces on the router but saves under 8 % of the tool's CPU

v0.0.39 adds `-lane-gro 0|1` (default 1): UDP_GRO on the lane sockets (client and server), recvmmsg with the UDP_GRO cmsg, the datagrams of a coalesced message are slices of the receive buffer (no copy), and counters `udp2nlane_udp_recvmmsg_calls_total`, `_recv_messages_total`, `_recv_datagrams_total`, `_sendmmsg_calls_total`, `_send_messages_total`, `_send_datagrams_total`. Not enabled on the WireGuard-side socket (loopback does not coalesce). x86 netns (veth, with and without netem, veth NAPI toggled off/on, 200-900 Mbit): 1.0 datagram per message in every arm, tool CPU 5-6 us per datagram with and without GRO: the veth path cannot show it. Router run (site-b, 200 down / 30 up, 15 s each, `lab/router/router_gate3.sh`, same minutes, plain WireGuard first and last):

| arm | down Mbit | router busy % | busy %/Mbit | tool share of one core | usr / sys / sirq % | rx messages per recvmmsg call | datagrams per message | tool CPU per datagram (rx+tx) |
|---|---|---|---|---|---|---|---|---|
| A plain WG | 50 | 24.8 | 0.50 | - | 2.7 / 15.9 / 6.2 | - | - | - |
| B, gro 0, 4 lanes | 153 | 84.4 | 0.55 | 56.6 | 7.6 / 53.6 / 23.2 | 13.06 | 1.000 | 29.6 us |
| B', gro 1, 4 lanes | 159 | 84.4 | 0.53 | 56.2 | 7.8 / 54.3 / 22.3 | 5.85 | 1.886 | 28.0 us |
| gro 1, 2 lanes | 154 | 82.6 | 0.53 | 54.7 | 7.8 / 52.6 / 22.2 | 6.11 | 2.026 | 27.1 us |
| A plain WG | 53 | 20.9 | 0.40 | - | 2.6 / 13.2 / 5.1 | - | - | - |

Reading: (1) GRO works on the router (1.9-2.0 datagrams per message, recvmmsg calls and messages per call fall) but the tool's CPU per datagram only goes from 29.6 to 28.0 us (-5 %), 27.1 us with 2 lanes (-8 %), and the host busy % per Mbit does not move (0.55 -> 0.53): the cost is not in the syscall count. sys stays at 52-54 % against 27 % for plain WireGuard at 200 Mbit, so the kernel part (UDP receive of the lane, loopback send into WireGuard, loopback receive, WireGuard decrypt) dominates, as in section 18. (2) 2 lanes cost the same per Mbit as 4 (0.53), and lose a little more (977 vs 507 datagrams per run). (3) Plain WireGuard delivered only 50-53 Mbit down in both control arms (one TCP flow through one WireGuard flow on a line that caps a flow), so its %/Mbit here (0.40-0.50) is inflated by fixed costs; the valid control remains 0.18-0.22 %/Mbit at 137-200 Mbit from the first run. The lane delivers 3x the goodput of plain WireGuard in the same minutes (153-159 vs 50-53), which is what it is for. Ratio to plain WireGuard stays about 2.4x (0.53-0.55 vs 0.22). The per-frame Vec in consume_frames/on_data (a malloc per frame on the A53) is the next item.

<!-- source: .agent/kb/UDPLANE.md -->
## 18d. Router CPU gate, 0.0.40 on site-b (2026-11-08 04:10): lane 1.2-1.6x plain WG, GSO is the lever

Fixed 200 Mbit down + 30 up, 15 s per arm, same minutes, aarch64 musl 0.0.40, server on vps-a. 

| arm | down delivered Mbit | down busy %/Mbit | up busy %/Mbit | tool share of a core (down) | rx dg/message | tx dg/call | tool CPU per datagram | UDP lost |
|---|---|---|---|---|---|---|---|---|
| A plain WG | 93 | 0.31 | 0.44 | - | - | - | - | - |
| B gro 1, 4 lanes | 167 | 0.50 | 0.89 | 55.5 % | (counter line invalid) | | | |
| G gro 1 + `-udp-gso 1`, 4 lanes | 216 | 0.36 | 0.99 | 45.1 % | 2.48 | 1.31 | 22.1 us | 210 |
| L gro 1 + `-udp-gso 1`, 2 lanes | 207 | 0.36 | 0.83 | 42.5 % | 2.96 | 2.29 | 20.1 us | 412 |
| A plain WG | 71 | 0.23 | 0.40 | - | - | - | - | - |

Reading (reviewer, accepted): the loopback hop into WireGuard was the block; GSO into the WG socket (`-udp-gso 1`) removes most of it on the A53 (0.50 -> 0.36 %/Mbit). Down direction: **1.6x against the robust control** from the first run (0.22 at 137-200 Mbit, 0.18 at 137), **1.2-1.55x against the same-minute plain WG** (0.23-0.31 at only 71-93 Mbit, a weak line, so that control is noisy); the bar was 1.3, so the gate is not passed on the robust control. Ceiling about 250-275 Mbit on this router. Up direction about 2x (0.83-0.99 vs 0.40-0.44), a small absolute cost at 30 Mbit. Tool CPU per datagram 40 -> 28 -> 21 us across the three rounds. In the same minutes the lane delivered 207-216 Mbit while plain WG delivered 71-93.

Decisions: tuning stops here. 0.0.41 turns `-udp-gso` on by default (it falls back to sendmmsg if the kernel refuses) and keeps `-lane-gro 1`; no other code. Router profile: 2 lanes, `-threads 1`, `-hedge 0` (documented in router.md). The maintainer decides acceptance; work does not wait for it. Script fix: the counter line of the first lane arm printed negative deltas (snapshot invalid); router_gate3.sh now prints "snapshot invalid" instead and settles 6 s after the switch.

<!-- source: .agent/kb/UDPLANE.md -->
## 18f. Router measure with an idle baseline, 0.0.42 on site-b (2026-11-08 06:04, router_gate4.sh)

15 s per arm, 2 lanes, server on vps-a. Z (router idle, nothing running): 7.7 % and 6.0 % busy, mean 6.85 %; net = busy - 6.85. Net %/Mbit divides by the Mbit delivered (down + up).

| arm | delivered down / up Mbit | router busy % | net busy % | net %/Mbit | tool share of a core |
|---|---|---|---|---|---|
| Z idle (before / after) | - | 7.7 / 6.0 | 0 | - | 0 |
| plain WG duplex | 20 / 30 | 28.0 | 21.2 | 0.42 | - |
| lane duplex | 178 / 30 | 80.4 | 73.6 | 0.35 | 39.5 % |
| lane up 30 | 0 / 30 | 29.8 | 23.0 | 0.77 | 18.8 % |
| lane up 100 requested | 0 / 14 | 24.0 | 17.2 | 1.2 (14 Mbit only) | 13.1 % |
| lane up 30, gather 1000 us | 0 / 30 | 27.5 | 20.7 | 0.69 (-10 % vs 0.77) | 17.0 % |
| lane up 100 requested, gather 1000 us | 0 / 52 | 43.7 | 36.9 | 0.71 | 29.4 % |
| lane duplex, gather 1000 us | 207 / 31 | 84.7 | 77.9 | 0.33 (-8 % vs 0.35) | 38.8 % |

Reading: (1) duplex is not the sum of the parts guessed earlier: lane duplex costs 0.35 net %/Mbit at 178+30 Mbit (the sum guess was ~100 % at 200+30; measured 80 % at 208 Mbit), and 84.7 % at 238 Mbit with the gather: the router is near its ceiling at about 240-250 Mbit duplex. (2) Subtracting the idle baseline lowers every figure by about 7 points but does not remove the up/down gap: up-only 0.77 net vs duplex 0.35 net per Mbit. (3) The gather helps by 8-10 % at 30 Mbit up and in duplex (clears the 5 % bar): it stays, becomes adaptive before it becomes a default. (4) The uplink delivered only 14 Mbit of the 100 requested in one arm and 52 in another: per-Mbit cost at higher upload rates cannot be read from these two arms (the line, not the tool, limited them). (5) Plain WG in duplex delivered only 20 Mbit down in the same slot while the lane delivered 178-207: the lane's gain on this line is not a CPU effect.

<!-- source: .agent/kb/UDPLANE.md -->
## 19b. Router repair gate, 0.0.44 on site-b (2026-11-08 07:29, router_gate5.sh)

15 s per arm, router profile (2 lanes, `-threads 1`, `-hedge 0`), server on vps-a; Z idle 10.2 % and 6.8 % (mean 8.5 %), net = busy - 8.5. The plain-WG duplex control was accepted on the first try (the line gave 183 Mbit down; the rule was >= 150).

| arm | delivered down / up Mbit | router busy % | net busy % | net %/Mbit | tool share of a core | tool us per datagram |
|---|---|---|---|---|---|---|
| plain WG duplex | 183 / 12 | 47.9 | 39.4 | 0.20 | - | - |
| plain WG up-only 30 | 0 / 30 | 14.8 | 6.3 | 0.21 | - | - |
| lane duplex | 183 / 30 | 80.3 | 71.8 | 0.34 | 39.6 % | **16.2** (415,613 datagrams) |
| lane up-only 30 | 0 / 30 | 25.8 | 17.3 | 0.58 | 17.4 % | 27.9 (109,714 datagrams) |

Reading: (1) duplex, same 183 Mbit down on both: lane 0.34 vs plain 0.20 net %/Mbit = **1.7x** (the first-night controls gave 1.75-2.5; the idle share varies from 6 to 10 % between runs, so the ratio is good to about +-0.2). (2) Tool cost per datagram with repair on: 16.2 us in duplex against 21 us for 0.0.42 (bar 23): the repair bookkeeping is invisible next to the gather, the fpool and the 256-bit window; up-only is 27.9 us (30 Mbit, small batches, per-datagram fixed costs; the up-only arm was 27 us for 0.0.40 as well, no repair penalty visible). (3) Repair on the real 5G line (this slot's loss was small): 39 datagrams judged lost, 174 frames retransmitted (the judge also retransmits datagrams whose ack was late: time threshold and PTO, 2 probes), **0 skipped**, 13 late (duplicates after delivery, dropped), 0 slid, 0 aged, 0 given up. Up-only: 20 lost, 20 retransmitted, 1 PTO, 0 skipped. (4) Up-only lane 2.7x plain WG per net Mbit (0.58 vs 0.21) at 30 Mbit: the small-batch cost, not repair; the hot-path rewrite is the lever. Plain WG up-only (30) is not the same as its duplex share (the up direction was only 12 Mbit in the duplex arm that minute).

<!-- source: .agent/kb/UDPLANE.md -->
## 19c. Placement slot on the two A53 cores, 0.0.45 (2026-11-08 07:50-09:00, router_place.sh): no layout beats today by 5 %

Runtime settings only (restored after every run): L0 = today (NIC irq 76/77 mask 3 = both cores, handled on core 0; RPS eth0/eth1 = core 1; tool unpinned) | L1 = tool pinned to core 1, NIC irq + RPS on core 0 | L2 = tool pinned to core 0, NIC irq + RPS on core 1. Lane duplex 200 down + 30 up asked, 15 s, router profile. The 5G line swung between 13 and 220 Mbit down from one minute to the next (plain WG got 13-162 Mbit in the control arms), so most plain-WG controls and two lane arms (35 and 55 Mbit down) are unusable; the table has only lane arms that delivered >= 175 Mbit down.

| layout | delivered down / up Mbit | router busy % (cpu0 / cpu1) | busy % per delivered Mbit | tool share of a core | tool us per datagram |
|---|---|---|---|---|---|
| L0 (run 1) | 180 / 30 | 81.0 (77.3 / 84.8) | 0.386 | 39.8 % | 16.6 |
| L0 (run 2) | 217 / 30 | 87.6 (85.3 / 90.0) | 0.355 | 40.5 % | 14.8 |
| L1 (twice, same settings) | 209 / 31 and 219 / 30 | 84.1 (80.1 / 88.3) and 84.6 (78.9 / 90.3) | 0.350 and 0.340 | 40.7 % and 40.8 % | 15.3 |
| L2 (run 1) | 175 / 30 | 76.2 (89.3 / 62.9) | 0.372 | 36.2 % | - |
| L2 (run 2) | 205 / 32 | 82.1 (95.4 / 68.8) | 0.346 | 37.2 % | - |

Reading: the spread between two arms of the SAME layout (L0: 0.386 and 0.355) is about 8 %, larger than any layout effect: L1 averages 0.345 (-7 % against L0's 0.371) and L2 0.359 (-3 %), but neither stands out of the spread, and the tool's own share of a core does not move for L1 (40.7 % against 40.1 %); L2 lowers the tool's share by about 8 % (36-37 %) while core 0 runs at 89-95 % (the layout is close to its own limit). Nothing clears the 5 % bar with a margin, so **no placement change is adopted; the router keeps its defaults**. Threaded NAPI is **not supported** by the router's driver (`mtk_soc_eth`: writing /sys/class/net/eth1/threaded returns "Not supported"); the two "T" arms in the run were repeats of L1 and L2. The lane MTU check has no lever behind it: a datagram carries one WireGuard packet (1380-byte tunnel MTU + 32 + frame and lane headers = 1432 of 1450), so raising the lane MTU to 1472 would add nothing unless the WireGuard MTU were raised too (about +2 % payload per packet); the router's `ping` has no `-M do`, and the tool has no `-lane-mtu` flag or DF probe yet, so the 1472-byte path probe would need code (kept as a step 4 item with the handshake size probe of section 14).

Why the arms cannot resolve a layout effect under 10 % (reviewer, accepted): the retry rule (repeat the control until the line gives >= 150 Mbit down, at most three tries) ran out of tries in most layouts, because the 5G line swung between 13 and 220 Mbit down from one minute to the next; and two arms of the SAME layout differ by 8 % (L0: 0.386 and 0.355). A lever predicted under 10 % cannot be told from that noise in a 15 s arm, which is why none is adopted.

<!-- source: .agent/kb/UDPLANE.md -->
## 22. Router acceptance round with cap rule 4 (0.0.53, 2026-11-08 16:05)
Plain WG controls 8-stream down 376 / 378 / 368 Mbit (the round counts). Lane, cap OFF on both ends: 8-stream 257, 1-stream 126, duplex 123 down. Lane, cap rule 4 (default): 8-stream **373**, 1-stream 89 (plain median 87), duplex 186 down / 25 up; loaded p50 49.4 ms on D8 (plain ~50).
**Finding: router profile = cap ON.** An unpaced sender turns the line's queue into loss and inner-TCP backoff (257 vs 373). **Earlier failure (0.0.52, rule 2): the cap collapsed to the 5 Mbit floor (45 Mbit)**: a delay-based rule with an absolute threshold ratchets down on a path whose RTT moves by itself. Rule 4: delay cut needs q above max(5 ms, 2 x jitter) for 3 windows while cap-limited; floor = max(5 Mbit, 0.5 x best delivery rate); a cut that does not lower the delay mutes delay cuts for 5 s; growth bounded to 1.1 x best delivery rate. netns (tbf 450, 4 streams up, 60 s): rule 2 395 Mbit p50 30.8 / p95 40; rule 4 395 / 34.4 / 64.9; RTT wander 0-8 ms every 100 ms: rule 2 35 Mbit, rule 4 241 Mbit; per-packet netem jitter reorders datagrams and is a repair case (spurious loss), not a cap case (backlog: adapt the packet threshold on late arrivals, as RACK).

**Erratum (2026-11-10): the 373 Mbit of this round was plain WireGuard, not the lane.** The lane counters of that round were zero and WireGuard on the
far side had roamed to the router's direct path (the same defect that voided the router rounds of 2026-11-09). The valid lane reads on this router, with the
pre-flight and the direct path dropped (round 202, 0.0.58 and the 0.0.53 build side by side): 8 streams down 177-220 Mbit against plain 321-371, the
router 84-91 % busy in every arm (plain too), the lane at 0.41-0.47 % busy per Mbit against plain 0.24-0.26 (1.7-1.9x), udp2nlane itself 32-33 % of one
of two cores. The 0.0.53 build gives 197 Mbit in the same round, so there is no regression between 0.0.53 and 0.0.58: the ceiling of the lane on this
router is about 200-225 Mbit on 8 streams (CPU). No valid lane read of this router has reached 300 Mbit on 8 streams. The "cap OFF 257" of this round
is void with it.

**Why a cap on the router (round 202):** with the cap off the same lane carries 220 Mbit at loaded p50 121 ms / p95 181 ms; with the cap on 194 Mbit at p50 58 /
p95 97 ms (plain 44 / 59). The router is CPU-bound, so the cap gives up about 12 % of the rate and removes about 60 ms of queue. The cap is the latency control
of the router profile; its caps (sum 260-330 Mbit) sit above what the router can process, so they are not what limits the rate.
**Bar restated (maintainer via reviewer):** loaded p50 within 5 ms of the plain control in the neighbouring arms, p95 not more than 10 ms worse (the line's own queue puts plain at 50 ms on D8). Not captured: the server's q/jitter/threshold/bw_est (the saved trace was the client's); the next round touches /tmp/u2n-trace-cap on vps-a and copies the log.

<!-- source: .agent/kb/HOTPATH.md -->
## 7. R0 measured (2026-11-08 07:47, router_gate_r0.sh, 0.0.45, router profile, 15 s arms)
The tool has ONE busy thread (the single tokio worker); the main thread does nothing.
| arm | delivered Mbit | router busy | tool utime / stime (ticks over 13 s) | user share | tool |
|---|---|---|---|---|---|
| lane duplex (200 + 30 asked) | 47 down / 31 up (the line was poor in this minute) | 51.6 % | 139 / 241 | **37 %** | 29.2 % of a core |
| lane up-only 30 | 0 / 30 | 29.8 % | 89 / 146 | **38 %** | 18.1 % of a core |
Reading: about **62 % of the tool's time is kernel (sendmmsg/recvmmsg: skb allocation, UDP, copies)** and 38 % is user space. By the rule of section 0 (stime > 60 %) the 8 us target is **not reachable by restructuring alone**: with the 0.0.44 figures (16.2 us duplex, 27.9 us up-only), the user part is about 6.0 us (duplex) and 10.6 us (up-only); halving it saves about 3 us and 5 us: **about 13 us duplex and 22 us up-only**. Anything beyond that must cut the kernel part: fewer, larger syscalls (the gather and GSO/GRO already do this; a larger gather target on the lane side, 16 datagrams per message), or a different data path (eBPF/AF_XDP: tier 2; hardware: tier 3). Caveat: the line gave only 47 Mbit down in this minute; per-datagram user/kernel proportions are per packet and should hold, but the figures above are for the low-rate regime (batches of ~3).

## Rounds with no valid lane read (2026-11-09): the lane arms measured plain WireGuard
The router rounds 80 (0.0.55), 110 and the lean round of the evening (0.0.58) show lane arms whose numbers are plain WireGuard's: the server had no session (`sessions_in_map=0`), the router client reported `delivered=0`, `lane_share L0=- L1=-`. They are void; no valid router lane read exists since the lab server moved to a VPS. A zero-data diagnosis with the 0.0.59 development builds (client alone for 10 s against a clean server) shows the path is not the problem: both lanes dial and come up (`up on udp`), the server holds one session with two lanes up, the router's public address is seen on the lane port, no bad tag or cookie. Two causes fit the void rounds. (1) The server-side WireGuard peer's endpoint after the lane connection was the router's public address, not the loopback forward: unless an uplink packet arrives through the lane first, the downlink goes straight to the router and never touches the tool (the lane arm then reads as plain WireGuard). (2) The round script's server could fail to start silently (`-metrics 127.0.0.1:9101: Address already in use`) while an earlier server wrote the same log file, so the server log showed no session while the router connected elsewhere. Fixes in the lab script: direct WireGuard on the plain port is dropped on the server for the lane arms, the server's metrics port moved, and a pre-flight demands a lane up on the server and frames delivered on the router before any data is sent. Client side: the client now logs every lane state change (0.0.59), so a lane that cannot connect says why.

## 23. Round 202: 8-stream download, the discriminating round (2026-11-10, pre-flight passed, direct path dropped, key fingerprints matched)
Router 2 cores, 8 streams down, one cell per arm, plain controls before and after. Server-side switches (the sender of a download is the far server).
| arm | Mbit | p50 / p95 ms | whole-router busy median | udp2nlane (% of one core) | spurious share of retransmits |
|---|---|---|---|---|---|
| plain 1 | 371 | 44.4 / 59.2 | 90 % | - | - |
| 0.0.58, `-lane-gso 0` | 194 | 58.2 / 96.9 | 86 % | 32 | 23 % of 17,988 |
| 0.0.58, `-lane-cap 0` | 220 | 121.5 / 180.6 | 91 % | 33 | 34 % of 111,604 |
| 0.0.58, `-lane-tail-repair 0` | 177 | 52.2 / 127.4 | 84 % | 33 | 70 % of 220 |
| 0.0.53 build | 197 | 62.8 / 154.2 | 86 % | 32 | 0 % of 859 |
| plain 2 | 321 | 40.3 / 54.2 | 84 % | - | - |
Reading: the 0.0.53 build equals the 0.0.58 arms (no regression); the router is CPU-bound in every arm; the cap keeps the latency (cap off: p50 121 ms at 220 Mbit);
the caps in force sit above the delivered rate (sum 263-330 Mbit); floors of 23-25 ms against an idle ack RTT of 26-28 ms and a full-size ping of 30 ms.
The tail repair makes spurious retransmits on this path (23-34 % of 18k-112k): CPU and bucket burnt on a saturated router (a reorder-aware threshold is a 0.0.59 flag).

## 24. Round 236: full router round on 0.0.59 (2026-11-11 08:58, job 236, tag build, 2 cores, far server)
Alternating 15 s cells, plain (P) then lanes (L): P1 L1 P2 L2 P3 L3; L3 ran `-lane-reorder-adapt 1`. D8 = 8 streams down, D1 = 1 stream down, DUP = 200 down + 30 up asked. The server is the sender of a download; the lane path was evidenced by sender counters (the per-cell path check had a lab bug, fixed afterwards).
| cell | plain Mbit | plain p50 / p95 ms | lanes Mbit | lanes p50 / p95 ms | lanes / plain | router busy (plain / lanes) | lane Recv-Q peak | socket drops | tool % of one core |
|---|---|---|---|---|---|---|---|---|---|
| D8 round 1 | 375 | 46.7 / 60.2 | 196 | 70.7 / 147.1 | 0.52 | 89 / 84 | 1.75 MB | 0 | 31 |
| D8 round 2 | 335 | 45.3 / 58.0 | 216 | 73.1 / 114.2 | 0.64 | 80 / 89 | 2.0 MB | 0 | 32 |
| D8 round 3 (adapt) | 336 | 49.8 / 128.9 | 230 | 94.8 / 169.9 | 0.68 | 85 / 92 | 4.5 MB | 148 | 33 |
| D1 | 130 / 67 / 49 | 34.1 / 31.1 / 30.6 | 122 / 219 / 189 | 51.5 / 45.7 / 48.3 (p95 79 / 61 / 71) | not comparable | - | 0.25 MB (round 1) | 0 | 29 |
| DUP | 41 down, 12 up / 144, 12 / 111, 7 | 36.7 / 37.0 / 36.1 | 7 down, 14 up / 177, 9 / 171, 11 | 264.9 / 59.9 / 61.5 (p95 536 / 115 / 95) | - | 30 / - | 0.06 MB | 0 | 16 |
Lanes at 0.52-0.68 of plain on 8 streams, p50 +24 to +45 ms: DEGRADED under v2.1, the ceiling of 0.0.58. Server intake (D8): sojourn above 20 ms in 19.9 / 12.1 / 26.6 % of samples, CoDel drops 27 / 17 / 17, cap cuts (delay) 58 / 19 / 9 and (loss) 8 / 30 / 47, grows 250 / 185 / 196.
D1 is not comparable: plain fell from 130 to 67 to 49 Mbit during the round while the line moved. DUP round 1 collapsed (lanes 7 Mbit, p50 265): the raw line beside it showed delay waves of 40 to 500 ms with 1 probe lost of 142; the lane counters show no re-dial and no park (redials 0, parked 0), 79 cap cuts for delay on the client; plain carried only 41 down / 12 up in its slot, so it did not fill the line's buffer.
Retransmits per rule (server, D8): pto 17 / 24 / 36 against slid 4,944 / 12,192 / 19,494 of 12,262 / 21,555 / 30,437 retransmitted frames. The slid-out-of-window rule accounts for 40 / 57 / 64 % of the retransmitted frames (the third is the reorder-adapt cell); the rest comes from the probe rule (one probe judges up to 512 stored datagrams, so 17-36 probes can carry thousands) and the packet and time thresholds, which these counters do not separate. Spurious counted 5,792 / 7,416 / 8,568 (a lower bound, as in section 23). So the C1 split of `.agent/release/spurious-plan.md` is partly answered: the slid-out-of-window rule is a large share, not all of it.
Source files (lab repo, not in this repo): round `router-accept-20261111-0858`, cell DUP evidence `...-L1-DUP-evidence.txt`.
