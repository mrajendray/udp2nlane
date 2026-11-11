# Real link measurements

Real-link measurements: WireGuard + iperf3 CUBIC through the tool over internet paths (a ~520 Mbit fibre line with a lossy uplink to a VPS, and a lossier line to a data-centre host). Sites are named site-a, site-b, site-c, vps-a.

Extracted from the design notes; each block names its source. Numbers are as recorded at the time (versions, dates and setups in the headings); later versions may differ.

<!-- source: .agent/kb/UDP2NLANE.md -->
**5d-iii. Site-a to site-c (198.51.100.20), lean run (job 56, 2026-11-09 05:03-05:17, 0.0.55).** R-tcp | U | R-tcp, 4 lanes, `-rate-total 520`, 2 x 15 s per cell (3 s omitted), ICMP loss to the host 0 % before and after every one of the 24 runs (none line-limited). Mbit (loaded p50 ms, idle 21-22):

| arm | up 1 stream | down 1 | up 8 | down 8 |
|---|---|---|---|---|
| R-tcp #1 | 464 / 470 (19.8) | 461 / 471 (20.2) | 471 / 470 (19.6) | 466 / 473 (20.4) |
| U (UDP lanes, cap rule 4 default) | **58 / 57** (19.7) | 362 / 343 (21.2) | **46 / 57** (20.0) | 326 / 349 (21.2) |
| R-tcp #2 | 466 / 464 (19.7) | 466 / 475 (20.1) | 466 / 457 (19.7) | 470 / 465 (20.0) |

The two TCP-lane arms agree within 2 %, so the link did not move between arms. **UDP lanes upstream are held to the link's ~58 Mbit UDP upload police, independent of the number of streams (46-58): the per-lane cap and the repair do not get around a policer that drops UDP above its rate, they only stay at it (5-7 retransmits per 15 s run at 1 stream, 110-401 at 8 streams, full-size ping p95 99-539 ms). Downstream the UDP lanes carry 326-362 Mbit, 25-30 % below the TCP lanes** (repair retransmits 3-230 per run, p95 up to 440 ms at 8 streams). Consequence: on this link the TCP tier is the working one (464-475 Mbit both ways at the idle RTT), and the UDP tier is only useful where no policer sits on UDP; `-transport auto` must therefore not rank UDP above TCP by default on a path with an unknown policer, and the tool has no way yet to detect a rate-flat upstream (a delivery rate pinned at one value while loss stays high, whatever the offered rate). **The UDP download shortfall (326-362 vs 457-475 Mbit) is not the police** (the police acts upstream only) and is **unexplained**: no cap trace of that arm exists (`CAPTRACE` was not set), so the developer can read it only from a rerun on 0.0.56 with `CAPTRACE=1`. The cap trace (floor / candidate / drains) was not captured in this run (`CAPTRACE=1` of bufexp2 exists since this run for the next one).

<!-- source: .agent/kb/UDP2NLANE.md -->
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

<!-- source: .agent/kb/UDP2NLANE.md -->
## 8b. The site-c line (site-a <-> site-c, a lossier line; 2026-11-07 13:36-13:55, session i1, lab, WireGuard + iperf3 cubic, 15 s x 3, medians, idle RTT 22 ms)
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

<!-- source: .agent/kb/UDP2NLANE.md -->
## 8c. ws lanes against wstunnel (W1, 2026-11-07 15:33-16:08, site-a <-> vps-a, 0.0.35, reference recipe + `-rate-total 520`, WireGuard + iperf3 cubic, 15 s x 3, medians)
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

<!-- source: .agent/kb/UDP2NLANE.md -->
## 8d. wss against wstunnel TLS, and -behind-proxy through caddy (W2, 2026-11-07 16:17-16:38, site-a <-> vps-a, 0.0.35, same method as 8c)
Order R-wss | WST-tls (wstunnel wss://, embedded self-signed certificate, 4 per-flow lanes, 4 MB buffers) | R-wss | R-tcp (control). R-wss = `-connect-wss vps-a:8443 -tls-pin` with the fixed lab certificate.
| arm | 1 up | 1 down | 8 up | 8 down | ping 8 up p50/p95 | ping 8 down p50/p95 |
|---|---|---|---|---|---|---|
| R-wss (1st / 2nd) | 456 / 452 | 475 / 478 | 457 / 435 | 481 / 480 | 30/65, 29/75 | 32/56, 32/57 |
| WST-tls | 4 | 437 | 103 | 477 | 1407/6087 | 245/610 |
| R-tcp | 458 | 481 | 445 | 485 | 29/63 | 31/57 |
wss holds the tcp numbers; TLS costs about 10-15% CPU per packet on the download side (site-a 11.7-12.7 vs 10.4-11.8, vps-a 11.1-11.6 vs 9.4-10.0) and nothing visible on the upload at site-a. wstunnel in TLS mode is worse than its plain mode on this line: 1-stream upload 4 Mbit, 8-stream loaded ping 1.4 s up / 245 ms down. Absolute us/pkt in this session are about twice those of 8c for the same R-tcp arm (the soaks were back up, idle for the lab), so compare only inside one session.
`-behind-proxy 1` through a TLS-terminating proxy (`tests/netns/behind_proxy_test.sh`, loopback, caddy 2.8.4 with the lab certificate, 20 kpps x 1380 B, 6 s, 4 lanes): direct wss 120,000/120,000 p50 1.9 ms; caddy + `-behind-proxy 1` on both ends 120,000/120,000 p50 2.0 ms (max 17.6 ms in this run); caddy with the rules on 120,000/120,000 p50 2.0 ms. Tool CPU ticks client/server 122/142 direct, 118/134 behind caddy; caddy itself used 171 ticks, more than the tool's server side. Rules-off mode works; the proxy hop costs +0.1 ms median and about the CPU of the tool again. Not yet measured on the real link (caddy would have to run on vps-a).

<!-- source: .agent/kb/UDPLANE.md -->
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

<!-- source: .agent/kb/UDPLANE.md -->
## 21 (U1b, vps-a, 2026-11-08 19:30-20:06, udp2nlane-0.0.51)
Arms R-tcp | U (cap rule 2, default of 0.0.51) | U0 (cap rule 0) | U | U0 | R-tcp, 1 and 8 streams both ways, 3 x 15 s, ICMP loss to vps-a recorded before and after every run (5 of 72 runs saw a 10 % ping sample and are labelled LINE-LIMITED).
Medians Mbit (p50 ms): R-tcp #1 up1 388 / down1 483 / up8 396 / down8 484 (26.6 / 25.3 / 29.6 / 28.5); R-tcp #6 427 / 476 / 425 / 476 (23.7 / 23.7 / 33.9 / 27.2); U #2 412 / 487 / 450 / 486; U0 #3 434 / 487 / 445 / 478; U #4 427 / 484 / 442 / 442 (p95 229); U0 #5 421 / 487 / 445 / 440.
**Upload:** UDP lanes beat TCP lanes by 5-14 % at equal p50. Per UDP arm the lanes lose 18-26k of ~1.6M frames (1.2-1.6 %, every lane; the TCP lanes lose 0.8-1.4 %), repair recovers all but 5-31 (given up, each announced by a skip notice), the tail is the ISP queue and not the repair wait.
**Download:** equal on 1 stream (down1 484-487 vs 476-483) and on 8 streams in the first UDP pair (486/478 vs 484); in the second pair (arms 4 and 5) the 8-stream download fell to 440-442 Mbit with a clean line (p95 229 / 103 ms), both cap rules, 1-2 re-dials, and 268-1570 receiver skips per download cell: **downstream buffers, upstream drops** - the ISP queues the download (a standing queue of 230+ ms at peak), retransmits arrive one bloated RTT later, so the receiver's wait is not the cause (the wait flag stays off by default); the cure is the cap holding the sum of the lane rates at the delivered rate (rule 4, to be tested on this case: dl-queue item).
**Decision on FEC (maintainer's condition, 2026-11-08):** the line does not need it. At 1.2-1.6 % loss repair recovers all but 5-31 frames per arm, UDP uploads beat the TCP lanes by 5-14 % with equal p50, and FEC at 1 % loss would spend ~8 % of the bucket for nothing visible. FEC goes after 0.1, behind a flag, for other links.

## 22. Job 244: UDP lanes against TCP lanes, 8 streams down, site-a to site-c (2026-11-11 09:22-09:28, 0.0.59 tag build on both ends)
The path is the same ~520 Mbit home fibre line as the other site-a runs, to the site-c data-centre host (idle ICMP about 22 ms, 0 % loss before and after; the "400 Mbit" used for this run in an earlier note was wrong: the bucket is `-rate-total 520`, as in 5d-iii). Download only (the UDP police of 5d-iii acts on the upload). WireGuard + iperf3 cubic, 8 streams, 15 s cells (3 s omitted), 2 repetitions per arm, order plain | TCP lanes | UDP lanes | TCP lanes | UDP lanes, 4 lanes, `-lowat 65536 -fast 150 -batch 32 -hedge 1 -rate-total 520` on both ends. Path checks passed in every cell (lanes up, frames delivered). Sender counters are the server's, receiver counters the client's.
| arm | Mbit | full-size ping p50 / p95 ms (cells over 60 ms) | server retx frames | receiver late + dup | copies of retx | copies per frame received | real loss (udp_lost / frames received) | slid / pto | holds over 50 ms |
|---|---|---|---|---|---|---|---|---|---|
| plain, 4 tunnels | 270 / 278 | 21.3 / 24.6, 21.2 / 25.2 | - | - | - | - | - | - | - |
| TCP lanes | 464 / 462 | 30.4 / 45.7, 31.8 / 54.8 | - | 0 | - | 0 | - | - | 59 / 316 |
| UDP lanes, rep 1 | 367 | 48.1 / 99.4 (71 of 199) | 59,417 | 54,187 + 3,204 = 57,391 | 96.6 % | 8.3 % | 1,888 / 634,121 = 0.30 % | 10,488 / 211 | 2,385 |
| UDP lanes, rep 2 | 393 | 38.6 / 169 (37 of 195) | 19,841 | 17,910 + 280 = 18,190 | 91.7 % | 2.6 % | 908 / 677,970 = 0.13 % | 5,701 / 53 | 4,510 (one hold of 1,004 ms, 23 frames skipped) |
| TCP lanes | 456 / 458 | 32.2 / 58.5, 31.2 / 65.3 | - | 0 | - | 0 | - | - | 145 / 0 |
| UDP lanes, rep 3 | 358 | 39.0 / 88.9 (41 of 198) | 81,553 | 78,102 + 1,923 = 80,025 | 98.1 % | 11.7 % | 1,462 / 605,358 = 0.24 % | 9,578 / 313 | 552 |
| UDP lanes, rep 4 | 385 | 51.2 / 93.0 (63 of 196) | 58,295 | 54,561 + 2,105 = 56,666 | 97.2 % | 7.9 % | 1,612 / 662,889 = 0.24 % | 11,083 / 203 | 163 |
(Rows in run order; reps 1-2 are the first UDP arm, reps 3-4 the second; the two TCP-lane arms agree within 2 %.) Inner iperf3 TCP retransmits: plain 2,743-3,388, TCP lanes 29-34, UDP lanes 15-48.
Cap rule on the server: loss cuts 35 / 9 / 66 / 38, delay cuts 5 / 32 / 0 / 5; caps at the end summed 1.45 / 1.93 / 0.41 / 2.02 Gbit against the 520 Mbit bucket: released in three cells, held in the third UDP cell (413 Mbit, below which 358 was delivered; the cell with the most loss cuts and no delay cut).
Reading: UDP lanes carry 0.77-0.85 of TCP lanes on this download, the line's own loss is 0.1-0.3 % of the frames, 92-98 % of the retransmitted frames arrive as copies of frames already delivered, and the slid-out-of-window rule accounts for only 12-29 % of the retransmitted frames (5.7-11.1 thousand of 19.8-81.6 thousand); the rest comes from the probe rule (211, 53, 313, 203 probes, each of which judges up to 512 stored datagrams) and the packet and time thresholds, not separated by these counters. How much of the 70-100 Mbit gap to TCP lanes the copies explain is not separated either. The UDP download shortfall of earlier runs (326-362) is not the police and not a held cap in three of four cells.

## 23. Job 252: the spurious-fix builds against the tag build and TCP lanes, 8 streams down, site-a to site-c (2026-11-11 10:50-10:55, two passes of five cells)
Same line and method as section 22 (home fibre line to the site-c data-centre host, idle ping 20-22 ms, 0 % loss before and after, 4 lanes, `-lowat 65536 -fast 150 -batch 32 -hedge 1 -rate-total 520`, 8 streams down, 15 s with 3 s omitted, one rep per cell, the same build on both ends of an arm). Cells 1-5 are pass 1, cells 6-10 pass 2. Lab repo commit 685ff5f at start and end, helpers unchanged. Builds (all print version 0.0.59): `tag` 41e0ac68 (the 0.0.59 tag build, no per-rule counters), `sf3` c88b2314 (main at the time: counters only), `sf4` f2c59875 (counters plus probe on evidence), `sf5` 4cd580c2 (both commits of `spurious-fix-b`: probe on evidence and the 1024-packet ack window; the later wire-version commit is not in it). The raw cell lines are kept by the lab, not in this repository.
| cell | arm | Mbit | full-size ping p50 / p95 ms (cells over 60 ms of 196-199) | retx frames | copies per frame received | bad tag | acks sent |
|---|---|---|---|---|---|---|---|
| 1 | TCP lanes | 454.3 | 28.5 / 53.5 (7) | - | 0 | - | - |
| 2 | UDP tag | 323.2 | 51.6 / 90.8 (67) | 85,997 | 15.0 % | 0 | 39,025 |
| 3 | UDP sf3 | 333.6 | 37.4 / 87.8 (49) | 82,192 | 14.2 % | 0 | 39,014 |
| 4 | UDP sf4 | 396.8 | 49.6 / 89.8 (64) | 60,595 | 8.4 % | 0 | 41,449 |
| 5 | UDP sf5 | 444.5 | 55.7 / 101.0 (80) | 1,936 | 0.2 % | 0 | 39,593 |
| 6 | TCP lanes | 463.9 | 30.5 / 62.3 (11) | - | 0 | - | - |
| 7 | UDP tag | 372.0 | 44.9 / 88.8 (56) | 75,963 | 11.2 % | 0 | 40,569 |
| 8 | UDP sf3 | 376.2 | 46.4 / 81.4 (43) | 81,176 | 12.5 % | 0 | 41,244 |
| 9 | UDP sf4 | 380.0 | 48.2 / 96.5 (47) | 33,724 | 5.2 % | 0 | 36,519 |
| 10 | UDP sf5 | 429.5 | 48.5 / 95.8 (63) | 1,180 | 0.1 % | 0 | 28,502 |
Cell 6 (TCP lanes, pass 2) had one receiver-side lane re-dial (the needless re-dial of 0.0.59, a known limit in `docs/handbook/limits.md`): its per-lane counters are void, its goodput and ping stand. Cells 2 and 7 have no per-rule counters by construction. The ack blocks of sf5 are 136 bytes against 40 (about 5.4 MB against 1.6 MB of ack blocks in cell 5 for about the same number of acks).
Reading: sf5 cut the copies from 11-15 % of the frames received (tag and sf3) to 0.1-0.2 %, with the retransmitted frames at 1-2 thousand against 76-86 thousand, and carried 430-445 Mbit against 323-372 for the tag build, against 454-464 for TCP lanes. Its median ping is not lower: p50 55.7 and 48.5 ms against 28.5 and 30.5 for TCP lanes (about 20 ms more at nearly the same goodput; the limit in `docs/handbook/limits.md`) and 51.6 and 44.9 for the tag build; p95 101.0 and 95.8 ms against 53.5 and 62.3 for TCP lanes. One rep per cell: differences of a few ms between the UDP builds are within what the repeated cells of section 22 showed (38.6-51.2 ms for the same build). Home CPU of the client was 5.8 % in cell 5 and 25.6 % in cell 10; cause not examined.

## 24. Job 256: stall rounds on the home line to a data-centre VPS, the tag build against `sf5` (2026-11-11 11:06-12:48, off-peak)
Home line (about 520 Mbit) to a data-centre VPS, 8 streams down, 30 s per run, 36 runs per arm interleaved over 36 rounds (72 runs), lab repo commit 685ff5f, helpers unchanged. Arms: tag build 0.0.59 (41e0ac68) and `sf5` 4cd580c2 (the two commits of `spurious-fix-b`; this is NOT the merged build a8e93cb, which adds only the wire version to it). A stall second is a second in which the client skipped more than 20 frames. Line-loss rows (ICMP before and after each run) are in the lab's per-round lines and are not filtered out.
| arm | stall seconds in 36 runs | rounds with a stall |
|---|---|---|
| tag build | 1 | 23 |
| sf5 | 5 | 2, 22, 31, 33, 34 |
Gate (set in `.agent/release/spurious-fix.md`): 11 or fewer stall seconds for sf5; PASS. Five stall seconds in 36 runs is 0.14 per run, in line with the 0.17 per run of the tail repair measured before (section 22 and the 0.0.58 notes); the tag build's one in 36 is lower, and both are small counts. Not covered by this job: the evening peak (the peak trio) and the router.
