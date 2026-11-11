# Why udp2nlane, and when not

## The numbers on the front page

| README says | Measured | Where |
|---|---|---|
| one connection about 340 Mbit/s, four lanes 456 to 486 | single stream over four per-flow lanes 337-343 Mbit; udp2nlane reference recipe 456-486 at 1 and 8 streams; ~520 Mbit fibre line, off-peak, 15 s runs, medians | real line, [real-link.md section 8](../.agent/measurements/real-link.md) |
| 1 % loss: 209 Mbit/s of 200, plain WireGuard 5 | UDP lanes with repair, 200 Mbit paced, 1 % loss each direction, 20 ms RTT | lab, [netns.md section 19](../.agent/measurements/netns.md) |
| TLS lanes about the same speed as TCP lanes | wss 435-481 Mbit, TCP lanes 445-485 in the same session | real line, [real-link.md section 8d](../.agent/measurements/real-link.md) |
| UDP blocked: moves to TCP and back by itself | UDP blocked, then released: TCP with no dip, then back to UDP (`-transport auto`) | lab, [netns.md step (iii)](../.agent/measurements/netns.md) |
| ping 29 ms instead of 161 during a download | 100 Mbit shaped link, loaded ping with and without the lane cap | lab, [netns.md step (ii)](../.agent/measurements/netns.md) |
| about 1 to 2 ms slower than plain WireGuard on a clean line | about 1 ms over the path at the loaded median (lab, netns 5d-i); UDP lanes +2 ms over TCP lanes at the loaded median on a real line (real-link section 20) | [netns.md](../.agent/measurements/netns.md), [real-link.md](../.agent/measurements/real-link.md) |

"Lab" means network namespaces on one machine (`tests/netns/`); "real line" means WireGuard and iperf3 over an actual internet path.

## The reasons

Each reason below comes with what was measured. "Lab" means network namespaces (`tests/netns/`); the rest was measured over
real internet paths. Tables: [real link](../.agent/measurements/real-link.md), [router](../.agent/measurements/router.md),
[netns](../.agent/measurements/netns.md).

1. **Per-flow limits on the line.** Many lines and middleboxes give each flow its own share, so one tunnel flow cannot use the
   whole line. N lanes are N flows. On a ~520 Mbit fibre line four per-flow lanes gave a single stream 337-343 Mbit; the
   striped lanes gave 456-486 Mbit at 1 and 8 streams (real link, section 8). On a mobile line one stream got 231 Mbit
   against 513 with eight ([`.agent/kb/UDPLANE.md`](../.agent/kb/UDPLANE.md), opening section).
2. **Loss that slows the TCP flow inside the tunnel.** A UDP lane repairs a lost datagram on another lane before the inner flow
   notices. At 1 % loss per direction and 200 Mbit offered, UDP lanes delivered 209 Mbit, plain WireGuard 5; with one of four
   lanes at 30 % loss, 210 Mbit (lab, netns section 19). On a lossy line where the plain path gave one CUBIC stream 15-19 Mbit of
   upload, TCP lanes gave 383-411 Mbit (real link, section 8b).
3. **Other transports for WireGuard.** TCP, WebSocket and WebSocket over TLS, for networks that block or throttle UDP. ws lanes
   matched TCP lanes on a real line (section 8c); wss held the TCP numbers at 10-15 % more CPU per packet on the download side
   (section 8d). Through a reverse proxy (caddy) the proxy hop cost 0.1 ms at the median (lab, section 8d).
4. **Built-in fallback.** Tiers `udp > tcp > ws > wss` with a probe back: with UDP blocked the session moved to TCP without a dip
   and returned to UDP when it was allowed again (lab, netns, step (iii) section).
5. **No inbound port at the site.** Every lane is opened outbound by the client, so a site behind NAT, or a router on a mobile
   line, needs no open port; only the server or relay is reachable.
6. **Latency under load.** A CoDel intake queue and a per-lane send cap keep the bottleneck queue short. On a 100 Mbit shaped
   link the cap gave a loaded ping of 29 ms against 161 ms without it (lab, netns step (ii) section). On a real line an 8-stream
   download once built a standing queue (p95 229 ms, real link, section 21 U1b); the cause was found and fixed in 0.0.55, and on a
   450 Mbit shaped link the fixed cap held 389 Mbit at p95 39.2 ms over a 180 s download (lab, netns section 22). TCP lanes on the fibre line kept the loaded
   full-size ping p50 at 23-27 ms (real link, section 8).
7. **Relay and channels.** Sites that cannot reach each other meet at a relay with static routes and per-site channels. Two
   hops through the relay carried 270-277 Mbit against 277-281 for one hop (lab, netns section 6a).
8. **Operability and safety.** Prometheus metrics per lane; re-dial of a bad lane and parking of one that keeps failing;
   replay of a dead TCP lane's unacknowledged frames (hard lane kill: 0 lost, lab); a stateless cookie and signed handshake on
   the UDP port, so a handshake flood of 50 kpps left a 200 Mbit session untouched (lab,
   [`.agent/kb/UDPLANE.md`](../.agent/kb/UDPLANE.md) section 21).

## Why you might need it

- Your single WireGuard flow is slow, but several parallel downloads over the same line are fast.
- Your line loses packets and TCP inside the tunnel crawls, while raw UDP speed tests look fine.
- UDP is blocked or throttled where you are (hotel, campus, office, some mobile networks) and you need WireGuard over TCP, or
  over TLS on 443.
- You cannot open a port at your site or on a portable router, but you have a VPS.
- Latency jumps as soon as a download starts (bufferbloat), and you want the tunnel itself to keep the queue short.
- You connect several sites or devices through one relay and want one place for routing and metrics.
- A small router with two ARM cores must carry more than TCP lanes allow there: on an MT7981B-class router TCP lanes topped out
  at about 140 Mbit down ([`.agent/kb/UDPLANE.md`](../.agent/kb/UDPLANE.md), opening section). UDP lanes carry about 1.5x that
  and match plain WireGuard on a single stream (217-222 against 105-240 Mbit), but top out near 200 Mbit on many streams
  (177-220) where plain WireGuard reaches 321-371, because the router's two cores are the limit (router round 202, 0.0.58).
  On 0.0.59 the same ceiling holds, and it costs latency: 196 and 216 Mbit against plain 375 and 335 (0.52-0.64 of plain),
  p50 24-28 ms above plain, DEGRADED under the latency bar. The router cannot drain the lane socket as fast as the line fills it
  (receive queue up to 2.0 MB), so the delay queues on the router (round 236, the two default cells, `router.md` section 24).

## When you do not need it

- **A clean line with no per-flow limit and no loss.** Plain WireGuard is simpler. udp2nlane adds a little latency: about 1 ms at
  the loaded median in the lab (netns section 5d-i), and UDP lanes ran 2 ms above TCP lanes at the loaded p50 on a real line
  (real link, section 20).
- **A path that polices UDP to a low rate.** UDP lanes stay at the police rate (about 58 Mbit upload on one such path, where
  TCP lanes got 457-475; real link, section 5d-iii). Use TCP lanes there.
- **You need IPv6 lanes or lanes that follow an address change today.** UDP lanes are IPv4 only, and lane migration is designed
  but not built.
- **You cannot run a user-space process on both ends.**

## Feature list

- **Ordered striping** of one UDP flow over 1..64 lanes; a small-packet fast path (keepalives, interactive packets) that
  skips the reorder wait and is hedged on two lanes.
- **Lane tiers** with automatic fallback and probe-back: `udp > tcp > ws > wss` (`-transport auto`); mixed sessions
  (`-lanes-udp K`); a reverse-proxy mode (`-behind-proxy 1`).
- **UDP lanes** with their own loss repair (ack window, loss judging, retransmission on another lane, probe timeout,
  hand-over), a per-lane send-rate cap, GRO/GSO and batched sends.
- **TCP lanes** tuned per socket (BBR, `TCP_NOTSENT_LOWAT`, user timeout), lossless replay on lane death, scheduled rest
  across BBR's ProbeRTT, re-dial of a lane that keeps retransmitting.
- **Latency control**: CoDel intake queue (`-intake-delay`, default 5 ms), one token bucket for the whole session
  (`-rate-total`), sizes expressed as time.
- **Identities** like WireGuard keys: Ed25519 key pairs, a peers file of allowed clients, mutual authentication.
- **Relay mode**: two sites behind NAT meet at a relay through static channel routes; away devices reach a site through a
  public UDP port on the relay.
- **Observability**: a Prometheus endpoint (`-metrics`), a periodic stats line.
- Static aarch64 musl builds for small routers (OpenWrt-class devices).

## Headline measurements

From the development log (details, dates and setups in [`.agent/measurements/`](../.agent/measurements/)):

- On a ~520 Mbit fibre line with a lossy uplink, idle RTT about 20 ms, WireGuard + iperf3 CUBIC: the reference recipe on TCP
  lanes gave 456-486 Mbit at 1 and 8 streams with a loaded full-size ping p50 of 23-27 ms, where four per-flow lanes gave
  337-343 Mbit for a single stream (off-peak, 15 s runs, medians).
- On a lossier line where UDP upload is policed: TCP lanes turned a 19 Mbit single-stream upload into 383-411 Mbit; UDP lanes
  are held to the policer's rate there, so the TCP tier is the right one on such paths.
- UDP lanes in network namespaces at 1 % loss per direction, 200 Mbit offered: 200 Mbit delivered (plain WireGuard: 5).
- On an aarch64 router (MT7981B), UDP lanes cost 1.7-1.9x the CPU of plain WireGuard per Mbit: 177-220 Mbit on 8 streams
  against plain 321-371, a single stream equal to plain (router round 202, 0.0.58). On 0.0.59, 8 streams: 0.52-0.64 of plain
  at p50 24-28 ms above it (round 236, two default cells).

Known limits (reordering above about 5 % is read as loss, a standing queue shared with other flows, no flow fairness) are in
[docs/handbook/limits.md](handbook/limits.md).
