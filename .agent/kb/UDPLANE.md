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

## 17. Step 2 as built (v0.0.37, 2026-11-07): datagram lane without repair
Flags: server `-listen-udp ADDR`, client `-connect-udp HOST:PORT` (every lane of the session is a UDP lane for now; mixing with TCP lanes is a later step), `-lane-gso 1` (runs of equal-size datagrams go out as one UDP_SEGMENT message; off by default). IPv4 lanes only in this step. Source: `src/ulane.rs`; the handshake and frame code it shares were lifted out of the stream path (`auth_session`, `server_ack`, `client_auth_msg`, `client_check_ack`, `consume_frames`).
Wire (no header tag yet): `type(1) | token(8) | pn(4) | flags(1) | [ack block 16] | frames`. Types: HELLO (client, 40 bytes minimum), CHAL (server: magic + 32-byte challenge, remembered per source address for 10 s), AUTH (the 122-byte signed U2N4 message), ACCEPT (lane token + the 73-byte signed answer), DATA, RESET (the server got data for a token it does not know, e.g. after a restart: the client re-dials at once; unauthenticated until the tag exists). HELLO and AUTH are retransmitted every second by the client; a repeated AUTH gets the stored ACCEPT again.
Ack block: largest pn, ack delay (us), a 64-bit window (bit k = pn largest-k received). Sent piggybacked, or alone after 8 ack-eliciting datagrams or 5 ms. The sender takes an RTT sample from the largest newly acknowledged pn and judges every datagram 3 or more behind the largest: in the window = acked, missing = lost (`udp2nlane_lane_udp_acked_total`, `_lost_total`, `_srtt_seconds`; nothing is repaired). Keepalive: an ack-eliciting empty datagram after 15 s idle. Death of a lane: ack-eliciting datagrams out and no ack for 2 s, or nothing received for 20 s; then the usual requeue and a re-dial from a new source port.
Hot path: the writer gathers up to 32 queued datagrams (each up to 1450 bytes, several frames if they fit) into one buffer and sends them with one `sendmmsg`; both ends receive with `recvmmsg`; the server keeps the lane of the last datagram so a batch from one lane skips the table lock.
Results (loopback, 4 lanes, 20 kpps x 1380 B = about 200 Mbit, all three soaks paused, tool CPU per packet from the tool's own metrics, client / server, three rounds each): TCP lanes 3.25/4.19, 2.87/3.94, 2.81/3.88 us; UDP lane 4.44/4.75, 4.69/4.69, 4.38/4.62 us (about 1.5x the TCP lane at the client, 1.2x at the server); UDP lane with `-lane-gso 1` 3.62/4.56, 3.44/4.75, 3.50/4.62 us. First version without batching and recvmmsg: 12.4-13.4 us (a syscall per datagram). With the soaks running the same arms read 1.5-2x higher (W1 vs W2 again): never compare across that. This is not the gate: the gate (<= 1.3x plain WireGuard per Mbit at 200 Mbit) is measured on the router against plain WireGuard's busy-%, which loopback cannot say.
Tests: `tests/netns/udp_test.sh` (120,000/120,000, p50 1.7 ms, 0 out of order); `faults.sh` with `FAULT_TRANSPORT=udp` (the plain -listen / -connect flags speak UDP through `U2N_TEST_UDP`): tests 4-9 pass; tests 1 and 2 pass trivially (their kill and black-hole mechanisms are TCP-specific and need UDP versions in step 7); test 3 (server restart) delivers 96% (the restart downtime is lost, there is no repair), so its bar is 95% for UDP lanes. Lesson: test binaries must be named `udp2nlane-0.0.N` or the scripts' cleanup patterns miss them and leak servers.
Not in this step: repair, FEC, congestion rule, header tag and ephemeral X25519, cookie, migration, MTU probing, IPv6, GRO, mixing with TCP lanes.

Addendum (v0.0.38): `-lane-gso 1` falls back for good to plain `sendmmsg` when the kernel or socket answers EIO, EOPNOTSUPP, EINVAL or ENOPROTOOPT to a UDP_SEGMENT send (the same datagrams are retried without it), so the flag is safe on a router kernel without UDP_SEGMENT. `tests/netns/cpu_gate.sh` is the whole-host gate rehearsal (load alone, plain WireGuard, UDP lane, UDP lane + GSO, TCP lanes; core-seconds printed for every arm; a ratio is stated only when plain WireGuard minus the load alone is at least 10 core-seconds over the window, otherwise "too quiet to read"; on the router the ratio is the number).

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

### 18b. GRO round (v0.0.39, 2026-11-07 23:34): UDP_GRO coalesces on the router but saves under 8 % of the tool's CPU

v0.0.39 adds `-lane-gro 0|1` (default 1): UDP_GRO on the lane sockets (client and server), recvmmsg with the UDP_GRO cmsg, the datagrams of a coalesced message are slices of the receive buffer (no copy), and counters `udp2nlane_udp_recvmmsg_calls_total`, `_recv_messages_total`, `_recv_datagrams_total`, `_sendmmsg_calls_total`, `_send_messages_total`, `_send_datagrams_total`. Not enabled on the WireGuard-side socket (loopback does not coalesce). x86 netns (veth, with and without netem, veth NAPI toggled off/on, 200-900 Mbit): 1.0 datagram per message in every arm, tool CPU 5-6 us per datagram with and without GRO: the veth path cannot show it. Router run (site-b, 200 down / 30 up, 15 s each, `lab/router/router_gate3.sh`, same minutes, plain WireGuard first and last):

| arm | down Mbit | router busy % | busy %/Mbit | tool share of one core | usr / sys / sirq % | rx messages per recvmmsg call | datagrams per message | tool CPU per datagram (rx+tx) |
|---|---|---|---|---|---|---|---|---|
| A plain WG | 50 | 24.8 | 0.50 | - | 2.7 / 15.9 / 6.2 | - | - | - |
| B, gro 0, 4 lanes | 153 | 84.4 | 0.55 | 56.6 | 7.6 / 53.6 / 23.2 | 13.06 | 1.000 | 29.6 us |
| B', gro 1, 4 lanes | 159 | 84.4 | 0.53 | 56.2 | 7.8 / 54.3 / 22.3 | 5.85 | 1.886 | 28.0 us |
| gro 1, 2 lanes | 154 | 82.6 | 0.53 | 54.7 | 7.8 / 52.6 / 22.2 | 6.11 | 2.026 | 27.1 us |
| A plain WG | 53 | 20.9 | 0.40 | - | 2.6 / 13.2 / 5.1 | - | - | - |

Reading: (1) GRO works on the router (1.9-2.0 datagrams per message, recvmmsg calls and messages per call fall) but the tool's CPU per datagram only goes from 29.6 to 28.0 us (-5 %), 27.1 us with 2 lanes (-8 %), and the host busy % per Mbit does not move (0.55 -> 0.53): the cost is not in the syscall count. sys stays at 52-54 % against 27 % for plain WireGuard at 200 Mbit, so the kernel part (UDP receive of the lane, loopback send into WireGuard, loopback receive, WireGuard decrypt) dominates, as in section 18. (2) 2 lanes cost the same per Mbit as 4 (0.53), and lose a little more (977 vs 507 datagrams per run). (3) Plain WireGuard delivered only 50-53 Mbit down in both control arms (one TCP flow through one WireGuard flow on a line that caps a flow), so its %/Mbit here (0.40-0.50) is inflated by fixed costs; the valid control remains 0.18-0.22 %/Mbit at 137-200 Mbit from the first run. The lane delivers 3x the goodput of plain WireGuard in the same minutes (153-159 vs 50-53), which is what it is for. Ratio to plain WireGuard stays about 2.4x (0.53-0.55 vs 0.22). The per-frame Vec in consume_frames/on_data (a malloc per frame on the A53) is the next item.

### 18c. What the router numbers mean for site-b (reviewer reading, 2026-11-07 23:50)

In the same minutes the UDP lanes delivered 153-159 Mbit down where plain WireGuard delivered 50-53 (both control arms of the GRO round; 137 and 200 Mbit earlier in the evening, when the line allowed a single flow more). On this 5G link the per-flow cap and the bad hash slots hit a single WireGuard flow as hard as they hit the per-flow TCP lanes, so even with the user-space CPU ceiling near 185 Mbit on the MT7981B (busy 0.53-0.55 %/Mbit against 0.22 for plain WireGuard) the lane can beat plain WireGuard for a good part of the day, and the TCP lanes (0.7 %/Mbit, about 140 Mbit) for all of it. The CPU gate (<= 1.3x) is failed at about 2.4x; the maintainer decides between accepting the ceiling, a stronger router, and an in-kernel data path after v0.1. 2 lanes cost the same per Mbit as 4 on the router (0.53) and are the router default in the plan for 0.0.40; the 5G path caps one flow near 230 Mbit, so 2 lanes is the count site-b would ship with.

Plan 0.0.40 (one build, one router run on a new day): (a) no per-frame Vec in consume_frames/on_data; (b) an arm with `-udp-gso 1` (GSO super-packets into the loopback WireGuard socket: negative on x86 where user time dominates, but on the A53 the loopback traversal is the block); (c) 2 lanes. Arms: A | B gro 1 | B gro 1 udp-gso 1 | B gro 1 udp-gso 1 lanes 2 | A. Expectation: about 2.0x together, the user-space floor on this SoC. Then step 3 (repair) on x86 netns as designed.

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

### 18e. Upload batching levers on x86 (2026-11-08 05:10, netns, 30 Mbit, 2 lanes, 40 s, one arm each; indicative)

| setting | datagrams per sendmmsg call | tool ticks (client+server) | loaded ping p50 |
|---|---|---|---|
| off | 1.41 | ~203 | 20.2 ms |
| `-lane-gather-us 500` | 1.93 | 137 | 20.8 ms |
| `-lane-gather-us 1000` | 3.19 | 120 | 21.8 ms |
| `-lane-gather-us 2000` | 4.58 | 159 | 22.7 ms |
| thin-lane rule (first lane while below 4000 frames/s) alone | 1.42 | ~122 | 20.2 ms |
| thin-lane rule + gather 1000 | 3.04 | ~122 | 21.8 ms |

The gather (0.0.42, `-lane-gather-us`, default off, only on flowing thin traffic) is the lever. The thin-lane weight rule adds nothing (alone: no batching because the writer drains each frame as it arrives; with the gather: 3.04 vs 3.19, under 5 %): lever closed, code not kept. To be confirmed on the router in the 06:00 slot (arms U30/U100/duplex with `-lane-gather-us 1000`). If it pays there it becomes adaptive before it becomes a default (gather = min(1000 us, 7 / measured pps of the lane)).

### 18f. Router measure with an idle baseline, 0.0.42 on site-b (2026-11-08 06:04, router_gate4.sh)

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

## 18g. Maintainer decision on the CPU gate (2026-11-08)

The gate of section 14 f (router CPU <= 1.3x plain WireGuard) is **released after the tier 1 hot-path rewrite is measured on the router**: whatever that gives is accepted, together with the current router hardware. The measured state before the rewrite (18d-18f): lane 0.33-0.35 net %/Mbit in duplex against plain WireGuard 0.13-0.19 net (about 2x; 1.75-2.5 depending on the control), ceiling about 240-250 Mbit duplex. Consequences for the queue: (1) repair (c), tag, faults over UDP, the added loss tests, 8 streams; (2) the router gate (d) after repair stays as the measurement with the plain-WG controls (duplex and up-only, taken when the line delivers >= 150 Mbit down) but no longer blocks step 4; (3) then the hot-path rewrite series (dedicated I/O thread, blocking recvmmsg/sendmmsg, no async runtime and no mutex on the per-datagram path, per-batch metrics, bitmap ack bookkeeping; target 21 -> ~10 us per datagram on the A53); its router run also carries the core placement (taskset, irq/RPS affinity, threaded NAPI) and the lane MTU check, so those need no slot of their own; after that run the gate is closed whatever the number; (4) step 4 (congestion rule, weights, mixing with TCP lanes, UDP re-dial), steps 5-7, the router acceptance round with the site-b session. Tier 2 (eBPF in-kernel data path) is on the v0.1 improvement list (UDP2NLANE.md section 5b), tier 3 is hardware (maintainer's decision).

## 19. Loss repair as built (step 3, v0.0.44, 2026-11-08)

Design and review decisions: .agent/kb/REPAIR.md. Per UDP lane connection: (a) an **inflight store** (frames of sent datagrams, moved without copy, filled before the sendmmsg, capped at 4096 datagrams); (b) **loss judging** on every ack: packet threshold 3, time threshold 9/8 x max(srtt, latest rtt), against a **256-bit ack window** (ack block 40 bytes; 64 bits slid at 200 Mbit because acks come once per receive batch, 16-64 datagrams apart), datagrams that slid out unjudged are freed, never retransmitted; lost frames go to the front of the best OTHER lane, same session seq, charged to the bucket, two attempts, not older than wait_ns/2, fast-path frames not retransmitted while `-hedge 1`; (c) **probe timeout** (two oldest stored datagrams after 2 x srtt + 5 ms, doubled per consecutive probe up to x16, min 10 ms) and **hand-over** of the store to the other lanes when a connection ends. The ack is attached to a datagram only if it fits next to the frame (a 40-byte block does not fit next to a full-size WireGuard frame: 1466 > 1450); otherwise it leaves as its own datagram at the end of the batch. `-lane-gather-us` (default 1000, adaptive: min(1000 us, 7 datagrams at the lane's rate), off above 16 kpps per lane) batches thin flows; `-lane-retx-cap` (default 0 = off).

Results (x86 netns, 20 ms RTT, one CUBIC stream unless noted; N = lane without repair, 0.0.43):

| test | result |
|---|---|
| 200 Mbit paced, 1 % loss per direction | repair **209 Mbit** (181 before PTO and the gather changes; 200 at 0 % loss: > 90 %); N 2 Mbit; plain WG 5; TCP lanes 200 |
| 8 streams x 25 Mbit, 1 % loss per direction | repair **211 Mbit**, TCP lanes 199 (at 0 %: 200 and 200) |
| 10 % loss on the ack direction only, 200 Mbit | 200 Mbit, **0 retransmits, 0 skipped** (lost acks are covered by the next ack's window) |
| 30 % loss on one of four lanes, 200 Mbit | **no cap 210 / 211 Mbit**; cap 10 % or 30 %: 3 Mbit (decision G revised) |
| 0 % loss, 200 Mbit paced | 0 retransmits; tool ticks (client+server) 482 / 550 vs 501 / 471 for 0.0.43 (+6 %, inside the run spread) |
| 0 % loss unpaced (~2 Gbit) | run-to-run 1075-2128 Mbit for the same build (noise); perf: top symbol is the kernel WireGuard workqueue (queue_work_on 12-43 %), the tool's own symbols 1-3 % |
| faults.sh over UDP lanes | 9 / 9 PASS (hard kill 120000/120000 skipped 0, black hole 520000/520000, seq wrap 30016/30016) |

Bugs found on the way (all fixed): out-of-window entries retransmitted as lost (241k spurious retransmits at 0 % loss); 40-byte ack + full frame over the lane MTU dropped as oversize; the 64-bit window. Not done in this step: the router gate (next slot, with plain-WG duplex and up-only controls taken when the line gives >= 150 Mbit down), a sender-side "skip seq" message for given-up frames, step 4 items (congestion rule, per-lane loss weighting, rest, re-dial for UDP lanes).

### 19b. Router repair gate, 0.0.44 on site-b (2026-11-08 07:29, router_gate5.sh)

15 s per arm, router profile (2 lanes, `-threads 1`, `-hedge 0`), server on vps-a; Z idle 10.2 % and 6.8 % (mean 8.5 %), net = busy - 8.5. The plain-WG duplex control was accepted on the first try (the line gave 183 Mbit down; the rule was >= 150).

| arm | delivered down / up Mbit | router busy % | net busy % | net %/Mbit | tool share of a core | tool us per datagram |
|---|---|---|---|---|---|---|
| plain WG duplex | 183 / 12 | 47.9 | 39.4 | 0.20 | - | - |
| plain WG up-only 30 | 0 / 30 | 14.8 | 6.3 | 0.21 | - | - |
| lane duplex | 183 / 30 | 80.3 | 71.8 | 0.34 | 39.6 % | **16.2** (415,613 datagrams) |
| lane up-only 30 | 0 / 30 | 25.8 | 17.3 | 0.58 | 17.4 % | 27.9 (109,714 datagrams) |

Reading: (1) duplex, same 183 Mbit down on both: lane 0.34 vs plain 0.20 net %/Mbit = **1.7x** (the first-night controls gave 1.75-2.5; the idle share varies from 6 to 10 % between runs, so the ratio is good to about +-0.2). (2) Tool cost per datagram with repair on: 16.2 us in duplex against 21 us for 0.0.42 (bar 23): the repair bookkeeping is invisible next to the gather, the fpool and the 256-bit window; up-only is 27.9 us (30 Mbit, small batches, per-datagram fixed costs; the up-only arm was 27 us for 0.0.40 as well, no repair penalty visible). (3) Repair on the real 5G line (this slot's loss was small): 39 datagrams judged lost, 174 frames retransmitted (the judge also retransmits datagrams whose ack was late: time threshold and PTO, 2 probes), **0 skipped**, 13 late (duplicates after delivery, dropped), 0 slid, 0 aged, 0 given up. Up-only: 20 lost, 20 retransmitted, 1 PTO, 0 skipped. (4) Up-only lane 2.7x plain WG per net Mbit (0.58 vs 0.21) at 30 Mbit: the small-batch cost, not repair; the hot-path rewrite is the lever. Plain WG up-only (30) is not the same as its duplex share (the up direction was only 12 Mbit in the duplex arm that minute).

### 19c. Placement slot on the two A53 cores, 0.0.45 (2026-11-08 07:50-09:00, router_place.sh): no layout beats today by 5 %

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

## 20. U1: the UDP lane on the real link, site-a <-> vps-a, 0.0.49 (2026-11-08 10:43-11:05, Sunday, off-peak)
Lab `bufexp2.py` matrix `u1`: R-tcp (reference recipe, 4 TCP lanes, `-rate-total 520`) | R-udp (4 UDP lanes: `-connect-udp vps-a:8312`, defaults of 0.0.49, same intake / reorder flags, `-rate-total 520`) | R-udp | R-tcp; 1 and 8 streams both ways, 3 x 15 s each; record; report `w1_report.py` (now prints the UDP counters). Pass bar (reviewer): speed and p50 within 5 % of R-tcp, p95 not worse; anything else is a finding.
| cell | R-tcp (two arms) | R-udp (two arms, 6 runs) | verdict |
|---|---|---|---|
| 1 stream up, Mbit | 450.9 and 409.8 | median 393.6 (259, 294, 459 | 389, 431, 398) | -8 % against the mean of the TCP arms, but the TCP arms differ by 9 % between themselves; the first UDP arm had two slow runs (a lane with a 4.6 % loss share, 5 re-dials, 66 loss cuts of the cap) |
| 1 stream down | 484.6 and 484.4 | 469.1 | -3 % |
| 8 streams up | 455.7 and 450.0 | 453.1 | -0.3 % |
| 8 streams down | 483.5 and 484.6 | 473.4 | -2 % |
| full-size ping p50 / p95, 1 up | 23.1 / 40.9 and 24.1 / 54.4 | 22.0 / 84.8 | p50 ok, p95 worse |
| 1 down | 23.8 / 28.9 and 24.6 / 29.4 | 25.6 / 48.0 | p50 +1.8 ms (+7 %), p95 +19 ms |
| 8 up | 27.6 / 73.4 and 27.8 / 74.9 | 29.3 / 59.0 | p50 +1.6 ms (+6 %), p95 better by 15 ms |
| 8 down | 27.1 / 78.7 and 27.7 / 73.9 | 29.6 / 72.7 | p50 +2.2 ms (+8 %), p95 equal |
CPU per packet (site-a / far, us): R-tcp 3.5-5.5 / 9.0-12.0, R-udp 4.7-5.3 / 10.7-12.8: the same within the spread. Findings: (1) speed is within 3 % except the 1-stream upload, whose spread is the line's own; (2) the UDP lane adds about 2 ms to the loaded full-size p50 (+6-8 %, over the 5 % bar): the gather (<= 1 ms) and the ack delay are the candidates; (3) the single-stream p95 is 19-44 ms worse than the TCP lanes' while the 8-stream p95 is equal or better: the single-stream tail is the repair hold on a loss event (about 1.5 RTT) against the kernel's faster retransmit, and the design's "ack after 2 datagrams or 2 ms, immediately on a gap" is not built (the ack goes after 8 datagrams or 5 ms, no immediate ack on a gap); (4) the UDP counters of a lane reset when it re-dials (they live in the per-connection state), so the lab's deltas go negative in cells with a re-dial (`lost -4143` and the like): the counters must live in the lane, monotonic, before the numbers are quoted; (5) the receiver of the downlink skipped 1357 frames in the 1-stream down runs (about 0.03 % of the frames, 226 per run) and 738 at 8 streams, each a 500 ms stall if not announced: needs the sender-side picture (counters above are unreliable) before it is judged.

### 20a. After U1 (0.0.50): what changed and what the netns says
- **Ack policy** (the design's, never built before): the ack timer is 2 ms (was 5), a hole in the pn sequence is acknowledged at once and the next 3 eliciting datagrams each ask for an ack too (so the sender sees pn+3 acknowledged without waiting for the timer); otherwise 8 datagrams or 2 ms. x86 netns, 200 Mbit paced, 20 ms RTT: loaded ping p50 / p95 at 1 % loss per direction 39.2-40.3 / 49.1-52.1 ms with the old acks and 39.2-39.5 / 48.7-49.2 with the new: **no measurable change**; at 0 % loss 22.2-22.3 / 24.2-24.5 ms both. At a 20 ms RTT the ack delay is not what sets the tail; on the real link it may be (the evening rerun will say).
- **Where the loaded p50 comes from:** idle ping 20.1 ms, loaded 22.1-22.3 ms at 0 % loss on the netns; with the gather off 21.8-22.1 / 22.9 against 22.3 / 24.3 with it: the gather costs 0.2-0.5 ms at the median and about 1.4 ms at p95 at 200 Mbit, the rest of the 2 ms is in the intake / reorder path of the tool and in the load itself, the same for the TCP lanes. At 1 % loss per direction the median rises to 39-40 ms: head-of-line blocking behind the always-present hole (17 kpps and 1 % loss open a hole every 6 ms that lives about 1.5 RTT): this is the repair's real latency cost and the case FEC would address, not the ack timing.
- **Counters are monotonic across a re-dial** (`UState::inherit`): the lane's counters continue where the old connection ended. New receiver-side attribution of skips: `udp2nlane_late_after_skip_{lt100ms,lt250ms,lt500ms,ge500ms,unmatched}_total` (frames that arrived after their gap was skipped, by delay since the skip; the rest of `skipped` never came); sender side: `skip_notices_sent` (given up), `retx_aged`, `retx_giveup` (both attempts lost).
- **The 4.6 % lane of U1 (item 3):** in the first UDP arm the lane with 4.62 % (port 38953) was re-dialed and its share fell to 0.54 % on the new port (43020), and the two lanes at 1.2-1.3 % in the slowest run (259 Mbit) fell to 0.4 % on new ports: **the loss did not follow the lane onto the new ports: the hash-slot case, the re-dial did its job.** Separate finding: the cap's loss rule cut 6-21 times per upload run at average lane shares of about 0.5 %: bursts of loss on the real uplink (two consecutive 1 MB judgements above 2 %), each cut x0.8, with a slow regrowth: that costs upload speed (UDP uploads 394 against 430 Mbit for the TCP lanes); candidates: a gentler loss cut and a fast recovery to the last good cap after a cut.

## 21. Lane security (v0.0.52): stateless cookie, ephemeral key exchange, header tag

**Handshake (UDP only; the TCP lanes' wire is unchanged: the transcript helpers gained an `ext` field that TCP passes empty).** `HELLO` (client, >= 40 bytes, random) -> `CHAL` (server: `T_CHAL | U2N4 | challenge 32`) -> `AUTH` (client: `T_AUTH | cookie 16 | cpk 32 | signed message 122` = 171 bytes) -> `ACCEPT` (server: `T_ACCEPT | token 8 | spk 32 | ack 73` = 114 bytes). **The challenge is a stateless cookie**: four SipHash-2-4 words under a 128-bit process secret over (source address, source port, 10 s slot), recomputed at AUTH: a HELLO allocates nothing and costs one rate-limit lookup and four hashes. At AUTH the server checks the first 16 bytes of the challenge (the cookie) against the current and the previous slot **before any signature work, table access or allocation**; a datagram that does not carry a cookie this server issued is dropped and counted (`udp2nlane_udp_bad_cookie_total`). `cpk` / `spk` are fresh X25519 public keys; both are bound into the Ed25519-signed transcripts (`ext` = `cpk` for the client's message, `cpk | spk` for the server's), so a man in the middle cannot swap them. The lane key (two SipHash words) = HMAC-SHA256(X25519 shared secret, "u2nl-tag-v1" | token | challenge | cpk | spk); a low-order peer key (all-zero secret) is refused. The ACCEPT is cached per source address for 25 s (more than two cookie slots): a retransmitted AUTH, or a replay of a captured AUTH from the same address inside the slot, gets the same cached answer and creates nothing new (the replay cannot derive the lane key: it has no ephemeral private key), and the per-address handshake rate limit in front of it stays.
**Tag.** Every lane datagram (data, ack-only, keepalive) carries an 8-byte SipHash-2-4 tag after the ack block: `type | token | pn | flags | [ack block] | tag | frames`, keyed by the lane key, over a direction byte (0 client -> server, 1 server -> client: no reflection) and the header bytes including the ack block. The receiver verifies it before it parses the ack, updates liveness or consumes any frame; a datagram that fails is dropped and counted (`udp2nlane_udp_bad_tag_total`). The payload is not covered: it is WireGuard ciphertext under its own AEAD. Cost: 8 bytes of room per datagram (a full WireGuard frame still fits up to a tunnel MTU of 1390; frames that cannot fit are still counted as oversize) and one short SipHash per datagram at each end. **Limit:** the server's RESET (sent for a token it does not know, after a restart) cannot carry a tag, because the server has lost the key by then: it is matched on the token alone (a secret 64-bit value an off-path attacker cannot guess; an on-path attacker can drop packets anyway). Both ends must run 0.0.52 or later (the datagram layout changed).
**Tests.** 40 unit tests (the SipHash paper's reference vectors for the 15-byte and the empty input, X25519 agreement and refusal of a low-order key, lane key symmetry, cookie binding to address / port / slot / secret, tag verification: a flipped byte in the header or in the ack block, a wrong key and a reflected datagram all fail). x86 netns, 200 Mbit paced, 20 ms RTT: the new handshake and tags change nothing: 200 Mbit at 0 % (loaded ping p50 / p95 22.2 / 24.3 ms) and at 1 % loss per direction (40.3 / 48.1 ms). **Floods** from a third namespace address, 50,000 datagrams per second for 12 s while the tunnel carries 200 Mbit: HELLO (599,983 sent, 128 answered: the per-address rate limit), garbage AUTH (599,985 sent, all dropped at the cookie, **no replies**), garbage DATA with random tokens (599,941 sent, 120 RESET replies: at most one per 100 ms per source) and the mix: **the session is untouched** (goodput 200 Mbit every second, ping 22.2-22.3 / 24.2-24.5 ms), the server's RSS grows by 0.2 MB, no table grows (nothing is stored per HELLO). Server CPU: 10 % of a core without attack (carrying the 200 Mbit), 21-22 % during any of the floods: **about 11 points of a core at 50 kpps, 2.2 us per datagram, almost all of it the kernel's UDP receive path** (switching the cookie from HMAC-SHA256 to SipHash changed 271 to 264 ticks): the bar "a HELLO flood of 50 kpps costs under 10 % of a core" is **missed by the kernel's receive cost, not by the tool** (zero state per HELLO, zero effect on the session); going lower needs a filter before the socket (a firewall hashlimit rule, recipe in router.md and UDP2NLANE-RELAY.md, not applied anywhere; or XDP), not a cheaper cookie.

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

### 21 addendum (2026-11-08 evening): a degraded line is a repair test, not a qualification (side observation, NOT a result)
During the void lab-vps qualification sweep (q1, 17:59-18:30) the site-a line lost 15-30 % of pings to every target tried (vps-a, lab-vps, the site-c host and 198.51.100.53 alike, 60-ping check: 198.51.100.53 15 %, site-c 30 %, lab-vps 30 %, vps-a 25 %; so it is the site-a line or the ISP, not one datacenter). Under that impairment the 4 UDP lanes carried 418 (1 stream) / 441 (8 streams) Mbit up against 270 / 191 on 4 TCP lanes: the repair path doing its job on a real impairment. Downloads were ~0 Mbit on every arm, TCP lanes included, so this says nothing about the tool or the new host. Each run now records ICMP loss to the far host before and after (bufexp2 `icmp_loss_*`), and u1b_report.py labels cells with runs above 2 % as LINE-LIMITED.

### 21 (U1b, vps-a, 2026-11-08 19:30-20:06, udp2nlane-0.0.51)
Arms R-tcp | U (cap rule 2, default of 0.0.51) | U0 (cap rule 0) | U | U0 | R-tcp, 1 and 8 streams both ways, 3 x 15 s, ICMP loss to vps-a recorded before and after every run (5 of 72 runs saw a 10 % ping sample and are labelled LINE-LIMITED).
Medians Mbit (p50 ms): R-tcp #1 up1 388 / down1 483 / up8 396 / down8 484 (26.6 / 25.3 / 29.6 / 28.5); R-tcp #6 427 / 476 / 425 / 476 (23.7 / 23.7 / 33.9 / 27.2); U #2 412 / 487 / 450 / 486; U0 #3 434 / 487 / 445 / 478; U #4 427 / 484 / 442 / 442 (p95 229); U0 #5 421 / 487 / 445 / 440.
**Upload:** UDP lanes beat TCP lanes by 5-14 % at equal p50. Per UDP arm the lanes lose 18-26k of ~1.6M frames (1.2-1.6 %, every lane; the TCP lanes lose 0.8-1.4 %), repair recovers all but 5-31 (given up, each announced by a skip notice), the tail is the ISP queue and not the repair wait.
**Download:** equal on 1 stream (down1 484-487 vs 476-483) and on 8 streams in the first UDP pair (486/478 vs 484); in the second pair (arms 4 and 5) the 8-stream download fell to 440-442 Mbit with a clean line (p95 229 / 103 ms), both cap rules, 1-2 re-dials, and 268-1570 receiver skips per download cell: **downstream buffers, upstream drops** - the ISP queues the download (a standing queue of 230+ ms at peak), retransmits arrive one bloated RTT later, so the receiver's wait is not the cause (the wait flag stays off by default); the cure is the cap holding the sum of the lane rates at the delivered rate (rule 4, to be tested on this case: dl-queue item).
**Decision on FEC (maintainer's condition, 2026-11-08):** the line does not need it. At 1.2-1.6 % loss repair recovers all but 5-31 frames per arm, UDP uploads beat the TCP lanes by 5-14 % with equal p50, and FEC at 1 % loss would spend ~8 % of the bucket for nothing visible. FEC goes after 0.1, behind a flag, for other links.

### 22b. The 60 s floor blind spot of the lane cap (found by the reviewer reading main.rs, 2026-11-08; U1b arm 4 is its real-link signature)
The cap's delay signal is `srtt - floor` where the floor was the minimum raw ack RTT over twelve 5 s slots. A queue that stands longer than 60 s lifts the floor to the queued RTT: the delay goes to ~0, the cap is blind and no longer cuts (U1b arm 4: 8-stream download continuous across runs, p95 229 ms, zero delay cuts; a 60 s netns run cannot show it because the clean samples of the first seconds survive the whole run). Rule 2's threshold (`max(10, 0.5 x floor)`) even grows with the inflated floor.
**Amendment of rule 4 (0.0.55):** the floor may fall at any time (fetch_min) but rises only through two gates: (1) a 5 s slot in which no window of the lane was cap-limited (the queue of ours is empty by definition: its minimum is the path RTT); (2) a drain probe: while a lane has had its queue estimate above the threshold for 3 windows, at most every 10 s the bucket is paced at half the delivered rate for 2 x q + 2 x srtt (half rate drains a queue of q in 2 q; the ack RTT lags the drain by one RTT, so the minimum ack RTT is read over the last srtt of the probe, not the first); a candidate near the floor means the queue was ours (the cuts go on), a candidate more than 5 ms above means the path RTT moved (a 5G re-route) and the candidate becomes the floor. Cost: the probe holds ~1 % of throughput per 10 s while a queue exists. Exposed: `lane_cap_floor_seconds`, `lane_cap_floor_candidate_seconds`, `cap_drains_total`, and `floor/cand drains=` in the cap trace.

### 22c. Method lessons from the 0.0.55 cap work (2026-11-08)
1. **Scaled screens judge logic, not the cap.** The cap's constants are absolute (100 Mbit per lane at the start, a 5 Mbit floor, a 1 Mbit growth step, the 10 ms threshold), so a 150 Mbit netns run is a different regime from 450 Mbit: the 150 Mbit up-then-down screen (43c) showed ~56 ms p50 for rule 2, old rule 4 and the amended build alike and hid the amended build's standing queue (450 Mbit: p50 96 / p95 254 ms against 33 / 50 for the others). Cap decisions need real-rate runs on site-a; scaled runs on the 2 vCPU lab-vps are for logic only (does it start, does the counter move).
2. **Run the decisive order of the cells.** The U1b cells ran back to back (upload, then download): the upload leaves an inflated floor window behind. A 60 s run from idle cannot show the floor blind spot; 46 (30 s upload then 60 s download, same session) can.
3. **Every timing expressed in srtt is inflated by the queue it should fight.** A hold of 2 x srtt is 0.5 s at a 250 ms queue, an effect window of 10 x max(50 ms, srtt) is 2.5 s, a 5 s mute on top: the cap is silent for most of the time the queue forms. Use the floor RTT (base) for hold, effect window and mute length. A cut that is too small to drain is also judged unfairly by the DELAY effect test while the session total still exceeds the line (the delay only falls once Sum(cap) is below the line); judging a cut by the drop of the delivered rate is the alternative.
4. **Check the result line for -1 and for empty results**: a job that exits 0 with `-1 'sum_received'` (iperf3 error) or with headers and no result lines measured nothing; the queue marks those FAILED.

### 22d. Bisect of the amended cap at 450 Mbit (2026-11-08 23:20, site-a netns, tbf 450, 14 MB buffer, 8 streams, upload 30 s then download 60 s in one session)
Reference: rule 2 386 Mbit p50 33.8 / p95 47.7 ms; old rule 4 386 Mbit 33.2 / 49.9. Amended build (floor gates, drain probe, session cut, level-up, hold, session mute) 398 Mbit **96-135 / 195-254 ms** (a standing queue: bucket ended at 608 Mbit above the 450 line). Feature masks (lab env U2N_CAPX): per-lane mute 57.8 / 100; no level-up 49.1 / 163; no hold 57.8 / 221; **no age-triggered probe 119.5 / 261 with the bucket at 947 Mbit** (direct proof that the stale-floor probe is what keeps the cap honest after an upload; the U1b arm 4 signature, p95 229 ms, zero delay cuts, is the same blind spot); **no shared (session-wide) cut 36.7 / 213**. Conviction: the session-wide cut. Every variant with it makes 45-125 cuts against 235-282 without it (rule 2: 1014), and per-lane growth refills the caps past the line between the rare cuts. **Decision (0.0.55): shared cut OFF by default; floor gates + drain probe + re-dial gate + spurious counter shipped.** For 0.0.56 the correlated-queue cut keeps the per-lane cadence: when every live lane shows the queue, EVERY lane cuts its own 20 % in the same window (synchronised per-lane cuts, hold in floor-RTT units), and the imbalance is handled by level-up, not by the cut split.

## 22. The lane cap and the standing queue: from the U1b blind spot to 0.0.55 (summary, 2026-11-08)
Chain of findings, each with its measurement:
1. **Blind spot (U1b arm 4, vps-a, peak):** 8-stream download continuous after the uploads: 442 Mbit against 476-487, p95 229 ms, zero delay cuts. The cap's delay signal is `srtt - floor`, the floor was the minimum raw ack RTT over twelve 5 s slots.
2. **A queue that stands longer than 60 s becomes the floor:** the delay goes to ~0 and the cap is blind (rule 2's threshold even grows with the floor). A 60 s run from idle cannot show it; old rule 4 at 450 Mbit shows the drift: 399 Mbit, p50 50.4 / p95 68.2 over 180 s against 33 / 50 over the first 60 s.
3. **Fix 1, the floor gates + drain probe:** the floor falls at any time, rises only through an unlimited 5 s slot or a drain probe (half the delivered rate for 2 q + 2 srtt, also unconditionally every 10 s while the lane is limited and the floor has no fresh sample). **Proof (mask 8, no age probe): bucket 947 Mbit, p50 119.5 / p95 261 ms.**
4. **The session-wide cut was convicted by the bisect** (it cuts 45-125 times against 235-282, the per-lane growth refills the caps past the line between the rare cuts): all features 135 / 195 ms; no shared cut 36.7 / 213.
5. **Every timing in the floor RTT** (window, hold, mute), shared cut off: best.
| 450 Mbit tbf, 14 MB buffer, 8 streams, 30 s upload then 60 s download, same session | Mbit | p50 ms | p95 ms | cuts |
|---|---|---|---|---|
| rule 2 | 386 | 33.8 | 47.7 | 1014 |
| old rule 4 | 386 | 33.2 | 49.9 | 282 |
| amended, all features | 398 | 96.2-135 | 195-254 | 57-63 |
| mask 1 (per-lane mute) / 2 (no level-up) / 4 (no hold) | 395-398 | 57.8 / 49.1 / 57.8 | 100 / 163 / 221 | 122 / 52 / 71 |
| mask 8 (no age probe) | 392 | 119.5 | 261 | 45 |
| mask 16 (no shared cut) | 391 | 36.7 | 213 | 235 |
| mask 18 / 26 (no shared + no level-up / + no age probe) | 390 / 387 | 35.0 / 35.2 | 56.6 / 48.0 | 255 / 260 |
| **mask 80 (no shared cut, floor-RTT timings) = the 0.0.55 default** | **388** | **30.4** | **38.6** | 316 |
| mask 82 (80 + no level-up) | 383 | 33.3 | 41.9 | 301 |
| 0.0.55 candidate, 180 s download | 389 | 31.4 | 39.2 | 613 |
| 0.0.55 candidate, guard (30 s up, 60 s down) | 386 | 30.2 | 38.6 | 347 |
**Not solved (0.0.56):** cross traffic (2 competing TCP flows at 150 Mbit, 250 ms buffer): TCP lanes 94 Mbit p50 119 / p95 257; amended 50 Mbit p50 59 / p95 171: half the latency, 53 % of the goodput. Spec: when the effect window after a delay cut shows no delay drop, RESTORE the cap to its pre-cut level and run loss-only mode for 30 s (no delay cuts, the 0.5 x bwmax floor does not apply), then re-probe; the correlated-queue cut returns as synchronised per-lane cuts (every lane cuts its own 20 % in the same window, hold in floor-RTT units), imbalance handled by level-up.
Method lessons: UDPLANE 22c. Raw bisect arms: 22d.

## 23. Cross traffic and wandering delay: the cap against a queue that is not ours (0.0.56, 2026-11-09)

All runs: site-a netns, tbf 450 Mbit with a 14 MB buffer (cross traffic: 2 competing TCP flows, 4 streams down, 60 s) or the guard shape (8 streams down, 180 s, no cross traffic); wander runs: one stream down, 130 Mbit, 40 ms RTT, path delay wandering 10..10+N ms with 6 ms jitter, 3 MB buffer.

### 23a. Cross traffic: what the cap did and what it buys back (job 82, 92, 93g)

| arm | cross-traffic goodput | loaded ping p50 / p95 |
|---|---|---|
| TCP lanes | 154 / 136 / 122 Mbit (three runs) | 270-320 / 964-1008 ms |
| 0.0.55 (rule 4, 109-1114 cuts) | 19-49 / 35 Mbit | 276 / 429 ms |
| 0.0.56dev restore + 30 s loss-only (a+b) | 214 Mbit | 227 / 397 ms |
| + synchronised per-lane cut (c) | 162 | 248 / 426 |
| restore only | 51 | 275 / 452 |
| loss-only only | 81 | 257 / 424 |
| 0.0.56g mask 464 (restore + gated loss-only) | 138 | 219 / 497 |
| 0.0.56g mask 2512 (+ effect judged on all lanes) | 99 | 233 / 331 |

The queue under cross traffic belongs to the line: cutting the cap gives up the share and buys no delay. Rule: a delay cut that did not lower the shared delay within its drain time is restored (a), and after two such cuts delay cuts stop for 30 s (b) if the lane saw real loss. The synchronised cut (c, every lane cuts its own 20 % in the same window) is built (mask bit 128 with 256 clear) and OFF.

### 23b. The guard (no cross traffic) is what bounds (a) and (b) (job 94, 92, 93g)

180 s download, 450 Mbit, 8 streams, p50 / p95 by minute:

| build | goodput | ping | cuts |
|---|---|---|---|
| 0.0.55 | 387 | 31.0 / 39.0 flat | 610 |
| a + b (first version) | 390 | 137 / 270 (41, 62, 163 by minute): the standing queue returns | 157 |
| a + b + c | 397 | 166 / 266 | 42 |
| restore only | 392 | 35.1 / 51.8 flat | 1137 |
| loss-only only | 382 | 189 / 327 | 280 |
| 0.0.56g, 464 | 389 | 31.4 / 40.2 flat | 664 |

Loss-only mode alone reopens the standing queue (30 s without delay cuts); it needs two more conditions: entry only with real loss (retransmits minus spurious) on some lane, and an immediate exit when the shared queue exceeds twice its value at entry. With both the guard is flat again and the cross-traffic gain stays.

### 23c. Wandering delay and the spurious retransmit (jobs 93, 88, 89, 91)

One stream down, plain WireGuard 118 / 97 Mbit at wander 15 / 40, TCP lanes 113 / 111. UDP lanes with 0.0.53 41 / 25, 0.0.54 63 / 22, 0.0.55 with rule 2 18 / 17, 0.0.55 default 23 / 21. With the cap off (`-lane-cap 0`) 106 / 104 Mbit at ping p50 ~200 ms: the cap is the cause, recovery is not. The cap's loss judgement counted retransmits whose original arrived later (spurious: 558 of 686 and 3296 of 4014 counted losses): 0.0.56 counts retransmits minus spurious (`lane_udp_spurious_total`, verified under netem reorder 5 %: 1591 spurious at 409 Mbit). With that the same arm holds ~104 Mbit at wander 40 (job 91, mean over 49 s). The delay the cap lets through on this link (q 100-200 ms against a 190 ms buffer) is an OPEN POINT, not a 0.0.56 item: holding the delay down against a single flow under wander needs a delay threshold that follows the delay variance over seconds.

### 23d. Round 80 (router) is not a lane result

The 2026-11-09 router round showed 1-stream down 50 / 66 Mbit against plain 129; the server of that round held no session (another process owned UDP 8312), so the sender version is unknown. The router script now kills only an maintainer that is one of our udp2nlane binaries, aborts otherwise, and saves the server's stderr and counters per arm.

### 23e. Method lessons

- A result line must name its binary: job 89 ran a /tmp binary built before the spurious fix and read 23 Mbit where the fixed build holds 104. Every arm now prints `--version` (with the git short hash) and the first 8 hex of the sha256; lab rows carry bin_site_a / bin_far.
- A restore or a mute that looks fine under cross traffic can reopen the standing queue in the guard: both shapes are gates for every cap change.
- Lab masks of 0.0.56: 128 = restore + loss-only + spurious-free loss judgement (default), 256 = without the synchronised cut, 512 = floor falls only while the lane is unlimited, 1024 = floor from the last 1-2 s, 2048 = effect judged on all lanes with drain-time wait (worse in the guard and under cross traffic), 4096 = no loss-only mode, 8192 = no restore.

### 23f. The five-gate repeat on one build (udp2nlane 0.0.56, e23cb563, sha 5b5c779e; jobs 100-106, 2026-11-09)

| gate | result | bar |
|---|---|---|
| 1 guard 180 s, 450 Mbit, 8 streams | 388 Mbit, p50 31.1 / p95 38.6 (39.1, 38.3, 38.3 by minute), cuts 683 | >= 370 Mbit, p95 <= 41 every minute, cuts within 15 % of 0.0.55's 610: PASS |
| 2 cross traffic, order swapped, two runs each | UDP 203 / 181 Mbit vs TCP lanes 110 / 133 (mean 122); p95 419 / 512 vs 941 / 975 | UDP >= 0.95x TCP lanes: PASS |
| 3 upload 30 s then download 60 s | 388 Mbit, p50 31.6 / p95 40.4 | PASS |
| 4 wander 15 ms, one stream | UDP 109 / TCP 114 / plain 112 Mbit; p50 186 vs plain 172 | goodput PASS, p50 +14 ms |
| 4 wander 40 ms, one stream | gate run 85 / 110 / 97 Mbit, p50 160 vs plain 90; job 105 default x3: 106, 106, 108 Mbit, p50 140 / 224 / 160 | relaxed bar: median UDP >= 0.85x median TCP lanes: 106 vs 110 = 0.96, PASS |
| 5 fault suites | 9/9 on UDP lanes, 9/9 on TCP lanes | PASS |

Floor bits on wander 40 (job 105, three runs each, Mbit): default 106 / 106 / 108, bit 512 94 / 105 / 97, bit 1024 106 / 107 / 93: no variant is better than the default, the 85 of the gate run is spread, not a regression. The default stays.

OPEN POINT (23e): under a wandering path delay 0.0.55 gave 21-23 Mbit, 0.0.56 gives 85-109, but the delay is NOT held down (p50 140-224 ms at wander 40 against a 190 ms buffer; plain WireGuard moves between 90 and 172 ms from run to run). A delay threshold that follows the delay variance over seconds is a post-v0.1 cap item; the router round with the fixed script is the real judge.

### 23g. Lane GSO by default, and the single-flow standing queue at 130 Mbit (udp2nlane 0.0.56, sha 4ae2791a; lab jobs 111-118, 2026-11-09)

**Lane GSO.** `-lane-gso` was off by default (only GRO and the WireGuard-side `-udp-gso` were on). On a 2 vCPU host (480 Mbit shaped, 4 streams down) UDP lanes carried 251-258 Mbit by default against 387-396 with `-lane-gso 1` and 383-399 for TCP lanes; the receiver got 1.0 datagram per message by default and 8.7-8.8 with GSO. The tool was below half a core in all arms (31-46 %); the host was 85-88 % busy, mostly kernel and softirq: the deficit was missing sender batching, not the tool and not a policed uplink. On site-a (20 cores, 450 Mbit) there is no deficit (UDP 393, TCP lanes 390-392). From 0.0.57 `-lane-gso` defaults to 1 (the code falls back for good on EIO, EOPNOTSUPP, EINVAL, ENOPROTOOPT).

| Check with GSO on (0.0.56 binary) | Result |
|---|---|
| guard x3, 8 streams, 450 Mbit (job 114) | 388-389 Mbit, p50 31.5-31.8 ms, every-minute p95 38.2-40.8 ms (without GSO two minutes at 42.7-43.7); cuts 400-403 against 610 in 0.0.55: fewer cuts at equal latency |
| cross traffic at the real rate (job 115) | UDP 171 / 158 Mbit against TCP lanes 128 / 131 |
| 2 vCPU host, 30 s cells (job 117), GSO UDP against TCP lanes | 8 streams down / up 1.13x / 1.11x, p50 70.5 / 71.7 against 97.4 / 96.1 ms; 1 stream down / up 0.93x / 0.93x (387 / 389 against 418 Mbit), p50 +3-5 ms |
| same cell, three paired runs on 0.0.57 (job 126, 30 s) | 1 stream down: UDP 388 / 387 / 390 against TCP lanes 414 / 414 / 418 Mbit = 0.94 / 0.93 / 0.93x (median 0.93), p50 53.9-55.3 against 52.0-55.2 ms; up: 392 / 385 / 389 against 397 / 398 / 418 = 0.99 / 0.97 / 0.93x (median 0.97), p50 54.5-55.5 against 52.3-62.2 ms |

**Single-flow standing queue at 130 Mbit, bimodal (open, not a GSO question).** One stream down on a 130 Mbit link with 20 ms path delay and a 3 MB buffer, rule 4 (jobs 116 and 118, 60 s runs): the loaded p50 is either about 50 ms (the floor plus a few ms) or 110-226 ms (a standing queue the cap does not remove), run to run, in both arms. Goodput is 110-115 Mbit in every run.

| Runs (116 + 118) | p50 about 50 ms | p50 110-226 ms |
|---|---|---|
| lane GSO off | 5 of 14 | 9 of 14 |
| lane GSO on | 9 of 14 | 5 of 14 |

Ten-run job 118 alone: GSO off 3 of 10 in the low mode (median p50 148 ms), GSO on 7 of 10 (median 50.6 ms). The direction favours GSO, but the mode is not set by GSO (both arms show both modes); it joins the wander-latency item (23e) after v0.1.

**The five gates on 0.0.57 (sha256 68943d1e, jobs 119-124).** Guard 389 Mbit, p50 31.5 / p95 39.2 ms, every-minute p95 at most 39.6, cuts 613. Cross traffic, first run (job 120): UDP 187 / 135 Mbit, p50 246 / 253 ms, against TCP lanes 201 / 151 Mbit, p50 285 / 254 ms (0.93x / 0.89x goodput, below the 0.95x bar; the cap trades some share for queue, the written trade). Repeat (job 124, three paired rounds of UDP 0.0.57 | TCP lanes | UDP 0.0.56): UDP 0.0.57 182 / 191 / 211 Mbit, TCP lanes 126 / 94 / 128, UDP 0.0.56 193 / 254 / 186; ratios to TCP lanes 1.44 / 2.03 / 1.65 and 1.53 / 2.70 / 1.45: the two UDP builds track each other, so the GSO default did not change the cross-traffic behaviour. The TCP-lane arm alone ranged 94-201 Mbit across jobs 115, 120 and 124 (the lab spread under cross traffic), which is why the bar is judged in paired rounds. Up-then-down 390 Mbit, 31.0 / 40.5 ms. Wander 15 / 40: UDP 109 / 106, TCP lanes 114 / 112, plain 117 / 101 Mbit; p50 144 / 137 against plain 141 / 166 ms (single runs). Fault suites 18/18.

**The five gates on 0.0.59 (binary built from the tag commit 41e0ac68, sha256 411a68ab, jobs 212-216, 2026-11-10; the path check printed lanes up in every arm).** Guard 389 Mbit, p50 31.7 / p95 39.2 ms, every-minute p50 / p95 31.6 / 39.5, 31.7 / 39.3, 31.7 / 38.6 (distance to raw +11.6 against B 20.1). Up-then-down 389 Mbit, p50 31.0 / p95 39.8 ms. Fault suites 18/18. Wander (smooth model, one run per level, plain WireGuard as the reference): wander 15: UDP 71, TCP lanes 113, plain 119 Mbit (UDP 0.63x of TCP lanes), p50 40.3 / p95 115 ms against plain p50 180; wander 40: UDP 86, TCP lanes 112, plain 119 Mbit (0.77x), p50 116 / p95 500 ms against plain p50 197; the same gate on the 0.0.58 tag build gave 86 / 114 (0.75x) and 49 / 111 (0.44x): the held-cut state, below the 0.85x goodput bar in both builds. Cross traffic (gate 2): 18 paired rounds of UDP 0.0.59 | TCP lanes | UDP 0.0.58 | plain WireGuard, jobs 213 and the repeats 217, 218 (order NEW, TCP, PREV, PLAIN) and 220, 221 (order PREV, TCP, NEW, PLAIN), 222 (original order):

| job round | UDP 0.0.59 | TCP lanes | UDP 0.0.58 | plain | ratio new / previous |
|---|---|---|---|---|---|
| 213 / 1, 2, 3 | 179, 42, 140 | 205, 154, 210 | 152, 185, 194 | 98, 117, 113 | 0.87 / 0.74, 0.27 / 1.20, 0.67 / 0.92 |
| 217 / 1, 2, 3 | 43, 76, 183 | 184, 188, 139 | 189, 179, 138 | 98, 95, 116 | 0.23 / 1.03, 0.40 / 0.95, 1.32 / 0.99 |
| 218 / 1, 2, 3 | 156, 144, 149 | 183, 180, 200 | 131, 151, 173 | 121, 101, 98 | 0.85 / 0.72, 0.80 / 0.84, 0.74 / 0.86 |
| 220 / 1, 2, 3 | 187, 199, 137 | 185, 218, 230 | 214, 118, 140 | 98, 126, 102 | 1.01 / 1.16, 0.91 / 0.54, 0.60 / 0.61 |
| 221 / 1, 2, 3 | 141, 214, 234 | 135, 197, 211 | 163, 157, 80 | 98, 109, 111 | 1.04 / 1.21, 1.09 / 0.80, 1.11 / 0.38 |
| 222 / 1, 2, 3 | 163, 179, 170 | 222, 158, 146 | 206, 178, 155 | 101, 117, 107 | 0.73 / 0.93, 1.13 / 1.13, 1.16 / 1.06 |

Pooled median ratio 0.86 (0.0.59) against 0.925 (0.0.58), gap 0.065 against the bar of 0.05; absolute medians 159.5 and 160 Mbit; rounds won 8 and 10. Position: low cells (under 0.5x of TCP lanes) 4 of 18 arms right after the plain arm (0.0.59: 42, 43, 76; 0.0.58: 80), 0 of 18 right after a TCP-lane arm; slot-matched medians after plain 152.5 (12 arms, 0.0.59) against 148.5 (6 arms, 0.0.58), after TCP 193 (6) against 173 (12); the template put 0.0.59 in the after-plain slot in 12 of 18 rounds. Cap-trace bisect (job 219, 18 runs of 0.0.59 | 0.0.59 with the re-dial defaults off | 0.0.58, same cell): no low cell in any arm (median 178 / 159 / 176 Mbit), no holds above 500 ms in the 0.0.59 arm. Verdict: pass on the slot-matched comparison with the confound named; tail against plain (UDP p95 375-460 ms against plain 272) a pre-existing MISS in every build. **Job 223 (after the tag, 6 more paired rounds in the original order with a 10 s idle gap between arms; result lines cut at 900, cap sums in them):** UDP 0.0.59 224 / 211 / 142 / 47 / 261 / 143, TCP lanes 203 / 186 / 194 / 164 / 178 / 171, UDP 0.0.58 189 / 236 / 158 / 44 / 174 / 41, plain 117 / 109 / 109 / 112 / 93 / 102 Mbit; ratios new / previous 1.10 / 0.93, 1.13 / 1.27, 0.73 / 0.81, 0.29 / 0.27, 1.47 / 0.98, 0.84 / 0.24 (median 0.97 against 0.87; the job's own verdict PASS). The gap did NOT remove the low cells (0.0.59 47 after plain, 0.0.58 44 and 41 after TCP), so the position reading of the first 18 rounds is weaker than reported: pooled over all 24 paired rounds the builds are indistinguishable (medians 159.5 / 160.5, means 156.8 / 156.0 Mbit, paired difference +0.8 with a standard error of 14.5, wins 12 / 12, median ratio 0.86 / 0.93 is a median-of-ratios effect of the low cells), low cells 0.0.59 4 and 0.0.58 3 of 24, after-plain arms 5 of 24 against after-TCP arms 2 of 24 (one-sided hypergeometric p 0.21).

**First real-line read of the lane GSO default (jobs 133-134, site-a to vps-a, 2026-11-09 11:37-12:05, off-peak, 8 streams, 3 x 15 s per cell, `-rate-total 520`, loaded ping beside).** Builds: 0.0.57 tag build (sha256 6a74d139, GSO on by default) and 0.0.56 (4ae2791a, GSO off), each in its own sweep with its own TCP-lane arms (6 runs). A run with ICMP loss above 2 % before or after is void and left out.

| Download, valid runs | Mbit (runs) | p95 ms (runs) | median p95 | skipped frames per run |
|---|---|---|---|---|
| TCP lanes, with 0.0.57 | 436.5 / 400.7 / 450.2 / 459.3 / 447.8 / 456.4 (median 449.0) | 65 / 82 / 54 / 54 / 61 / 54 | 57.6 | 0 |
| TCP lanes, with 0.0.56 | 427.5 / 445.9 / 440.1 / 433.6 / 439.6 / 401.7 (median 436.6) | 65 / 64 / 76 / 73 / 69 / 76 | 71.2 | 0 |
| UDP lanes 0.0.57 (GSO) | 382.8 / 430.5 / 446.9 (median 430.5) | 302 / 79 / 58 | 79.4 | 766 / 0 / 0 |
| UDP lanes 0.0.56 | 405.1 / 367.0 / 412.5 (median 405.1) | 95 / 498 / 73 | 95.2 | 139 / 1154 / 0 |

Upload: TCP lanes 450.7 (0.0.56 session) and 448.5 (0.0.57 session) Mbit; UDP lanes 0.0.56 470.3 / 459.6 (one run void for line loss), 0.0.57 459.7 / 463.5 (one run void): 1.03-1.05x of TCP lanes, p95 55-63 ms, no skips.

Reading. (1) Goodput: UDP 0.0.57 is 0.96x of its TCP lanes on the download (0.0.56: 0.93x) and 1.03x on the upload. (2) Tail: the p95 of the UDP download is 79 ms (0.0.57) against 95 ms (0.0.56); GSO is not the cause of the tail (the hypothesis that 8-datagram runs coarsen the interleave and lengthen the in-order hold is not supported: the receiver hold histogram does not show longer holds with GSO: in the median runs 333k of 529k held frames waited under 1 ms with 0.0.57 against 126k of 517k with 0.0.56, but the TCP-lane arms of the 0.0.56 session show the same shift (143k of 543k under 1 ms), so that difference belongs to the session and not to GSO; the reordered share is 67-75 % for every arm including TCP lanes, which is striping over four lanes). (3) The TCP-lane p95 itself moved by 14 ms between the two sessions (57.6 against 71.2), so a difference of that size between builds is the line's. (4) What is real: in 3 of 6 UDP download runs, in both builds, a stall of one to a few hundred milliseconds with 139-1154 skipped frames and p95 302-498 ms; TCP lanes never skipped. The lane cap or repair under the ISP's queue is the suspect; this is an open point for the next version (it was seen before as "downstream buffers, upstream drops" in U1b).

**Open items from the real-line tier runs (jobs 145-147, 2026-11-09).** (1) The p95 of a 30 s cell rests on about five samples (a full-size ping at 5 per second): two or three reorder holds per run decide it, so the number to drive down is the count of holds above 60 ms, and the ping runs at 10 per second from now on. (2) The spikes of the loaded full-size ping equal the longest receiver hold: a TCP lane re-dial holds the buffer 355-369 ms (3 of 8 clean-line TCP-lane runs re-dialled once under 8-stream bursts: the re-dial threshold under bursts is a small open item), a UDP given-up frame waits the full 500 ms (2 of 14 runs), and a UDP repair takes 160-190 ms (a first probe at about 55 ms plus the resend trip is about 100 ms; 160-190 means a second probe or the rate bound of the tail retransmit: the residual tail-repair item; a shorter first probe, `-lane-pto-fast`, was rejected: wander 40 +37 % and reorder 5 % +90 % spurious retransmits, one run with 710 skipped frames). (3) The raw line ping at 1 per second showed no second above 100 ms in 2350 seconds of loaded arms, plain included: the spikes are inside the tunnel.

**Reading the line-limited escape (jobs 147-149).** On the fibre line plain WireGuard reads B + 36 ms (p50 55-58) under an 8-stream download, so any lane at B + 15..17 passes "within 5 ms of plain" at T1 by the escape, including TCP lanes and the unchanged UDP lanes. That is legitimate as a statement about the line, but it is not a statement about the tool: on the **absolute** bars the best arm of job 149 (intake 2 ms, queue 15, median p50 35.5 ms, B about 20.5) sits at the edge of T3 (B + 15) and no round of any arm reaches T2 (B + 10, about 30.5 ms). T2 on this line exists only relative to plain. Intake target 5 -> 2 ms: paired p50 -1.7 ms (7 of 8 rounds lower), p95 median -5.7 ms (two rounds +31..35 from hold events), goodput median -0.5 % (range -7.4..+4.4 %); queue-ms 25 -> 15 changed nothing measurable in the lab (under 0.5 ms), so the queue-ms default stays.

**Do not compare the lab's TCP-lane queue with the real line's (jobs 148-151).** In the 450 Mbit shaped namespace lab, TCP lanes sit at about +65-70 ms loaded median (p50 84-90 ms over a 20 ms idle path) because nothing caps them below the shaper: the bucket at 520 Mbit is above the shaped line and the shaper's deep buffer (14 MB) holds the queue, while UDP lanes with the lane cap sit at about +11 ms (p50 31.6). On the real fibre line both kinds read about +16 (36.4 and 37.4 ms over B of about 20.5), and plain WireGuard +36. The deep token-bucket buffer of the lab exaggerates the TCP-lane queue; the two environments' numbers are not comparable across, only the paired differences inside each (for instance intake 2 against 5 ms on TCP lanes in the lab: p50 -5.0 ms, goodput -0.1 %).

**Real-line stalls and the tail repair, pooled (jobs 135-136 without it; 145, 149, 150, 152 with it; 2026-11-09).** A stall second is a second in which the client's skipped counter rises by more than 20. Without the tail repair: 9 stall seconds in 14 UDP download runs (0.64 per run). With `-lane-tail-repair 1` and the current intake setting (5 ms, queue 25): 5 stall seconds in 30 runs (0.17 per run; per job 145: 0 of 8, 149: 4 of 8, 150: 1 of 8, 152: 0 of 6). The residual is about one stall second per 6 runs, 100-600 skipped frames each, with the raw line clean during the run (max ping 29-37 ms, 0-2 lost probes). Mid-run stalls before the fix were a burst tail loss that nothing repaired in time (nothing followed the lost frames, the packet-threshold judge never fired, the probe resent two datagrams); the edge stalls were frames that slid out of the 256-bit ack window unjudged (server slid count equal to client skipped count, 100/100, 72/72, 77/77). Intake CoDel drops do not make skips (the sequence number is taken after the CoDel decision; 80-100 drops per round in every arm, whatever the intake target). The intake 2 ms setting lowers the p50 by about 2.7 ms but its stall seconds are not shown to be at the current level (pooled 14 in 28 runs against 5 in 30), so the default stays 5 ms.

## 24. The cap's two states on a wandering path (jobs 156, 164, 167; udp2nlane 0.0.58, namespace lab, 2026-11-09)

Setup: 130 Mbit line, 3 MB buffer, 6 ms jitter, one stream down, 60 s, the path delay of each direction wandering 10..50 ms. Two wander models: **stepped** (a new random delay every 100 ms: jumps of up to 40 ms make packets overtake inside a lane) and **smooth** (the delay moves 1 ms every 20 ms toward a target redrawn every 100 ms: no overtaking).

**The control depends on the model.** Plain WireGuard, stepped: 97 / 93 / 103 Mbit, p50 129 / 81 / 100 ms (80-165 ms across runs and gates); smooth: 119 / 118 / 118 Mbit, p50 197 / 199 / 198 ms (stable; 3 MB at 130 Mbit is 185 ms of buffer). The stepped model keeps the inner TCP of plain WireGuard from filling the buffer, so the "+23..+84 ms over plain" measured on it came from a randomly low control: under the smooth wander UDP lanes read 176 ms against plain's 198. The stepped model also costs UDP lanes about 35 times the spurious loss judgements of the smooth one (41,842 per run against 1,188; the cap cuts are similar, 87 against 124).

**The cap has two states, in both models, run to run** (median sum of the four lane caps in the server's trace against the 130 Mbit line):

| State | Model | Mbit | p50 ms | p95 ms | median cap sum |
|---|---|---|---|---|---|
| held-cut | stepped | 104 / 76 / 84 (job 167), 66 (job 164) | 107 / 75 / 76, 71 | 242 / 179 / 184, 155 | 231 / 150 / 197 |
| held-cut | smooth | 53 | 67 | 238 | 66 |
| released | smooth | 113 / 110 | 175 / 218 | 462 / 465 | 400 / 562 |
| released | stepped | 108 (job 156, by its delay) | 226 | 410 | n/a |

Held-cut: the caps stay near the line's rate, the delay sits below plain's and the goodput varies from 40 to 90 % of plain's. Released: the caps sit at their ceiling, the standing queue of the 3 MB buffer is the delay (175-226 ms, plain's own), goodput at the line's rate (108-113 Mbit). With the cap off (`-lane-cap 0`, stepped) the lane is always released: 103 / 106 / 102 Mbit at p50 210 / 201 / 207 ms. TCP lanes: p50 166 / 274 / 563 ms. Per-second correlations of the UDP ping with the cap sum, hold max, spurious deltas and intake queue are all within +-0.2: the ping level is a property of the state of the run, not of a saw-tooth inside it.

**Neither state is T2.** The idle baseline B of the cell is 55-62 ms (the wander itself); the held-cut p50 of 67-107 ms comes closest. The desirable behaviour under the latency bar is the held-cut state settled near the line (delay held, goodput about 0.9 of the line), which is a controller question (BUCKET-FOLLOWS-LINE.md, second argument), not a flag. Gate 4 therefore uses the smooth wander from now on; the stepped wander stays as a report line ("overtaking stress": spurious count and goodput).

**State frequency (kept counting with every gate run; held-cut = the caps stay near the line, released = the caps at their ceiling).** Smooth wander 40: held-cut 2 of 4 (53 Mbit job 167, 49 Mbit job 169), released 2 of 4 (113 and 110 Mbit job 167). Smooth wander 15: held-cut 1 of 1 (86 Mbit, p50 40.3 ms, job 169). Stepped wander 40 (state read by goodput and delay where no cap trace was kept): held-cut 4 of 6 (66 Mbit job 164; 104, 76, 84 Mbit job 167 by cap sum), released 2 of 6 (108 Mbit job 156, 100 Mbit job 168, both read by goodput and delay; cap off is always released: 102-106 Mbit). Stepped wander 15: 112, 109, 106 Mbit at p50 175, 162, 60 ms (jobs 164, 156, 168; no state read). Add a line here for every wander gate run.


**Late-peak read of 0.0.58 on the real line (job 178, 2026-11-09 21:39-21:54, the evening still loaded; tag build 45f736b6, site-a to vps-a, 8 streams down, 3 x 15 s per arm and one 120 s run, B 19.6-21.1 ms, line loss 0-0.4 %).** TCP lanes (two arms, 8 runs): 421-455 Mbit, p50 32.6-35.9 ms, p95 55.3-88.7 ms. UDP lanes (4 runs: 448 / 444 / 424 Mbit in 15 s cells, 430 Mbit in the 120 s run): p50 34.4 / 34.8 / 31.0 / 36.2 ms, p95 73.1 / 66.3 / 62.4 / 59.6 ms. **UDP/TCP goodput 1.00** (0.0.56 at the proper peak of the same day: 0.88). Stall seconds in the whole run: 1 (398 skipped frames), in a TCP-lane run with a lane re-dial; none in the UDP runs. Tiers (absolute bars, no plain arm so no escape): every cell DEGRADED, by the tail: the p50 sits at B + 11..16 ms (31.0-36.2 against a T3 bar of about 35.5), the p95 at B + 35..68 ms against a tail limit of about 45.5. TCP lanes and UDP lanes read the same on this line under load; the line's loaded tail, not the lane type, is what the bar sees.
