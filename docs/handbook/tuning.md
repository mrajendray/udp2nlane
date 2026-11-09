# Tuning

The defaults are the tested recipe. **`-rate-total` is the only line-specific setting.** Change other knobs only with a
measurement before and after (`tests/realworld/measure.sh`), one at a time. `1`/`0` switch a piece on or off.

| Flag | Default | What it adapts to |
|---|---|---|
| `-rate-total MBIT` | 0 (off) | the line's usable rate; one bucket for the session |
| `-lanes N` | 4 | number of lanes (up to 64); 2 is enough on a small router |
| `-lanes-udp K` | all, when UDP is the tier | K UDP lanes, the rest TCP |
| `-intake-delay MS` | 5 | CoDel target: the latency budget, a policy choice |
| `-queue-ms MS` | 25 | per-lane queue as time at the lane's delivery rate |
| `-lowat-ms MS` | 4 | `TCP_NOTSENT_LOWAT` as time at the lane rate (4..256 KB) |
| `-rtt-auto` | 1 | reorder wait clamp(8 x RTT, 500 ms, 1 s); CoDel interval max(100 ms, 5 x RTT) |
| `-wait MS` | 500 | reorder wait without `-rtt-auto` |
| `-udp-wait-auto` | 0 | shorter reorder wait when every lane is UDP |
| `-lane-rest` | 1 | rest a TCP lane across BBR ProbeRTT |
| `-lane-redial` | 1 | re-dial a lane that retransmits far more than the others |
| `-lane-weight` | 16 | how strongly the scheduler avoids a degrading lane |
| `-lossless` | 1 | replay a dead TCP lane's unacknowledged frames |
| `-fast BYTES` | 150 | fast-path threshold |
| `-hedge` | 1 | send fast-path datagrams on two lanes |
| `-batch N` | 32 | recvmmsg/sendmmsg batch |
| `-threads N` | 1 | worker threads; 2 above about 500 Mbit or for a busy relay |
| `-lane-cap`, `-cap-rule` | 1, 4 | UDP lane send-rate cap; keep it on |
| `-lane-gather-us` | 1000 | UDP lane batching window on thin traffic; 0 = off |
| `-lane-gro`, `-udp-gso`, `-lane-gso` | 1, 1, 0 | GRO on lane sockets, GSO towards WireGuard, GSO on lane sends |
| `-transport` | (from the addresses given) | `udp`, `tcp`, `ws`, `wss` or `auto` |
| `-probe-s` | 60 | first probe-back after a fallback |
| `-behind-proxy` | 0 | reverse-proxy mode for ws/wss |
| `-cc` | bbr | TCP congestion control of TCP lanes |
| `-user-timeout MS` | 5000 | TCP user timeout: how fast a black-holed lane is declared dead |
| `-session-idle S` | 86400 | session expiry without live lanes |
| `-stats DUR` | 10s | stats line interval |
| `-rate-auto MIN:MAX`, `-loss-target` | off | bucket follows the retransmitted share; a limiter, not a tuner |
| `-pacing-total MBIT` | off | older per-lane pacing cap (total / lanes); it hurt together with the bucket in measurements |

Not adaptive on purpose: lane count, fast threshold, hedge, batch and user timeout (protocol and host properties) and the
intake target (policy).

## Recipes that were measured

- **TCP lanes, ~520 Mbit fibre, lossy uplink, idle RTT ~20 ms:** `-lanes 4 -rate-total 520` with the defaults: 456-486 Mbit at 1
  and 8 streams, loaded full-size p50 23-27 ms (off-peak).
- **A path with a UDP upload police:** TCP lanes; UDP lanes were held to the police rate (about 58 Mbit) there.
- **aarch64 router, mobile line:** 2 UDP lanes, `-threads 1 -hedge 0`, cap on.
