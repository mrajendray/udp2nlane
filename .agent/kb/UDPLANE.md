# udp2nlane UDP lane: design (APPROVED 2026-11-07 with the decisions in section 14; code after ws/wss)

Order set by the maintainer: ws/wss listeners first, then the UDP lane, before any P1 work. Reason: site-b's 5G allows UDP, limits per flow (231 Mbit one stream against 513 with eight) and the router cannot afford TCP lanes
(measured: the TCP carrier costs ~0.60 router-busy-% per Mbit against 0.25-0.38 for plain WireGuard; ceiling ~140 Mbit down with TCP lanes, ~350 plain).
Acceptance numbers: **<= 1.3x plain WireGuard per Mbit at 200 Mbit on the router (A53)**, loaded latency near the raw ping, and the same fault tests as the TCP lanes.

## 1. What a UDP lane is for, and what it must do
Plain WireGuard over UDP gives the inner TCP every loss of the line (the original problem: a 0.3-5% lossy uplink collapses a single CUBIC stream). A TCP lane hides the loss from the inner TCP by retransmitting inside the lane. A UDP lane has to do the
same **without kernel TCP**: carry session frames over UDP datagrams, repair loss itself, pace itself, and plug into the scheduler beside the TCP lanes. Per-flow limits and kernel TCP CPU are what it avoids; N lanes with N source ports are N flows.
Everything above the lane stays: frames (`len | seq | [chan] | payload`), the U2N4 identity handshake, reorder by the **session** sequence number, the intake queue (CoDel), the bucket, lossless replay semantics, metrics.

## 2. Framing and sequencing on a UDP lane
One UDP datagram = **lane header + frames**.
```
byte 0      flags (version 2 bits, has-ack, has-frames, handshake, keepalive, migrate-probe)
bytes 1-8   lane token (64 random bits, chosen by the server in the handshake): identifies the lane, survives a change of the client's address
bytes 9-12  packet number pn (u32, per lane and direction, +1 per datagram, a retransmission gets a NEW pn)
bytes 13-20 header tag (SipHash-2-4 of bytes 0-12 and the ack block, key from the handshake): 8 bytes
[ack block] largest pn seen, ack delay (us), up to 8 ranges (first range length, then gap/length pairs)
[frames]    one or more session frames back to back, until the datagram is full (<= lane MTU)
```
- **Separate pn space from the session seq**: a frame that is sent again keeps its session `seq` and rides in a new datagram with a new `pn`, so loss detection and RTT samples are never ambiguous (the QUIC lesson) and the receiver's reorder buffer needs no change.
- Small frames are **coalesced** into one datagram when several are queued (fast-path frames, ACK-sized WireGuard packets); a 1,400-byte WireGuard packet is one frame in one datagram.
- Authentication of the datagram is **header-only** (the 8-byte tag): it stops off-path forging of the token, of acks and of the migration probe; the payload is already protected and authenticated by WireGuard, so hashing it would only cost CPU (a payload tag would add ~1.5 us per 1,440 B on an A53).
  The tag key comes from an ephemeral X25519 exchange inside the lane handshake (one new dependency, `x25519-dalek`; the handshake is still signed with the Ed25519 identities, so who may open a lane is unchanged). No encryption.
- Handshake (once per lane, retransmitted by a simple timer): the U2N4 messages (challenge, signed answer with the identity, epoch) in handshake datagrams plus the two X25519 public values; the server answers with the lane token. Lane count `n` and index as today; session id as today.

## 3. Loss repair
Loss detection and recovery follow **RFC 9002** (QUIC), without its crypto and streams:
- **Packet threshold** 3 and **time threshold** 9/8 x max(srtt, latest rtt) mark a datagram lost; the frames in it are put at the front of the send queue and leave in a new datagram, **on the best lane, not necessarily the same one** (the session seq makes that free): a lossy or stalled lane does not hold its own repairs hostage.
- **Probe timeout (tail loss)**: srtt + 4 rttvar + max ack delay; the probe re-sends the oldest unacked frames (no new data needed to trigger a repair).
- **Acks**: after every 2 ack-eliciting datagrams or 2 ms, immediately on a gap (a hole in pn); delayed acks cut the reverse-direction pps on a 40 Mbit uplink.
- **A full RTT is the price of a repair** (same as a TCP lane). Where it can be avoided: (a) **optional FEC**: one XOR parity datagram per K data datagrams (K = 8..16) repairs ONE loss per group with no RTT; adaptive: on when the measured loss of the lane exceeds 0.2%, off when it is below 0.05% for 30 s; costs 1/K bandwidth. The earlier parity experiment (v0.0.6, per-frame XOR across lanes) was rejected for lane STALLS, which no FEC repairs; it is meant here only for random single losses. (b) the existing **hedged copies** of small frames on two lanes; (c) the early-repair path above (retransmission via another lane, not after a PTO of the same lane); (d) the reorder buffer already waits 500 ms, so a repair that arrives inside that never reaches WireGuard as a gap.
- **Lane death**: three PTOs with no ack at all (default ~1.5-3 s); everything unacked is requeued to the other lanes (the unacked list IS the lossless ring), the lane re-dials from a new source port.

## 4. Congestion control of the lane itself
There is no kernel TCP under it, so something must keep one lane from filling a queue. Proposal, in two steps:
1. **v1: bucket + delay rule.** The session bucket (`-rate-total`) already caps the total at the line's usable rate; each lane gets a **pacing share** (weighted by its measured delivery rate, evenly at the start) and an **in-flight cap of share x (srtt + 2 rttvar)**. A lane whose queueing delay (srtt - min_rtt) stays above 15 ms for two RTTs cuts its share by 10% (the delay signal is clean on UDP: per-datagram timestamps through the pn/ack path, not the lumpy retransmission share that defeated the loss-based rate law); heavy loss (> 10% over 1 s) cuts by 15%. No loss-triggered halving otherwise: on a 0.5% lossy line a loss-based CC (NewReno/CUBIC) would repeat the original problem inside the lane.
2. **later, if measurement asks: a BBR-lite** (delivery-rate max filter, min-RTT with a coordinated ProbeRTT: with the session in charge the lanes can take turns, the "lane rest" idea without kernel timers).
All user-space pacing uses a coarse timer wheel (1 ms) and sendmmsg batches; it must not cost more CPU than it saves.

## 5. Keeping the bucket, the intake queue and the reorder behaviour
Unchanged by construction: the bucket is taken before a frame is queued to a lane, CoDel works on the intake queue, the reorder buffer keys on the session seq. What the UDP lane provides to the scheduler instead of `tcp_info`: srtt, min_rtt, delivery rate (acked bytes per time), loss share, queue depth, resting = false. The scheduler's `pick()` score = queue depth normalised by lane capacity + the weak-lane penalty (the same `-lane-weight` estimator on the lane's retransmitted share); `-queue-ms`/`-lowat-ms` size from the delivery rate as for TCP lanes. **Re-dial by a new source port stays meaningful**: the canary data (raw UDP flows keeping a fixed loss per source port for their whole life) shows the per-5-tuple effect exists for UDP too, so a weak UDP lane is re-bound to another local port by the same rule. Lane rest is not needed (no kernel BBR timer).
The metrics keep their names; new: `udp2nlane_lane_transport{lane,transport="udp"}`, repairs sent, FEC recoveries, PTOs, migrations.

## 6. Path MTU and the WireGuard MTU
Lane datagram <= **1450 bytes** by default (`-lane-mtu`), DF set: 1500 - 20 (IPv4) - 8 (UDP) = 1472 leaves room for the lane header (21) + ack block (~12-30) + frame header (7) around a WireGuard packet of 1,412 bytes (inner MTU 1380 + 32); on IPv6 (1452) it still fits. No fragmentation, no PMTU search in v1: the WireGuard MTU stays 1380 (documented), the lane refuses a frame that does not fit and counts it (`oversize`). If a path with a smaller MTU shows up (PPPoE 1492, mobile 1400): `-lane-mtu` plus an ICMP "frag needed" handler lowering the lane MTU; padded probe packets are step 2.

## 7. NAT keepalive and roaming of the lane's own 5-tuple
- Server: one UDP port (`-listen-udp`); lanes are identified by the **lane token**, not by the source address. Client: one socket per lane (own source port = own flow).
- **Keepalive**: an ack-eliciting empty datagram every **15 s** on an idle lane (UDP NAT mappings last 30-120 s; mobile 30 s); the WebSocket-ping logic of the transports is the TCP counterpart.
- **Migration** (the client's address or port changes: 5G handover, NAT rebind): the server accepts a datagram with a valid token and header tag from a NEW source, keeps sending to the OLD one until the new address is **validated** (a migrate-probe/answer exchange with a nonce, like QUIC PATH_CHALLENGE), then switches. Without the tag a spoofer could redirect a lane: that is why the header tag exists.
- The client side switches immediately when its own socket's route changes (it only ever sends to the server's fixed address).

## 8. CPU budget against the site-b acceptance (<= 1.3x plain WireGuard per Mbit at 200 Mbit)
Plain WireGuard on the router: 0.25-0.38 busy-% per Mbit; TCP lanes 0.60 (kernel TCP receive + read + loopback sendmmsg + WireGuard). A UDP lane removes the TCP stack and the extra loopback copy but adds user-space per-packet work: pn bookkeeping, ack ranges, timers, one more copy into the frame buffer.
Estimate: 1.2-1.5x of plain per Mbit. To land under 1.3: **`recvmmsg` with `UDP_GRO`** (receive coalescing), **`sendmmsg` with `UDP_SEGMENT`** (the GSO code is already behind `-udp-gso` toward WireGuard; the same code serves the lane socket), pooled buffers (no allocation per packet), ack processing per batch, 1 ms timer wheel, one worker (`-threads 1`, now the default). Acceptance is measured on the router with the fixed-rate CPU test the site-b session used; if the number misses, the first levers are bigger batches and fewer, larger acks.

## 9. UDP and TCP lanes in one session
One session mixes lanes: client `-connect HOST:PORT -lanes 2` (TCP) and `-connect-udp HOST:PORT -lanes-udp 6` (UDP); the server listens on both. Scheduler weights: bulk goes to the lane with the lowest (queue depth / capacity); with equal health **UDP lanes are preferred** (less CPU, no head-of-line blocking behind a TCP retransmission); TCP lanes are the ballast and the fallback. Fast-path small frames hedge across one UDP and one TCP lane when both exist (path diversity). The reorder buffer, bucket and intake do not care which lane a frame used.

## 10. When the carrier caps or blocks UDP
- **Blocked**: the lane handshake gets no answer (3 attempts in 6 s) -> the lane is marked `udp_blocked`, the session keeps running on its TCP lanes (hence at least one TCP lane is always configured; a session with only UDP lanes and a blocked path is down and says so). Retry with the same backoff as the transports (60 s, then 2, 4, 8, 10 min; one lane probes).
- **Shaped / capped**: a lane that delivers < 10% of the session average while losing > 30% for 10 s (QoS policing of "unknown UDP") is demoted to probing and its share goes to the others; if every UDP lane is demoted the session is effectively TCP-only and the metrics say `udp_degraded`.
- Per-flow caps (the 5G's 231 vs 513): more UDP lanes (default 8 on a router) are more 5-tuples; `-lanes-udp` is tunable and the lane-level metrics show whether the cap moves with the lane count.

## 11. QUIC through `quinn` instead of a hand-rolled lane?
**No, for the data lanes; yes as the source of the algorithms.**
- QUIC gives loss recovery (RFC 9002), pacing, migration, PMTUD and TLS 1.3 in a mature crate. But (1) it **encrypts every packet** (AEAD, ~20% of an A53 core at 400 Mbit on top of WireGuard's own, against a budget of 1.3x plain), and the maintainer's design has no data-plane crypto; (2) its **unreliable datagram extension (RFC 9221) has no repair**, so repair would mean QUIC streams: in-order per stream, i.e. TCP-like head-of-line blocking per lane, which is what we are trying to leave; (3) quinn's per-packet CPU (~10 us class) and the +2-3 MB binary on a 1.3 MB static router build; (4) its congestion controllers (NewReno/CUBIC, BBR experimental) are loss-driven or kernel-bypass BBR that would fight our bucket; (5) our frames already carry sequence numbers and the reorder buffer, so most of what QUIC streams give is duplicated.
- What we take from it: the pn/ack-range model, the RFC 9002 loss detection and PTO, the migration challenge, the anti-amplification idea (a server answers an unvalidated source with at most 3x what it received).
- A **one-day spike** can still settle it with numbers: quinn (datagram + stream modes) between the router and vps-a at 200 Mbit, CPU per Mbit against plain WireGuard. Proposed only if the hand-rolled lane misses the 1.3x target.

## 12. Implementation and tests (own 0.0.N steps, flags off by default, netns first)
1. Lane abstraction (shared with the transports work): `LaneIo` for stream lanes and datagram lanes; UDP socket(s) with `recvmmsg`/GRO and `sendmmsg`/GSO.
2. Datagram lane without repair (pn, acks, RTT, handshake, keepalive, migration): netns with delay and 0 loss; goodput and CPU against plain WireGuard.
3. Repair: loss detection, PTO, retransmission across lanes; netns with 0.3%, 3% and bursty loss, reorder, 10-50 ms delay; the inner CUBIC stream must keep >= 90% of the lossless goodput at 1% loss (the TCP lanes' result is the reference).
4. Congestion rule + scheduler weights + coexistence with TCP lanes; the weak-lane/re-dial behaviour on UDP lanes (3% loss on one lane's source port).
5. FEC (adaptive). 6. Blocked/shaped UDP fallback (iptables DROP / tc policer). 7. **faults.sh over UDP lanes**: hard lane kill, black hole, server restart, client restart, sequence wrap, identities, relay, metrics: all of them.
8. Router acceptance (fixed-rate CPU test, <= 1.3x plain at 200 Mbit) and the real-5G measurement with the router session.

## 13. Open points for the review
1. Header-only tag (proposed) versus a tag over the whole datagram (no CPU saving argument holds only if WireGuard's payload protection is trusted for integrity; it is).
2. X25519 in the lane handshake (one dependency) versus a pre-shared MAC key derived from the long-term identities (static DH of the two Ed25519 keys converted to X25519: no extra round, no forward secrecy of the tag key; I propose the ephemeral exchange).
3. Lane MTU default 1450 and no PMTUD in v1.
4. Whether the first version should repair at the **session** level (one end-to-end ack/NACK across all lanes keyed on the session seq, simpler, no per-lane pn space) instead of per lane (proposed: per-lane pn spaces give per-lane RTT, loss share and congestion state, which the scheduler, re-dial and the delay rule all need).
5. Default UDP lane count on a router (8 proposed) and whether a session may be UDP-only on a network known to allow UDP.

## 14. Review decisions (2026-11-07) - these replace the proposals above where they differ
Open points: (1) header-only tag: yes (WireGuard authenticates the payload; the tag protects the token, the acks and the migration probe). (2) ephemeral X25519 in the handshake: yes (a key derived from the transcript alone is computable by anyone who saw it). (3) lane MTU 1450, no PMTUD in v1, **plus**: at lane start send the handshake twice, padded to 1450 and to 1350, and keep the largest size that was answered (mobile paths at 1400-1428 are common; a lane that silently cannot pass full datagrams would look like 100% loss). (4) per-lane pn spaces and per-lane repair, as proposed (per-lane RTT, loss and state are what re-dial, weights and rest need). (5) default **8 UDP lanes on a router, 4 elsewhere**; a UDP-only session only when configured explicitly (`-lanes 0`), the default keeps one TCP lane.
Additions:
- **a) FEC bytes count against the session bucket** (they are sent below it; at 95% of the line a 6-12% parity overhead would push into loss). FEC stays off until step 5 has proven it on a lossy netns; it repairs ONE loss per group on ONE lane (the v0.0.6 lesson), nothing more.
- **b) The delay rule is blind to a policer that drops without queueing**: each UDP lane's loss share feeds the same weight / re-dial rules as the TCP lanes, so a policed or capped lane loses share before it hurts (the loss side of the rule, without halving).
- **c) Public UDP port hygiene**: no Ed25519 verification on an unauthenticated first packet. The first datagram from a new source gets a **stateless cookie** (HMAC of address, port and a rotating server secret); signatures are verified only when the cookie comes back; an unvalidated source is never answered with more than 3x what it sent. Otherwise scanning the port becomes a CPU attack on the relay.
- **d) Ack frequency is adaptive**: every 2 datagrams at a low rate, every 8-16 at a high rate, at once on a gap, capped at about 2,000 acks/s per lane (40k pps with "every 2 or 2 ms" would be 20k acks/s; on a 40 Mbit uplink the ack stream of a 400 Mbit download is the budget).
- **e) Pacing burst**: the 1 ms tick gives bursts of ~11 datagrams per lane at 125 Mbit; fine on fibre, to be watched in the 5G test (burst loss shows up there first).
- **f) Gate at step 2**: measure CPU per Mbit on the router with the datagram lane WITHOUT repair; if that alone is above 1.3x plain WireGuard, STOP and run the quinn spike before any repair code is written.
- **g) Test 3 adds**: full-size latency under load not worse than the TCP lanes on the same netns, next to the 90% goodput rule.

## 15. Where the UDP lane cannot help (measured 2026-11-07)
**The site-a -> site-c upload cannot use a UDP lane**: the baseline shows UDP toward the site-c VM policed to about 60 Mbit (56-89% loss at 133-532 Mbit offered, the delivered rate stays 58-61 Mbit), while TCP gets 530. On that line every lane loses 0.5-1.5% in the upload direction (a loss floor, not a weak connection), the median reorder hold is the price of per-lane repair at one RTT (22 ms), and the full-size p50 under upload load is 36-60 ms (idle 22): **the maintainer's 25-30 ms will not be met on the site-c upload**, and the docs say so with the numbers (UDP2NLANE.md section 8b). The only levers there are the TCP lanes' repair time (RACK and tail-loss probes already) and fewer stalls. The site-c -> site-a direction passes UDP cleanly (0.02-0.05% loss to 518 Mbit), so a mixed session (UDP lanes for the download, TCP lanes for the upload) is possible on that line, which is what the per-direction lane sets of section 9 should allow: lane kinds are per direction as far as the scheduler goes (each end schedules its own sends).

## 16. Steps 1 and 2 as they will be built (plan, 2026-11-07, before the code)
**Step 1 (v0.0.36, done): what the CPU gate needs from the tool itself.** `udp2nlane_process_cpu_seconds_total{mode}` (this process, from /proc/self/stat; softirq work charged to it included), `udp2nlane_wg_in_total` (datagrams taken from the local WireGuard socket) next to `udp2nlane_delivered_total` (datagrams handed to it): per-packet CPU on any host, the router included, is (delta CPU) / (delta wg_in + delta delivered) from two scrapes. Loopback check: client 9.9, server 11.8 us/packet at 20 kpps x 1380 B.
Lessons for the gate runs: (1) all three soaks paused (`/tmp/soak.pause`) and the lab lock held, otherwise their network work is charged to the tool (W1 vs W2: 2x on site-a); (2) compare only inside one session; (3) plain WireGuard is the control, measured as the busy-% of the same host under the same fixed-rate load (the site-b session's fixed-rate CPU test), not as a tool.
**Step 2 (datagram lane without repair), shape of the code.** The session already talks to a lane through `Lane` (frame queues, `alive`, counters) and two tasks (`reader`, `writer`). A UDP lane is a third kind of task pair over the same `Lane`: the writer takes frames from the lane queues exactly as today and packs them into datagrams (lane header + frames, up to the lane MTU), the reader parses the frames of a datagram with the same in-place frame loop as the stream reader (that loop is lifted into `consume_frames(buf) -> used` shared by both). New: the lane header and pn counters, the stateless cookie and the handshake over UDP (U2N4 messages inside handshake datagrams), the keepalive timer, `-listen-udp` / `-connect-udp` / `-lanes-udp`, `udp2nlane_lane_transport{transport="udp"}`. No repair, no congestion rule: a lost datagram is a lost frame, the session reorder buffer skips it after the wait, exactly like plain WireGuard over a lossy line. That is the measurement of step 2 (gate f): its CPU per packet against plain WireGuard on the router, at 200 Mbit. If it is above 1.3x, stop and run the quinn spike before step 3.
