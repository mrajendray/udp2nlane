# Lanes

A lane is one path between client and server: a TCP connection, a WebSocket (plain or TLS) over TCP, or a flow of UDP
datagrams with its own socket and source port. The client opens all lanes; the server only accepts. Every lane carries frames
of the same session, and any frame may go on any lane.

## TCP lanes

Each lane socket gets its own options (nothing system-wide): `TCP_CONGESTION bbr` (`-cc`), `TCP_NODELAY`,
`TCP_NOTSENT_LOWAT` sized to 4 ms of the lane's delivery rate (`-lowat-ms`, 4..256 KB), `TCP_USER_TIMEOUT` 5 s and keepalive.
The lane's queue is 25 ms of its delivery rate (`-queue-ms`). The tool reads `TCP_INFO` (RTT, cwnd, retransmissions, delivery
rate) to steer traffic.

Rules that keep TCP lanes healthy, each switchable:

| Rule | Flag (default) | What it does | Measured |
|---|---|---|---|
| Rest | `-lane-rest 1` | BBR drops a lane to cwnd 4 for about 200 ms every 10 s (ProbeRTT); the lane gets no new frames across it, one lane at a time | netns p99 one-way delay 194 -> 40 ms |
| Weight | `-lane-weight 16` | the scheduler penalises a lane whose retransmitted share over 3 s is above the median (not UDP lanes under the lane cap, since 0.1.1-weightfix) | netns: p50 back to the clean value |
| Re-dial | `-lane-redial 1` | a lane with > 1 % retransmitted share and > 3x the median, twice in a row, is reset and dialled from a new source port (at most 10/min, 5 s cooldown; needs >= 2 MB and >= 30 retransmitted segments in the window) | netns: 3 % loss on one lane gone in about 3 s |
| Park | (with re-dial) | a lane re-dialled 3 times in 5 minutes without a cure is parked for 10 minutes | |
| Lossless | `-lossless 1` | a per-lane ring of written frames, trimmed by the bytes TCP acknowledged, replayed on another lane when the lane dies | hard kill: 0 lost |

A black-holed TCP lane is declared dead after the 5 s user timeout; its in-flight bytes are replayed later than the reorder
wait, so they arrive late and count as loss (netns: 99.8 % delivered).

## UDP lanes

No kernel TCP: the tool numbers, acknowledges, repairs ([repair](repair.md)) and paces ([cap](cap.md)) each lane itself.
The server listens on one UDP port and tells lanes apart by a token; the client uses one socket per lane. An idle lane sends a
keepalive every 15 s. The re-dial, weight and park rules run on UDP lanes too, fed by the lane's own loss share.

Batching: `recvmmsg`/`sendmmsg`, GRO on the lane socket (`-lane-gro 1`), GSO towards WireGuard (`-udp-gso 1`), and a gather
window on thin flowing traffic (`-lane-gather-us 1000`: wait up to min(1000 us, 7 datagrams at the lane rate); off above 16 kpps
per lane). In netns the gather kept the loaded p95 at +2.4 ms over TCP lanes against +4.0 ms without it.

## Mixed sessions

`-lanes-udp K` puts K of N lanes on UDP and the rest on TCP. The scheduler treats them alike.
