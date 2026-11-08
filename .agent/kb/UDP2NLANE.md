# udp2nlane (formerly udp2ntcp): one UDP flow over N outbound lanes (UDP first, TCP / ws / wss behind it)

Status: lab-proven, **not in production**. Code `udp2nlane` (Rust, tokio; `udp2ntcp-rs` is a symlink for old paths), tagged binary `bin/udp2nlane-0.0.55` (this page describes 0.0.55; 0.0.56 is in test, its items are named as such; lab kind `u2n`, alias `u2l`, old binary names `udp2ntcp-rs-*` still work in the lab). Relay mode and its runbook: `.agent/kb/RELAY.md`. UDP lane design and measurements: `.agent/kb/UDPLANE.md` (and -REPAIR / -HOTPATH / -STEP4 / -FEC design pages). Versions: one 0.0.N line, everything behind flags; v0.1 is tagged after a week of use. Development history, every rejected idea and the older measurements: `.agent/history/versions.md`. Lab: `lab/bufexp2.py` (matrices `q1`, `q2`, `u2n`, ...), fault-test scripts in `tests/netns/`, job queue `lab/jobq.sh`, hand-over `docs/LAB-HANDOVER.md`.

## 1. What it is, and why
```
WireGuard -UDP-> client == N outbound lanes ==> server -UDP-> WireGuard      lane = UDP datagrams (first choice), or TCP, ws, wss
```
Goal: one unconfigured CUBIC device (one TCP stream, no tuning) gets the full line (>= 450 Mbit up and down on a ~520 Mbit fibre
with a lossy uplink) with low latency under load, with **no port opened at site-a** (all lanes are outbound) and **no TCP split proxy**
(WireGuard stays end to end). Per-flow lanes pin a stream to one lane (single stream 275-340 Mbit); plain per-packet striping reorders;
MPTCP did not reach the speed. udp2nlane stripes every datagram over all lanes **and** restores the order before WireGuard sees it.
**Lane tiers (0.0.55).** A client starts on the best tier it has an address for: **udp** (`-connect-udp`, own loss repair, pacing and lane cap, less CPU on small routers), then **tcp** (`-connect`), **ws** (`-connect-ws`), **wss** (`-connect-wss`, TLS in the tool, port 8443 by convention); `-transport udp|tcp|ws|wss|auto` forces or ranks them (`auto` falls back after two failed connects and probes back, section 5b). A session can mix UDP and TCP lanes (`-lanes-udp K`). The server listens on any of them at once (`-listen`, `-listen-udp`, `-listen-ws`, `-listen-wss`). Relay mode (channels, `-peers`) is in UDP2NLANE-RELAY.md.

## 2. Wire format and handshake
- Frame: `len u16` (bits 0-13 length, **bit 15 = fast path**, **bit 14 = a channel byte follows**) + `seq u32` (fast-path frames carry no sequence
  number: they have no reorder wait) + [channel u8] + payload. Channel 0 (absent) = the local WireGuard, today's behaviour; channels 1..255 are
  relay mode (static routes 1..63 from the `-peers` table, dynamic device channels 64..255; a channel with no route is dropped and counted). Datagrams over 16,383 bytes are refused (`oversize` counter). Overhead 6 bytes per datagram (~0.4%).
- Handshake **U2N4** (identities like WireGuard keys; no pre-shared secret, `-psk` is gone). Every end has an Ed25519 key pair: `udp2nlane genkey > private`,
  `udp2nlane pubkey < private`. Per lane: the server sends magic + a fresh 32-byte challenge; the client answers with its public key, session id,
  lane index/count, a nonce and a signature over (challenge, its public key, session id, lane, count, nonce); the server looks the public key up in
  its `-peers` file (a `site NAME PUBLICKEY [rate MBIT] [intake MS]` line per allowed client; the file is re-read when it changes, so sites can be added
  or revoked without a restart), verifies, and answers with the epoch and **its own signature over the transcript**; the client checks it against
  `-server-key` and refuses a server that is not the holder of that key. A lane of another public key cannot join a session. The lanes still carry WireGuard
  ciphertext untouched: there is no data-plane crypto in the tool, the handshake only decides who may open lanes.
  Client: `-key-file PRIVATE -server-key SERVER_PUBLIC`; server: `-key-file PRIVATE -peers FILE`.
- Sessions expire after `-session-idle` (24 h) with no live lane. Keys: `-key-file`, `-server-key`, `-peers` (section 2).
- **UDP lanes** use their own handshake (stateless cookie, ephemeral X25519, SipHash tag per datagram, 0.0.52: UDPLANE section 21) inside the same identities; the TCP-lane wire is unchanged.
- Per TCP lane: `TCP_CONGESTION bbr`, `TCP_NODELAY`, `TCP_NOTSENT_LOWAT`, `TCP_USER_TIMEOUT 5 s`, keepalive. Options are per socket, not system-wide.

## 3. How a datagram travels
1. **Intake** (UDP reader, `recvmmsg` batch 32). Datagrams <= 150 bytes (WireGuard keepalives, small interactive) take the **fast path**: sent
   at once on the two least loaded lanes (hedge; WireGuard's replay window drops the second copy), served first, never waiting for order.
2. Everything else enters the **intake queue** (`-intake-delay`, default 5 ms) with **CoDel** (RFC 8289: target = the flag, interval =
   max(100 ms, 5 x RTT)); the queue is the one place where latency is spent on purpose. A safety cap of 250 ms of the rate (or 16 MB) tail-drops.
3. The dispatcher takes the head, passes the **token bucket** (`-rate-total`, one bucket for all lanes, 5 ms deep) and queues the frame on
   the lane with the lowest **score** = queue depth + `-lane-weight` x (the lane's retransmitted share over 3 s relative to the median, capped at 20).
   Dead and resting lanes are skipped. A lane's queue is capped in time (`-queue-ms`).
4. The **receiver** keeps out-of-order frames in a ring (grows with the packet rate: 0.5 s of packets, 8192..65,536 slots; `-hold` overrides) and
   delivers in order. A gap is skipped only after `-wait` (default clamp(8 x RTT, 500 ms, 1 s)); a frame arriving after its gap was skipped is
   dropped (the inner TCP never sees reordering or duplicates, a late frame counts as the loss it was).

## 4. The recipe and what each flag adapts
Defaults are the reference recipe (values in **bold** are the defaults of 0.0.55 read from `main.rs`: `-lanes 4`, `-stats 10s`, `-wait 500ms` before the RTT rule, `-threads 1`); **`-rate-total MBIT` is the only line-specific setting** (default 0 = no bucket). `1`/`0` switch a piece on/off.

| Flag (default) | What it adapts to | Measured effect |
|---|---|---|
| `-rate-total 520` (off) | the line's usable rate; bucket at the intake so weak lanes' share moves to the others | removes the 2-3 s upload collapses of equal per-lane caps |
| `-intake-delay 5` | CoDel queue = the latency budget (policy, set by the maintainer) | full-size ping under load 52 -> 23-27 ms |
| `-queue-ms 25` | per-lane queue = 25 ms of the lane's *delivery rate* (EWMA of `tcpi_delivery_rate`, never above the pacing rate), 4..1024 frames | portable across line speeds |
| `-lowat-ms 4` | `TCP_NOTSENT_LOWAT` = 4 ms of the lane rate, 4..256 KB, re-applied when the rate moves > 25% | |
| `-rtt-auto 1` | reorder wait = clamp(8 x RTT, 500 ms, 1 s); CoDel interval = max(100 ms, 5 x RTT). The 500 ms floor must stay above BBR ProbeRTT stalls (200-290 ms): a 200 ms floor caused skips and slow single streams | |
| `-lane-rest 1` | BBR ProbeRTT: every ~10 s a lane drops to cwnd 4 for ~200 ms. The min-RTT timer is readable (`TCP_CC_INFO`); the lane **rests** (no new frames) across it, one lane at a time | p99 one-way delay 194 -> 40 ms (netns); worst ping per run 150-260 -> 44-140 ms (link) |
| `-lane-redial 1` (client) | a lane whose retransmitted share over 3 s is > 1% and > 3x the others' median twice in a row is closed with a reset and dialled again from a new source port (<= 10/min, 5 s cooldown) | netns: 3% on one lane gone in ~3 s |
| `-lane-weight 16` | traffic leaves a degrading lane before re-dial fires | netns: p50 back to the clean value with weight alone |
| `-lossless 1` | per-lane ring of written frames trimmed by `tcpi_bytes_acked`; replayed on lane death | hard kill: 0 lost |
| `-epoch 1` | server restart detection (section 2) | restart under load: 100% delivered |
| `-rate-auto MIN:MAX` (off) | the bucket follows the lanes' retransmitted share (500 ms steps, +2%/+5% of MAX, x0.85/x0.95) with `-loss-target` | a **limiter**, not a tuner: use MAX = the known-good rate; on a lossy line below the loss floor it keeps cutting (S12: upload 261-273). Redesign (v4, delay signal) is open |
| `-pacing-total MBIT` (off) | SO_MAX_PACING_RATE per lane = total/lanes | the old way to cap; hurts with the bucket (S10: dropped) |
| `-threads N` (**1**) | tokio worker threads. On the real link one worker cost 15-17 us per received packet (S17) against 20-33 with two and 25-45 with one per core, and it holds 470+ Mbit with ~30% headroom (470 Mbit = 41,000 pkt/s = ~0.7 of one core on the receiving end). Use 2 above about 500 Mbit or on a relay that serves several sites at once | -30..-60% CPU |
| `-connect-udp H:P` / `-listen-udp A` (off) | UDP lanes (section 5d); `-lanes-udp K` mixes K UDP lanes with TCP ones | no kernel TCP per lane, own repair: 5d |
| `-cap-rule 4` (**4**), `-lane-cap 1` | the per-lane send-rate cap of UDP lanes: delay cut only when the lane is the bottleneck, floor = max(5 Mbit, 0.5 x best delivery rate), floor rises only through an unlimited slot or a drain probe (0.0.55) | cap OFF gave 257 against 373 Mbit on the 5G router; keep ON |
| `-lane-gather-us 1000` (**1000**), `-lane-gro 1`, `-udp-gso 1` | gather window of the UDP sender, GRO on the lane socket, GSO towards WireGuard | gather: p95 +2.4 ms against +4.0 without (5d-i); GRO/GSO halve the router CPU |
| `-metrics 127.0.0.1:P`, `-device-forward`, `-listen-chan K:PORT[:HOST:WGPORT]` | metrics endpoint; relay-mode client options (RELAY.md) | |
| `-transport`, `-probe-s 60`, `-behind-proxy 1`, `-tls-cert/-key/-pin/-ca` | transport choice, fallback probe, reverse-proxy mode, TLS (5b) | |
| `-udpbuf-ms`, `-udpbuf`, `-hold`, `-wait`, `-queue`, `-lowat`, `-fast 150`, `-hedge`, `-batch 32`, `-lanes 4`, `-cc bbr`, `-user-timeout 5000`, `-session-idle`, `-poll`, `-stats` | plain settings; `-udpbuf-ms` only with the intake queue off | |

Not adaptive on purpose: lane count, fast threshold, hedge, batch, user timeout (protocol/host properties); the intake target (policy).

## 5. Limits (known, 0.0.55)
- No flow fairness (traffic is encrypted): shape inside WireGuard (CAKE/fq_codel before encryption) if needed.
- A black-holed TCP lane costs its in-flight bytes (~1.5 MB): they are replayed after the 5 s detection, later than the reorder wait, so they arrive late and are dropped. A re-dial costs a few hundred packets (0.015 %) despite `-lossless` (open). UDP lanes repair instead (5d).
- `-rate-auto` is a limiter only. Rate must be set per line (`-rate-total`).
- Fast-path frames bypass CoDel and the bucket (counted); a TCP lane queue of >= 2048 frames drops further fast frames (`fast_drop`).
- **The p95 "open number" of 8-stream download is closed:** TCP and UDP lanes hold p95 within the maintainer's bar in the neighbouring controls (loaded p50 within 5 ms of plain WireGuard, p95 not more than 10 ms worse; UDPLANE 22). Peak-hour verification of 0.0.55 is still a test (test 2 at peak, job 81).
- **Standing queue shared with other flows (known, 0.0.55 / 0.0.56 items):** with cross traffic through the same bottleneck the UDP lanes get little (job 82: 33 Mbit at p50 274 ms against 154 Mbit for TCP lanes). 0.0.55 removed the stale-floor blind spot of the cap; the shared-cut and the restore/loss-only cap mask (`U2N_CAPX`, 0.0.56 default 464) are the open levers, judged by the 0.0.56 final tests.
- **Reordering above ~5 %** is read as loss (5d-ii: 10 % reorder 58 Mbit, 25 % 17 Mbit); the packet threshold does not adapt to late arrivals yet.
- **UDP-policed paths:** the site-a-to-site-c link polices UDP upload to ~58 Mbit (5d-iii); UDP lanes cannot carry it and the policer is not detected: use TCP lanes there (section 9). A rate-flat-upstream detector is a later item.
- Router CPU: on the MT7981B the lane costs 1.7x plain WireGuard per Mbit (duplex ceiling ~250-265 Mbit); user space is at its limit, eBPF is the post-v0.1 item (5c).
- Linux only (TCP_INFO offsets are hard-coded for kernel 6.x/7.0: unacked 24, rtt 68, cwnd 80, total_retrans 100, pacing 104, bytes_acked 120, notsent 144, delivery 160, bytes_sent 200, bytes_retrans 208).

## 5c. v0.1 improvement list (decided, not started)
- **eBPF in-kernel data path** for the UDP lane (maintainer decision 2026-11-08): the third tier after the user-space hot-path rewrite and hardware; goes into the v0.1 improvement plan, not before. Rationale and numbers: UDPLANE section 18g (the kernel path, lane UDP rx, loopback and WireGuard, dominates the router's CPU).
- Other items that wait for v0.1: AF_XDP on the lane socket, FEC (step 5), blocked-UDP fallback (step 6).

## 5a. Metrics endpoint (`-metrics 127.0.0.1:PORT`, v0.0.28)
Prometheus text format over plain HTTP at `/metrics`, served by its own task from the sessions' atomics (nothing on the packet path waits for it); bind it to loopback unless a
scraper on another host needs it. 69 families: the session counters of the stats line (`udp2nlane_delivered_total`, `_reordered_`, `_late_`, `_skipped_`, `_resets_`,
`_redials_`, `_lane_rests_*`, `_rate_bucket_mbit` ...), two histograms (`udp2nlane_hold_seconds` = time in the reorder buffer, `udp2nlane_intake_sojourn_seconds`;
buckets 1, 2, 5, 10, 20, 50, 100, 200, 500 ms; no `_sum`), per-lane gauges and counters labelled `session`, `site` (relay), `lane` and the local TCP `port`
(`udp2nlane_lane_rtt_seconds`, `_cwnd_segments`, `_ca_state`, `_queue_frames`, `_resting`, `_sent_bytes_total`, `_retransmitted_bytes_total`, `_delivery_bytes_per_second` ...), and in
relay mode `udp2nlane_relay_*` counters and `udp2nlane_site_info{site,addr,rate_mbit}` (addr = the public address of the site's newest lane connection; value 1 = connected).
The lab reads this endpoint (udp2nlane >= 0.0.28) instead of parsing the stats line. `tests/netns/metrics_test.py` checks the format.

## 5b. Lane transports (v0.0.33 ws, v0.0.34 wss, v0.0.35 auto fallback and `-behind-proxy`; see UDP2NLANE-TRANSPORTS.md)
`-listen-ws ADDR` (server, in addition to `-listen`) accepts lanes as WebSocket connections (RFC 6455, HTTP/1.1 Upgrade on `/u2n`, anything else gets a plain 404; at most 64 handshakes per source address per 10 s);
`-connect-ws HOST:PORT` (client) makes every lane a WebSocket. The U2N4 handshake runs inside the stream, so identities, epoch, takeover, lossless replay and the reorder buffer are unchanged; a session may mix tcp and ws lanes on the server.
Each write of the lane writer (up to ~14 KB of frames) is one binary message; the client masks with one random key per message (8-byte words); a ping is sent on a lane that carried nothing for 30 s; pings from the peer are answered.
The lossless ring's byte offsets count the WebSocket bytes actually written (headers, pongs, pings), so replay after a lane loss stays exact.
Tested (`tests/netns/ws_test.sh`, 120,000 packets at 20 kpps, 4 lanes): direct, through a real caddy reverse proxy, and with a hard RST of lane 0 through the proxy: all delivered, skipped 0, replayed duplicates dropped (113); the proxy adds about 0.3 ms to the median.
`-listen-wss ADDR` / `-connect-wss HOST:PORT` (v0.0.34) carry the same WebSocket inside TLS (rustls, ring provider, no C build). The server uses `-tls-cert`/`-tls-key` (PEM), or generates a self-signed certificate next to the key file (`<key-file>.tls.crt/.key`, kept, so the pin survives restarts) and prints its SHA-256 at start (`[tls] ... -tls-pin HEX`).
The client needs `-tls-pin HEX` (self-signed) or `-tls-ca FILE`; a wrong pin connects nothing. TLS only makes the lane pass as HTTPS: the Ed25519 handshake inside still decides who gets in. Lossless offsets on wss are socket bytes (a counter under TLS), so replay stays exact.
Fault suite over wss (2026-11-08, 0.0.55dev, `FAULT_TRANSPORT=wss faults.sh`; `tests/netns/wss-wrap.sh` turns the scripts' `-listen` / `-connect` into `-listen-wss` / `-connect-wss` on port + 1000 with a lab certificate and its pin, no source hook): **all 9 checks PASS** (lane kill 120000/120000 skipped 0; black hole 519194/520000; server restart 69984/70016; client restart 67272/70013; wrap 30016/30016; identities; static routes 3000/3000; metrics; device ports and roaming).
Tested (`tests/netns/wss_test.sh`): direct 120,000/120,000, wrong pin = no connection, RST of lane 0 = 120,000/120,000 with 121 replayed duplicates dropped, skipped 0.
`-transport auto` (v0.0.35, client; give any of `-connect`, `-connect-ws`, `-connect-wss`): the session starts on the lowest transport that has an address; two failed connects within 10 s (or a lane that dies within 5 s of connecting, twice) move the whole session to the next one (connect and handshake steps time out after 4 s in this mode).
One probe task tries the next better transport 60 s after the fallback, then 2, 4, 8 and 10 min (a switch up that fails within 2 min does not reset the interval); a probe is a connect, TLS, upgrade and the server's challenge, nothing is sent, so no lane is taken over. On success the lanes are moved back one by one. Events are logged as `[transport] ...`; each lane's current transport is `tr=` in the stats line and `udp2nlane_lane_transport{lane,transport,proxied}` in the metrics.
`-behind-proxy 1` skips TCP_CONGESTION, SO_MAX_PACING_RATE and TCP_NOTSENT_LOWAT and turns off the rules that read or steer the path through the socket (lane re-dial by share, rest, weight, lowat/queue sizing, rate-auto); loss of a lane, epoch, lossless replay and the reorder buffer stay. Not yet measured through a TLS-terminating proxy.
`udp2nlane_lane_ws_overhead_bytes_total` counts what the framing added (message headers, masks, pings, pongs; for wss also the TLS records).
Tested (`tests/netns/fallback_test.sh`, isolated netns, 20 kpps): tcp port dropped -> ws; ws dropped too -> wss; both released -> back to ws, then tcp; the server received 20,000 frames/s in every phase. `faults.sh` passes 9/9 on tcp and, with `FAULT_TRANSPORT=ws`, 9/9 over ws lanes.

## 5d. UDP lanes (v0.0.37 to v0.0.51; designs and measurements in UDP2NLANE-UDPLANE.md, -REPAIR-DESIGN.md, -STEP4-DESIGN.md, -HOTPATH-DESIGN.md)
A lane can be carried in UDP datagrams instead of a TCP connection: no kernel TCP, so no per-flow limits and less kernel CPU; the tool repairs loss itself, paces itself and plugs into the same scheduler, bucket and reorder buffer. Server: `-listen-udp ADDR` (next to `-listen`); client: `-connect-udp ADDR` (UDP only when no `-transport` is given), `-transport udp|auto` (auto: udp > tcp > ws > wss with probe-back, needs the other addresses), `-lanes-udp K` (K of N lanes on UDP, the rest TCP, with both addresses). Defaults that matter (all behind flags, all adaptive where the maintainer's rule asks): `-lane-gro 1` (UDP_GRO on the lane sockets), `-udp-gso 1` (GSO into the local WireGuard socket, falls back by itself), `-lane-gso 0` (GSO on the lane's own sends, off), `-lane-gather-us 1000` (a flowing thin lane waits up to min(1000 us, 7 datagrams at its rate); off above 16 kpps per lane; 0 = off), `-lane-cap 1` (per-lane send-rate caps, the session bucket = the sum of the caps; `-cap-rule 2`: cut on loss only with a delay rise or above 10 %, fast climb back after loss cuts; 0 = the 0.0.50 rule, 1 = fast climb after any cut), `-lane-retx-cap 0` (no cap on retransmits; a capped frame stalls the session), `-lane-redial` and `-lane-weight` work on UDP lanes (lane loss share) and a lane re-dialed 3 times within 5 minutes without cure is parked for 10 minutes. Wire: `type|token|pn|flags|[ack block 40 bytes: largest pn, ack delay, 256-bit window]|frames`; both ends must run the same 0.0.4x (the ack block and the skip notice, control channel 255, changed the format). Repair: per-lane inflight store, loss judged by packet threshold 3 / time threshold 9/8 rtt / the 256-bit window, retransmission on another lane (two attempts, not older than half the reorder wait), probe timeout for tail loss, hand-over to the other lanes when a connection ends, a skip notice for frames given up. Metrics: `udp2nlane_lane_udp_*` (lost, retx, pto, slid, handed_over, ack jumps, inflight), `udp2nlane_lane_cap_*`, `udp2nlane_late_after_skip_*`, `udp2nlane_skip_notices_*`, `udp2nlane_redial_parked_total`. Measured (UDPLANE 18-20, REPAIR-DESIGN, STEP4-DESIGN): x86 netns 1 % loss per direction 200 Mbit paced: 200 Mbit (plain WireGuard 5, without repair 2); 8 streams 200; one lane at 30 % loss 210; the cap holds a 100 Mbit link at 87-89 Mbit with a loaded ping of 29 instead of 161 ms; real link site-a<->vps-a off-peak (U1): within 3 % of the TCP lanes in speed, +2 ms at the loaded p50; router site-b (MT7981B, 2 lanes): 1.7x plain WireGuard CPU per Mbit duplex, 16 us per datagram, ceiling about 250-265 Mbit duplex (the CPU gate is closed, hot-path rewrite and eBPF go to the v0.1 plan).

**5d-iii. Site-a to site-c (198.51.100.20), lean run (job 56, 2026-11-09 05:03-05:17, 0.0.55).** R-tcp | U | R-tcp, 4 lanes, `-rate-total 520`, 2 x 15 s per cell (3 s omitted), ICMP loss to the host 0 % before and after every one of the 24 runs (none line-limited). Mbit (loaded p50 ms, idle 21-22):

| arm | up 1 stream | down 1 | up 8 | down 8 |
|---|---|---|---|---|
| R-tcp #1 | 464 / 470 (19.8) | 461 / 471 (20.2) | 471 / 470 (19.6) | 466 / 473 (20.4) |
| U (UDP lanes, cap rule 4 default) | **58 / 57** (19.7) | 362 / 343 (21.2) | **46 / 57** (20.0) | 326 / 349 (21.2) |
| R-tcp #2 | 466 / 464 (19.7) | 466 / 475 (20.1) | 466 / 457 (19.7) | 470 / 465 (20.0) |

The two TCP-lane arms agree within 2 %, so the link did not move between arms. **UDP lanes upstream are held to the link's ~58 Mbit UDP upload police, independent of the number of streams (46-58): the per-lane cap and the repair do not get around a policer that drops UDP above its rate, they only stay at it (5-7 retransmits per 15 s run at 1 stream, 110-401 at 8 streams, full-size ping p95 99-539 ms). Downstream the UDP lanes carry 326-362 Mbit, 25-30 % below the TCP lanes** (repair retransmits 3-230 per run, p95 up to 440 ms at 8 streams). Consequence: on this link the TCP tier is the working one (464-475 Mbit both ways at the idle RTT), and the UDP tier is only useful where no policer sits on UDP; `-transport auto` must therefore not rank UDP above TCP by default on a path with an unknown policer, and the tool has no way yet to detect a rate-flat upstream (a delivery rate pinned at one value while loss stays high, whatever the offered rate). **The UDP download shortfall (326-362 vs 457-475 Mbit) is not the police** (the police acts upstream only) and is **unexplained**: no cap trace of that arm exists (`CAPTRACE` was not set), so the developer can read it only from a rerun on 0.0.56 with `CAPTRACE=1`. The cap trace (floor / candidate / drains) was not captured in this run (`CAPTRACE=1` of bufexp2 exists since this run for the next one).
**5d-i. Intake cost of the lane at small rates (jobs 44, 2026-11-08, lab-vps netns, 1 stream paced 20 Mbit, 20 ms RTT, 30 s, 0.0.55dev).** Loaded ping p50 / p95 (ms): TCP lanes 20.9 / 21.4; UDP lanes with the gather at its default (`-lane-gather-us 1000`) 21.0 / 23.8; UDP lanes gather off 21.1 / 25.4. Goodput 20 Mbit in all three. So the median is the same as with TCP lanes (0.9-1.1 ms over the 20 ms of netem, not the 1.7 ms seen on the router), and the UDP lane adds +2.4 ms at p95 with the gather and +4.0 ms without it: the gather helps the tail and stays on. What the run does not show: where the remaining 2.4 ms of p95 comes from (the ack timer 2 vs 5 ms arm was not part of job 44; open, no code change is indicated by these numbers, one candidate is the datagram-per-wakeup cost of the paced sender at 200-byte packets, to be measured with a trace before a spec goes to the lane code).
**5d-ii. Reorder baseline (job 45, 2026-11-08, 4 UDP lanes, 100 Mbit paced, 1 stream, 30 s, netem reorder on one lane, 0.0.55dev, cap rule 4).** Spurious retransmit counter `lane_udp_spurious_total` and goodput:

| netem reorder | goodput Mbit | loaded p50 / p95 ms | spurious retransmits | loss cuts of the cap | frames given up |
|---|---|---|---|---|---|
| none | 100 | 21.9 / 25.6 | 0 | 0 | 0 |
| 1 % (correlation 50 %) | 100 | 21.1 / 25.4 | 0 | 0 | 0 |
| 3 % (correlation 50 %) | 100 | 21.1 / 25.1 | 0 | 0 | 0 |
| 5 % (correlation 50 %) | 100 | 22.0 / 25.4 | 97 | 0 | 0 |
| 10 % (correlation 50 %) | 58 | 34.7 / 63.7 | 3,781 | 31 | 1 |
| 25 % (correlation 50 %) | 17 | 42.0 / 58.8 | 29,338 | 107 | 3,882 |

Reordering is read as loss: the spurious retransmits are the packet-threshold judgement firing on datagrams that were only late, each one feeding the loss cut of the lane cap, so goodput falls with the reorder rate (the case the maintainer's note "reorder is a repair case, not a cap case" describes: the threshold does not adapt on late arrivals yet). A 5 % screening on lab-vps (job 91b, 4 streams, 32 s) still held 409 Mbit (p50 87 ms) and 25 % again 16 Mbit with 25,190 spurious. The 1 / 3 / 5 % rows are job 58 (lab-vps, same setup, 2026-11-09): up to 5 % the repair does not hurt (100 Mbit, spurious 0 / 0 / 97); the cliff is between 5 and 10 %.

## 6. Counters (the `-stats` line, once per interval; per-lane block after `lanes:`)
`delivered reordered late (dropped, dup) skipped drops held fast_tx fast_rx wait oversize hold_hist (buckets <1,2,5,10,20,50,100,200,500,>=500 ms)
hold_max_ms overflow rate_blocked_ms iq_codel iq_cap iq_peak iq_hist rate_now rate_min rate_max rate_changes resets redials rests rest_ok
rest_bad rest_ms retx_segs retx_bytes cwnd4_ep cwnd4_max_ms loss_entries recov_entries fast_drop udp_out_drop chan_drop`; per lane: `up tx rx q wr wb busy rwnd sndl dr pr cw ua ca ns lp rb sb re`
(retransmitted share per lane = rb/sb). `lane_share` and `redial` lines are logged once per second. Healthy: `skipped 0`, `late 0`, `overflow 0`, `rest_bad` near 0, `udp_out_drop 0`.

## 7. Fault tests (v0.0.23; scripts `ns_loss.sh`, `kill_test.sh`, `ns_blackhole.sh`, `epoch_test.sh`, `restart_only.sh`, `client_restart.sh`)
| Test | Result |
|---|---|
| Hard lane kill (RST after 30k frames, 20k pps) | 120000/120000, skipped 0, max delay 2.6 ms |
| Black hole of one lane t=8..20 s, 20k pps | 99.8% delivered (the lane's in-flight 1.5 MB lost), lane declared dead at ~7 s, back 1 s after release |
| Server restart under 5k pps | 70016/70016, max delay 900 ms. **Bug found and fixed in v0.0.23**: replay data of the old session (lossless ring, parked frames, channels of unconnected lanes) was replayed into the new one: 38% delivered since v0.0.16 |
| Client restart (kill -9, back 0.5 s) | 67,520/70,013 = exactly the downtime; old session idles out |
| Sequence wrap (start 10,000 below 2^32) | 30016/30016, skipped 0 |
| Identities (v0.0.27): two sites with their own key pairs, a client whose public key is not listed, a client given the wrong server public key | 2016 + 2016 datagrams pass; unknown key 0, wrong server key 0 |
| Relay, static routes (v0.0.27, `relay_test.py`): site site-a <-> site site-b through the relay, two routes | 3000/3000 in order, 200/200 back, second route 100/100 |
| 3% loss on one lane from t=8 s, 60 s, 441 Mbit offered | p50 11.6 ms vs 11.4 clean; goodput equal; re-dial in ~3 s |
**Every recipe before v0.0.23 (including the reference recipe of all link sessions from S9 to S12, v0.0.16-v0.0.22) would have lost most of the traffic
for several seconds after a server restart under load** (`-lossless` and `-epoch` together replayed the old session's frames into the new one).
`tests/netns/faults.sh BIN` runs the eight tests (the six above, `relay_test.py`, `metrics_test.py`) (one PASS/FAIL line each, exit status 0 only if all pass) and is run on every tag;
on v0.0.22 it prints `FAIL 3 server restart under load: received 25320/70016`, on v0.0.23 all five PASS.
Unit tests: 10 (`cargo test --release`).

**24 h soak** (`lab/soak.py`, from 2026-11-07 08:52, v0.0.23, own tunnel soak0 / port 8199 / binary `/tmp/soak/soakd`, lab untouched): every minute both ends' counters
(delivered, skipped, late, resets, redials, rests, rest_ok/bad, overflow, udp_out_drop, fast_drop, retx, RSS, fds) and an idle ping, a 20 Mbit TCP load each way,
and at :00 every hour a 60 s up + 60 s down burst at full rate with a full-size ping; no load 19:00-21:30 (the tunnel and the counters stay up) or while a lab sweep holds
the lock.

## 8. Measured results (real link site-a<->vps-a, lab tunnels, WireGuard + iperf3 cubic, 15 s runs, 3 repeats, medians)
Full-size ping = 1200 bytes (no fast path); idle RTT 19.5-20 ms. Pass bar: p50 <= 30 ms, p95 <= 60 ms, >= 440 Mbit at 1 and 8 streams. Goal 25 ms.

| Date, hour | Session | Recipe | Mbit up1/down1/up8/down8 | Full-size p50/p95 ms (up1, down1, up8, down8) |
|---|---|---|---|---|
| 2026-11-07 03:57 | M1 | `-pacing-total 530` v0.0.9 (the old speed milestone) | 472/473/470/467 | 49/88, 52/86, 54/114, 56/68 |
| 2026-11-07 05:03 | M2 | U5 (bucket 520 + intake 5 + redial + lossless) | 461/455/465/467 | 23/51, 23/71, 26/65, 27/86 |
| 2026-11-07 05:59 | S10 | U5 + lane-rest | 472/431/474/474 | 23/35, 35/51, 26/50, 28/65 |
| 2026-11-07 06:21 | S11 | U5 + lane-rest (L) | 483/479/472/486 | 24/29, 24/30, 27/45, 27/69 |
| 2026-11-07 06:21 | S11 | L + time sizes (**reference recipe**) | 483/485/478/476 | 24/38, 24/35, 26/39, 27/58 |
| 2026-11-07 07:13 | M5 | reference recipe | 462/486/456/486 | 23/33, 23/27, 26/57, 26/63 |
| 2026-11-07 07:19 | M5 | 4 per-flow lanes (no tool) | 337/343/471/486 | 19/22, 20/21, 28/67, 50/109 |
| 2026-11-07 08:04 | S12 | reference + weight (line lossy 0.2-0.5% on all lanes) | 446/477/421/485 | 24/48, 25/44, 28/73, 27/54 |
### 8b. The site-c line (site-a <-> site-c, a lossier line; 2026-11-07 13:36-13:55, session i1, lab, WireGuard + iperf3 cubic, 15 s x 3, medians, idle RTT 22 ms)
Raw path (baseline, no tunnel): TCP BBR 510-530 Mbit both ways; TCP CUBIC 1 stream up 15 Mbit / down 97 (66-376), 8 streams up 94 / down 518; UDP down 0.02-0.05% loss to 518 Mbit, **UDP up (site-a -> site-c) is policed to ~60 Mbit** (56-89% loss at 133-532 Mbit offered); loaded latency 1200 B (8 cubic streams) up 22.9 ms, down 51.5.

| Setup | up 1 | down 1 | up 8 | down 8 | full-size p50/p95 ms: up1, down1, up8, down8 |
|---|---|---|---|---|---|
| reference recipe, `-rate-total 499` / `484` (0.0.31) | 383 | 422 | 435 | 432 | 36/90, 28/70, 59/98, 37/74 |
| same, second arm | 411 | 438 | 442 | 439 | 45/86, 29/57, 60/110, 35/78 |
| 4 per-flow lanes (no tool) | 19 | 287 | 57 | 473 | 143/286, 23/36, 184/419, 33/66 |
| 4 per-flow lanes, second arm | 18 | 301 | 53 | 471 | 20/23, 20/23, 240/429, 28/56 |

On this line the tool turns an unusable single stream (19 Mbit up) into 383-411 Mbit (x20) and the 8-stream upload from 55 to 435-442, and keeps the loaded latency at 36-60 ms where the per-flow lanes reach 143-240 ms.
**The maintainer's 25-30 ms goal is NOT met on this line's upload**: every lane retransmits 0.5-1.5% (a loss FLOOR on all lanes, not one weak connection), 41-42% of the 8-stream upload packets wait more than 20 ms in the reorder buffer, because every repair costs a full round trip (22 ms) for everything behind the lost segment. Download is at 28-37 ms (0.05-0.10% retransmission in that direction). The only levers on the upload are the TCP lanes' repair time (RACK/tail-loss probes already) and fewer stalls; a UDP lane with FEC would be the lever but **UDP toward this VM is policed to ~60 Mbit, so the site-c upload cannot use it**. Re-dial fired 7 times in 48 runs; the lane counters restart with the new connection, so this table does not prove a cure (the per-run lane_share lines are now recorded for that).
site-c VM CPU (2 vCPUs, VM-wide average): recipe 32-56% on uploads, 51-66% on downloads, per-flow 7-28% / 30-67%: never saturated (max 1.3 cores).

Reading: the reference recipe passes p50 everywhere (23-27 ms, the 25 ms goal at 1 stream; 26-27 at 8 streams) and >= 440 Mbit, and p95 in
most cells off-peak; a single stream gets 460-486 Mbit where per-flow lanes give 275-457. Small ping 17-19 ms. Peak-hour numbers: pending.

### 8c. ws lanes against wstunnel (W1, 2026-11-07 15:33-16:08, site-a <-> vps-a, 0.0.35, reference recipe + `-rate-total 520`, WireGuard + iperf3 cubic, 15 s x 3, medians)
Order R-tcp | R-ws | wstunnel (4 per-flow lanes, 4 MB buffers) | R-ws | R-tcp. Mbit/s, 1 stream up/down and 8 streams up/down; full-size ping p50/p95 ms with 8 streams; tool CPU per WireGuard packet (us, site-a / vps-a, tx+rx on the wgt interfaces).
| arm | 1 up | 1 down | 8 up | 8 down | ping 8 up | ping 8 down | CPU us/pkt (8 up) |
|---|---|---|---|---|---|---|---|
| R-tcp (1st / 2nd) | 419 / 412 | 483 / 477 | 394 / 411 | 483 / 481 | 31/84, 34/91 | 27/65, 28/73 | 4.7 / 13.1, 4.5 / 12.6 |
| R-ws (1st / 2nd) | 433 / 449 | 482 / 480 | 425 / 455 | 477 / 479 | 31/76, 54/91 | 28/81, 28/61 | 4.8 / 12.8, 3.9 / 11.6 |
| wstunnel | 50 | 478 | 119 | 487 | 514/1275 | 198/336 | 9.0 / 9.0 |
ws lanes are as fast, as low-latency and as cheap per packet as tcp lanes (the two R-ws arms bracket the wstunnel arm and agree with the R-tcp arms).
CPU per packet is compared at equal rate, i.e. on the download (the 8-stream upload of wstunnel carried only 119 Mbit, where fixed per-run cost over few packets inflates it): 1 stream 478 vs 483 Mbit, site-a 6.3 vs 6.3 us/pkt (equal), vps-a 7.1 vs 10.0 (wstunnel about 30% cheaper as the sender); 8 streams 487 vs 483 Mbit, site-a 8.7 vs 6.3 (ours cheaper), vps-a 10.0 vs 10.8 (equal). So: equal on site-a; on vps-a wstunnel is 0-30% cheaper at the same download rate; our sender side costs about 3 us/pkt more at 1 stream (open item below).
The upload numbers are those of a lossy afternoon line: our own upload sat at 410-450 against 471-486 in the morning, and FINDINGS has wstunnel at 492 off-peak. Read it as: on a lossy line wstunnel's per-flow upload collapses (50/119 Mbit) while the lanes hold about 95% of the clean number. The loaded ping numbers (514/1275 up, 198/336 down) stand: wstunnel has no bucket and no CoDel.
Open item (router round, not now): sender-side CPU at 1 stream, where do the extra ~3 us/pkt go (tcp_info polling cadence, bucket wakeups, lane poll)? The router is mostly a sender.
Framing overhead of ws (client to server, masked, 20 kpps, 4 lanes, loopback): 1.41 bytes per data frame = 0.10% with 1380-byte payloads, 1.54 bytes = 0.75% with 200-byte payloads (many frames share one message; the server direction has no mask, 4 bytes less per message).
Reference from FINDINGS: wstunnel 4 lanes 492 / 485 at about 220 ms loaded ping; today's download matches. wss against wstunnel's TLS mode follows (R-wss | WST-tls | R-wss | R-tcp).


### 8d. wss against wstunnel TLS, and -behind-proxy through caddy (W2, 2026-11-07 16:17-16:38, site-a <-> vps-a, 0.0.35, same method as 8c)
Order R-wss | WST-tls (wstunnel wss://, embedded self-signed certificate, 4 per-flow lanes, 4 MB buffers) | R-wss | R-tcp (control). R-wss = `-connect-wss vps-a:8443 -tls-pin` with the fixed lab certificate.
| arm | 1 up | 1 down | 8 up | 8 down | ping 8 up p50/p95 | ping 8 down p50/p95 |
|---|---|---|---|---|---|---|
| R-wss (1st / 2nd) | 456 / 452 | 475 / 478 | 457 / 435 | 481 / 480 | 30/65, 29/75 | 32/56, 32/57 |
| WST-tls | 4 | 437 | 103 | 477 | 1407/6087 | 245/610 |
| R-tcp | 458 | 481 | 445 | 485 | 29/63 | 31/57 |
wss holds the tcp numbers; TLS costs about 10-15% CPU per packet on the download side (site-a 11.7-12.7 vs 10.4-11.8, vps-a 11.1-11.6 vs 9.4-10.0) and nothing visible on the upload at site-a. wstunnel in TLS mode is worse than its plain mode on this line: 1-stream upload 4 Mbit, 8-stream loaded ping 1.4 s up / 245 ms down. Absolute us/pkt in this session are about twice those of 8c for the same R-tcp arm (the soaks were back up, idle for the lab), so compare only inside one session.
`-behind-proxy 1` through a TLS-terminating proxy (`tests/netns/behind_proxy_test.sh`, loopback, caddy 2.8.4 with the lab certificate, 20 kpps x 1380 B, 6 s, 4 lanes): direct wss 120,000/120,000 p50 1.9 ms; caddy + `-behind-proxy 1` on both ends 120,000/120,000 p50 2.0 ms (max 17.6 ms in this run); caddy with the rules on 120,000/120,000 p50 2.0 ms. Tool CPU ticks client/server 122/142 direct, 118/134 behind caddy; caddy itself used 171 ticks, more than the tool's server side. Rules-off mode works; the proxy hop costs +0.1 ms median and about the CPU of the tool again. Not yet measured on the real link (caddy would have to run on vps-a).

## 9. Deployment recipe for v0.1 (decided 2026-11-09)
**Site-a to site-c (or any path with a UDP upload police): TCP lanes.** `client -listen 127.0.0.1:PORT -connect HOST:PORT -lanes 4 -key-file K -server-key PUB -lowat 65536 -fast 150 -batch 32 -hedge 1 -rate-total 520`, the server with the same flags and `-listen`. Measured on the real link (5d-iii): 457-475 Mbit up and down, 1 and 8 streams, loaded p50 ~20 ms against an idle 21-22 ms. UDP lanes there are held to ~58 Mbit upstream and lose 25-30 % downstream, so they are not used on that link. UDP lanes stay an option for paths without a UDP police (the router and the netns results in UDPLANE.md); a detector for a rate-flat upstream (delivery rate pinned while loss stays high) is a later item. Behind a reverse proxy use ws / wss with `-behind-proxy 1` (5b).

**Site-a (fibre ~520 Mbit) to the relay: 4 UDP lanes, TCP lanes as the fallback. PENDING THE MAINTAINER'S LANE-TYPE CALL (UDP lanes or TCP lanes at site-a); nothing here is deployed.** UDP: `client -listen 127.0.0.1:PORT -connect-udp RELAY:8312 -lanes 4 -key-file K -server-key PUB -lowat 65536 -fast 150 -batch 32 -hedge 1 -rate-total 520`, server `-listen-udp 0.0.0.0:8312` (+ `-listen` for the TCP fallback), lane cap rule 4 (the default of 0.0.55), intake queue at its default (`-intake-delay 5`, CoDel target 5 ms). Reference rate `-rate-total 520` is specific to this line and must be re-derived on any other. Expected (U1b, 0.0.51, 2026-11-08, 15 s cells, medians, off-peak): up 412-434 / down 484-487 Mbit on 1 stream, 442-450 / 440-486 on 8 streams, loaded p50 within 1-2 ms of TCP lanes; UDP uploads beat TCP lanes by 5-14 % (the ISP line loses 1.2-1.6 % per lane). Known weak cases: a standing queue shared with other flows (job 82: 33 Mbit, p50 274 ms, TCP lanes 154) and reorder above 5 % (5d-ii). **Fallback:** the same command with `-connect HOST:8311` (TCP lanes, 4 lanes, same flags) takes over by restarting the client; `-transport auto` with both `-connect-udp` and `-connect` starts on UDP and falls back to TCP after two failed connects (and probes back), but a UDP path that connects and then underperforms (a police, a standing queue) is not a failed connect, so the switch for degradation is an operator or watchdog action, triggered by the alerts of the monitoring plan (section 10).
**site-b (MT7981B router on the maintainer's 5G): 2 UDP lanes, cap ON, data budget.** Router: `udp2nlane client -listen 127.0.0.1:3411 -connect-udp RELAY:8312 -lanes 2 -threads 1 -hedge 0 -metrics 127.0.0.1:9100 -key-file /etc/udp2nlane/router.key -server-key PUB` (aarch64 static build, 2 lanes cost the same per Mbit as 4), server side with its cap on (rule 4, never `-cap-rule 0`: cap off gave 257 against 373 Mbit). Expected (acceptance round 2026-11-08 16:05, 0.0.53): 8-stream down 373 Mbit against plain WireGuard 368-378 in the same minutes, loaded p50 49 ms against ~50 plain, 1-stream down 89 (plain median 87), duplex 186 down / 25 up; CPU 0.34 net %/Mbit = 1.7x plain WireGuard, duplex ceiling ~250-265 Mbit on this SoC. **Caveat:** the later formal round 80 (0.0.55) read 1-stream down 50 / 66 against plain 129 and is suspect (the server it started did not carry the session), so the 0.0.53 numbers stand until a repeat with the server trace. Data budget: 200 GB total, 20 GB/day on the 5G; the UDP lane adds ~1.5 % per datagram of header and retransmits plus the repair traffic, so budget a test day at the full line rate at ~15 GB per 10 minutes of 200 Mbit (the daily ledger guard of `dataledger.sh` stays at 17 GB). The bar for site-b: p50 within 5 ms of plain WireGuard in the neighbouring controls, p95 at most 10 ms worse (UDPLANE 22).

## 10. Monitoring plan (draft 2026-11-09, NOT installed; replaces the retired wglane1-4 monitors, which the maintainer said to rebuild only once satisfied with udp2nlane)
**Source.** Every production end runs `-metrics 127.0.0.1:PORT` (the relay, each site client). A scraper on the monitor host reads each endpoint every 15 s through the control-plane WireGuard (wgold0, or a local port-forward over ssh), never through a public port (hard rule: site-a and site-b open no WAN port; the relay's metrics stay on loopback). It stores one JSON row per site per minute in `(lab record)` with the same field names the soak rows already use (`soak_udp.py` `tool_state`: udp_lost, udp_retx, spurious, udp_pto, skipped_total, late_*, cap_mbit, cap_floor_ms, cap_cand_ms, lane_parked, redials, parked), so the UI's soak view reads it unchanged (`ui/rel-api.mjs` soakData, kind `monitor`).
**What the soak scripts must become.** `soak.py`, `soak_udp.py` and `relay_soak.py` today build their own tunnel and push 20 Mbit plus hourly bursts through it. As monitors they: (1) attach to the production metrics endpoints and stop building tunnels or starting the tool; (2) drop the hourly full-rate bursts and the 20 Mbit load (production traffic is the load; a light probe stays: one 1200-byte ping through the tunnel every 5 s to the far WireGuard address, to get a loaded p50 that is the user's real one); (3) keep `/tmp/soak.pause` and the lab lock out of it (they read, they do not compete with lab runs); (4) write rows only, no teardown or `pkill` of anything.
**The five alerts** (all per site, on a 5-minute window unless stated; thresholds from the runs so far, to be re-derived after a week of production data):
| alert | metric / probe | fires when | why that number |
|---|---|---|---|
| loaded p50 | the 5 s ping through the tunnel, p50 of the window while `rate_now` (delivered bytes) is above 20 Mbit | more than 5 ms above the same site's p50 over the last 24 h at the same load class | the maintainer's bar (UDPLANE 22): p50 within 5 ms of plain WireGuard; plain control from the idle p50 of the same hour |
| stalls | `udp2nlane_delivered_total` rate and `udp2nlane_hold_max_seconds` | delivered rate 0 for 5 s while a lane is up, or `hold_max` above 0.5 s on 3 of 5 samples | a stall is silence with lanes up; the reorder wait is at least 0.5 s by design, above it the receiver is blocked |
| re-dials | `udp2nlane_redials_total` increase | 3 or more in 5 minutes on one site | the re-dial rule itself parks a lane at 3 in 5 minutes; alert on the cause before the park |
| parks | `udp2nlane_redial_parked_total` increase, or `udp2nlane_lane_redial_parked` = 1 on any lane | any park | a parked lane is a lane lost for 10 minutes; for the 2-lane router that halves it |
| skips | `udp2nlane_skipped_total` increase (and `udp2nlane_late_after_skip_*` to tell too-late from never) | more than 50 in a minute, or any skip while the link's ICMP loss to the relay is 0 | healthy is 0; a lossy line gave 5-31 per 15 s arm (UDPLANE 21), so a floor of a few is normal and a burst is not |
**Actions (operator or watchdog, never automatic restarts in the first month):** stalls or repeated parks on UDP lanes: restart the client on TCP lanes (section 9 fallback); skips with ICMP loss: line problem, no action; p50 alert alone: look at the cap trace (`lane_cap_*`) before touching anything. **Dashboard:** a "monitor" kind in the soak view with the five alert series as panels plus the per-lane cap/floor panels that the UDP soak tab has; the progress board's panel shows the alert state of each site. **Not covered yet:** the relay-to-site direction for sites behind CGNAT whose metrics endpoint is only reachable through the lanes themselves (the control-plane WireGuard is the transport for that scrape; it must not depend on the tunnel being monitored).
