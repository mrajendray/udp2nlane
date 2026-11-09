# udp2nlane

**One UDP flow over N outbound lanes, delivered in order.** udp2nlane sits under a WireGuard tunnel (or any UDP protocol that
tolerates loss but not heavy reordering), stripes every datagram across several lanes, and puts them back in order before the
far end sees them. Lanes are UDP datagrams (first choice), TCP connections, WebSocket or WebSocket over TLS, and every lane is
opened from the client side, so a site behind NAT needs no open port.

```
WireGuard --UDP--> udp2nlane client ==== N outbound lanes ====> udp2nlane server --UDP--> WireGuard
                                         (udp | tcp | ws | wss)
```

Why: a single TCP stream inside a tunnel is limited by one path's buffer and loss. Per-flow lanes pin each stream to one lane;
plain per-packet striping reorders packets and the inner TCP slows down. udp2nlane stripes per packet **and** restores the
order, with a latency budget (CoDel intake queue), one shared rate bucket for all lanes, and per-lane health rules.

Status: **experimental, 0.0.x.** Every feature is tested in network namespaces (`tests/netns/`) and the main recipes were
measured on real links; there is no 0.1 release yet and the wire format may still change between versions (both ends must run
the same version). Linux only.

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
