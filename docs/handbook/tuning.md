# Tuning

The defaults are the tested recipe. **`-rate-total` is the only line-specific setting.** Change other knobs only with a
measurement before and after (`tests/realworld/measure.sh`), one at a time. `1`/`0` switch a piece on or off.

| Flag | Default | What it adapts to |
|---|---|---|
| `-rate-total MBIT` | 0 (off) | the line's usable rate; one bucket for the session |
| `-lanes N` | 4 | number of lanes (up to 64); 2 is enough on a small router |
| `-lanes-udp K` | all, when UDP is the tier | K UDP lanes, the rest TCP |
| `-intake-delay MS` | 2 for TCP and WebSocket lanes, 5 when UDP lanes are used (since 0.0.59) | CoDel target: the latency budget, a policy choice. Real-line read of TCP lanes at 2 ms against 5 ms: p50 2.7 ms lower, goodput 0.7 % lower; UDP lanes show more stall seconds at 2 ms, so they keep 5 |
| `-queue-ms MS` | 25 | per-lane queue as time at the lane's delivery rate |
| `-queue FRAMES` | 256 | ceiling of a lane's queue in frames; `-queue-ms` sets the length below it |
| `-udpbuf BYTES` | 4 MiB (1 MiB with `-intake-delay 0`) | kernel UDP buffer of the local socket towards WireGuard; with the intake delay on, the larger default keeps the kernel buffer from holding a standing queue; an explicit value wins. The kernel caps it at `net.core.rmem_max` / `wmem_max` without a warning (stock Ubuntu: about 416 KB); raise both to at least 8 MiB, see [limits](limits.md) |
| `-lowat-ms MS` | 4 | `TCP_NOTSENT_LOWAT` as time at the lane rate (4..256 KB) |
| `-rtt-auto` | 1 | reorder wait clamp(8 x RTT, 500 ms, 1 s); CoDel interval max(100 ms, 5 x RTT), or with UDP lanes max(2 x RTT, 20 ms) (see `-codel-interval-auto`) |
| `-codel-interval-auto` | 1 (since 0.1.2-qtarget2) | with UDP lanes and `-rtt-auto`: CoDel interval max(2 x largest lane RTT, 20 ms), so the intake answers a burst within about a round trip. Guard: ping p50 -2.4 ms, intake p90 16.5 -> 8.9 ms, goodput unchanged. `0` restores the 100 ms floor |
| `-wait MS` | 500 | reorder wait without `-rtt-auto` |
| `-udp-wait-auto` | 0 | shorter reorder wait when every lane is UDP |
| `-lane-rest` | 1 | rest a TCP lane across BBR ProbeRTT |
| `-lane-redial` | 1 | re-dial a lane that retransmits far more than the others |
| `-lane-weight` | 16 | how strongly the scheduler avoids a degrading lane (TCP and WebSocket lanes; UDP lanes under the lane cap are exempt since 0.1.1-weightfix) |
| `-lossless` | 1 | replay a dead TCP lane's unacknowledged frames |
| `-fast BYTES` | 150 | fast-path threshold |
| `-hedge` | 1 | send fast-path datagrams on two lanes |
| `-batch N` | 32 | recvmmsg/sendmmsg batch |
| `-threads N` | 1 | worker threads; 2 above about 500 Mbit on x86, above about 150 Mbit on a Pi-class aarch64 host (Pi 4: 146 -> 195 Mbit; 3 gave no more), or for a busy relay |
| `-lane-tail-repair` | 1 (since 0.0.58) | UDP lane repair of a burst that ends the traffic: a probe timeout judges every stored datagram older than the time threshold lost together, and a frame that slid out of the ack window is repaired instead of freed; 0 switches it off |
| `-lane-slid-repair`, `-lane-probe-run` | 1, 512 | attribution switches for the duplicate-retransmit work, not tuning knobs: `-lane-slid-repair 0` frees a datagram that slid out of the ack window instead of judging it lost; `-lane-probe-run N` is the most stored datagrams a probe judges lost together, once a silence has lasted one more evidence interval (2 = the probe before the tail repair) |
| `-lane-redial-wait` | 1 (since 0.0.59) | when a lane ends (a re-dial, a reset), the reorder wait for every gap that opens within three waits of it is doubled once, so frames handed over to the other lanes that arrive late are delivered instead of skipped |
| `-lane-redial-floor` | 1 (since 0.0.59) | the re-dial rule's median term is at least the mean recent share of all lanes (60 s) and 0.5 %, so a lane must be clearly worse than the line to be re-dialed; it also narrows the park rule's strike window to 120 s: a lane is parked after three re-dials within two minutes |
| `-lane-reorder-adapt` | 0 (experimental, 0.0.59) | UDP lane repair on a path that reorders: while more than 20 % of the datagrams a lane judged lost turn out to have arrived (spurious), the lane's time threshold grows by srtt/4 per 250 ms window (up to +1 x srtt) and its packet threshold doubles (up to +192); both halve in a quiet window. Gauges `udp2nlane_lane_udp_reorder_extra_seconds`, `_pkt_threshold_extra`, `_judged_lost_total`. It moves the thresholds of the ack sweep and the probe's tail threshold, not the slid-out-of-window rule (datagrams that slid out of the 256-bit ack window unjudged) nor the probe's firing time, so it is not aimed at the main source of duplicate retransmits on the 5G router (see limits); it stays experimental |
| `-lane-cap`, `-cap-rule` | 1, 4 | UDP lane send-rate cap; keep it on |
| `-lane-gather-us` | 1000 | UDP lane batching window on thin traffic; 0 = off |
| `-lane-gro`, `-udp-gso`, `-lane-gso` | 1, 1, 1 | GRO on lane sockets, GSO towards WireGuard, GSO on lane sends |
| `-lane-pace` | 0 | 1: UDP lanes under the lane cap send runs of at most 8 datagrams spaced at 1.25 x the cap, instead of trains of up to 32. For paths that drop bursts. It costs sender CPU (about +25-90 % per MB on loopback), which on a small router can be the limit |
| `-transport` | (from the addresses given) | `udp`, `tcp`, `ws`, `wss` or `auto` |
| `-probe-s` | 60 | first probe-back after a fallback |
| `-behind-proxy` | 0 | reverse-proxy mode for ws/wss |
| `-cc` | bbr | TCP congestion control of TCP lanes; when it cannot be set (an unprivileged process allows only reno and cubic) a warning is printed once and the system default is used |
| `-user-timeout MS` | 5000 | TCP user timeout: how fast a black-holed lane is declared dead |
| `-session-idle S` | 86400 | session expiry without live lanes |
| `-rcvbuf BYTES`, `-sndbuf BYTES` | 0 | socket buffers of the lane sockets; 0 = kernel autotune. Set them only on a host whose autotune limits (`net.core.rmem_max`) were measured to be the bottleneck |
| `-stats DUR` | 10s | stats line interval |
| `-rate-auto MIN:MAX`, `-loss-target` | off | bucket follows the retransmitted share; a limiter, not a tuner |
| `-pacing-total MBIT` | off | older per-lane pacing cap (total / lanes); it hurt together with the bucket in measurements |

## Where the three production recipes differ from the defaults

| Setting | Recipe value | Default | Why the default stays |
|---|---|---|---|
| `-rate-total` | 520 on the fibre lines | off | the only line-specific setting; re-derive it per line |
| `-transport auto` | the fibre site (UDP, TCP, ws, wss with probe-back) | derived from the addresses given | `auto` needs several addresses to fall back to; a single-address deployment has nothing to switch to |
| `-lanes 2` | small router (MT7981B, 2 cores) | 4 | a router has two cores; more lanes only add per-lane work |
| `-hedge 0` | small router | 1 | hedging doubles fast-path datagrams, which costs CPU the router does not have; the default is for hosts with spare cores |
| `-threads 1` | router | auto (1 on a 2-core router) | same as the default |

All other recipe flags (`-lowat 65536 -fast 150 -batch 32 -hedge 1 -cc bbr`) are the defaults, so a recipe line only needs the addresses, the keys and the line-specific rate.

Not adaptive on purpose: lane count, fast threshold, hedge, batch and user timeout (protocol and host properties) and the
intake target (policy).

## Recipes that were measured

- **TCP lanes, ~520 Mbit fibre, lossy uplink, idle RTT ~20 ms:** `-lanes 4 -rate-total 520` with the defaults: 456-486 Mbit at 1
  and 8 streams, loaded full-size p50 23-27 ms (off-peak).
- **A path with a UDP upload police:** TCP lanes; UDP lanes were held to the police rate (about 58 Mbit) there.
- **aarch64 router, mobile line:** 2 UDP lanes, `-threads 1 -hedge 0`, cap on.
- **Raspberry Pi 4 (Ubuntu) as the client:** the `udp2nlane-aarch64-gnu` binary, `-threads 2` above about 150 Mbit (146 Mbit
  with one worker, 195 with two; a third added CPU, not speed).
