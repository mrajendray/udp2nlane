# udp2nlane

**One UDP flow over N outbound lanes, delivered in order.** udp2nlane sits under a WireGuard tunnel (or any UDP protocol that
tolerates loss but not heavy reordering), stripes every datagram across several lanes, and puts them back in order before the
far end sees them. Lanes are UDP datagrams (first choice), TCP connections, WebSocket or WebSocket over TLS, and every lane is
opened from the client side, so a site behind NAT needs no open port.

```
WireGuard --UDP--> udp2nlane client ==== N outbound lanes ====> udp2nlane server --UDP--> WireGuard
                                         (udp | tcp | ws | wss)
```

## Why udp2nlane

Each reason below comes with what was measured. "Lab" means network namespaces (`tests/netns/`); the rest was measured over
real internet paths. Tables: [real link](.agent/measurements/real-link.md), [router](.agent/measurements/router.md),
[netns](.agent/measurements/netns.md).

1. **Per-flow limits on the line.** Many lines and middleboxes give each flow its own share, so one tunnel flow cannot use the
   whole line. N lanes are N flows. On a ~520 Mbit fibre line four per-flow lanes gave a single stream 337-343 Mbit; the
   striped lanes gave 456-486 Mbit at 1 and 8 streams (real link, section 8). On a mobile line one stream got 231 Mbit
   against 513 with eight ([`.agent/kb/UDPLANE.md`](.agent/kb/UDPLANE.md), opening section).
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
   [`.agent/kb/UDPLANE.md`](.agent/kb/UDPLANE.md) section 21).

## Why you might need it

- Your single WireGuard flow is slow, but several parallel downloads over the same line are fast.
- Your line loses packets and TCP inside the tunnel crawls, while raw UDP speed tests look fine.
- UDP is blocked or throttled where you are (hotel, campus, office, some mobile networks) and you need WireGuard over TCP, or
  over TLS on 443.
- You cannot open a port at your site or on a portable router, but you have a VPS.
- Latency jumps as soon as a download starts (bufferbloat), and you want the tunnel itself to keep the queue short.
- You connect several sites or devices through one relay and want one place for routing and metrics.
- A small router with two ARM cores must carry hundreds of Mbit: on an MT7981B-class router TCP lanes topped out at about 140
  Mbit down ([`.agent/kb/UDPLANE.md`](.agent/kb/UDPLANE.md), opening section), while UDP lanes carried 373 Mbit against 368-378
  for plain WireGuard in the same minutes (router table, section 22).

## When you do not need it

- **A clean line with no per-flow limit and no loss.** Plain WireGuard is simpler. udp2nlane adds a little latency: about 1 ms at
  the loaded median in the lab (netns section 5d-i), and UDP lanes ran 2 ms above TCP lanes at the loaded p50 on a real line
  (real link, section 20).
- **A path that polices UDP to a low rate.** UDP lanes stay at the police rate (about 58 Mbit upload on one such path, where
  TCP lanes got 464-475; real link, section 5d-iii). Use TCP lanes there.
- **You need IPv6 lanes or lanes that follow an address change today.** UDP lanes are IPv4 only, and lane migration is designed
  but not built.
- **You cannot run a user-space process on both ends.**

**Status:** version 0.0.56, experimental. Every feature is tested in network namespaces and the main recipes were measured on
real links during development; no deployment has run long enough yet to call it production-proven, and there is no 0.1
release. The wire format can change between versions, so both ends must run the same one. Linux only. Changes:
[CHANGELOG](CHANGELOG.md); known weak cases: [limits](docs/handbook/limits.md).

## Features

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

## Quick start

```sh
cargo build --release                       # binary: target/release/udp2nlane

# keys, on each end
udp2nlane genkey > server.key ; udp2nlane pubkey < server.key   # -> SERVER_PUBLIC
udp2nlane genkey > client.key ; udp2nlane pubkey < client.key   # -> CLIENT_PUBLIC

# server (public address 198.51.100.10), WireGuard listening on 127.0.0.1:51820
echo "site my-site CLIENT_PUBLIC" > peers
udp2nlane server -listen 0.0.0.0:8300 -listen-udp 0.0.0.0:8301 -forward 127.0.0.1:51820 \
                 -key-file server.key -peers peers

# client (behind NAT); WireGuard's peer Endpoint becomes 127.0.0.1:3400
udp2nlane client -listen 127.0.0.1:3400 -transport auto \
                 -connect-udp 198.51.100.10:8301 -connect 198.51.100.10:8300 \
                 -lanes 4 -key-file client.key -server-key SERVER_PUBLIC -rate-total 500
```

Set `-rate-total` to the line's usable rate in Mbit/s; it is the one line-specific setting. Set the WireGuard MTU to 1380 so a full packet plus the lane overhead fits a 1500-byte path (UDP lane datagrams are at most 1450 bytes, no fragmentation). The
[getting-started guide](docs/guide/getting-started.md) walks through this with WireGuard configuration and a first measurement.

## What was measured

From the development log (details, dates and setups in [`.agent/measurements/`](.agent/measurements/)):

- On a ~520 Mbit fibre line with a lossy uplink, idle RTT about 20 ms, WireGuard + iperf3 CUBIC: the reference recipe on TCP
  lanes gave 456-486 Mbit at 1 and 8 streams with a loaded full-size ping p50 of 23-27 ms, where four per-flow lanes gave
  337-343 Mbit for a single stream (off-peak, 15 s runs, medians).
- On a lossier line where UDP upload is policed: TCP lanes turned a 19 Mbit single-stream upload into 383-411 Mbit; UDP lanes
  are held to the policer's rate there, so the TCP tier is the right one on such paths.
- UDP lanes in network namespaces at 1 % loss per direction, 200 Mbit offered: 200 Mbit delivered (plain WireGuard: 5).
- On an aarch64 router (MT7981B), UDP lanes cost about 1.7x the CPU of plain WireGuard per Mbit; duplex ceiling about
  250-265 Mbit.

Known limits (reordering above about 5 % is read as loss, a standing queue shared with other flows, no flow fairness) are in
[docs/handbook/limits.md](docs/handbook/limits.md).

## Documentation

| | |
|---|---|
| [Getting started](docs/guide/getting-started.md) | build, keys, first tunnel, first measurement |
| How-tos | [client](docs/howto/client.md), [server](docs/howto/server.md), [relay](docs/howto/relay.md), [transports](docs/howto/transports.md), [router build](docs/howto/router-build.md), [metrics](docs/howto/metrics.md) |
| [Handbook](docs/handbook/README.md) | architecture, lanes, scheduler, repair, cap, transport tiers, security, tuning, limits |
| [Troubleshooting](docs/troubleshooting.md) | symptoms, counters, fixes |
| [Tests](tests/README.md) | unit, integration, netns, real world |
| [CHANGELOG](CHANGELOG.md) | every version since 0.0.1 |
| [`.agent/`](.agent/README.md) | design notes, research and measurements written during development |

## Contributing and security

See [CONTRIBUTING.md](CONTRIBUTING.md) and [SECURITY.md](SECURITY.md).

## Licence

MIT, see [LICENSE](LICENSE). The licence may change before the public release.

## Acknowledgements

Much of the design work, code, tests and documentation was written with the help of Claude (Anthropic's AI model), working
as several coding and reviewing agents under the maintainer's direction; their working notes are kept in `.agent/`.
udp2nlane builds on tokio, rustls, ed25519-dalek, curve25519-dalek and the other crates listed in `Cargo.toml`, and on ideas
from WireGuard, CoDel (RFC 8289), QUIC loss recovery (RFC 9002) and BBR.
