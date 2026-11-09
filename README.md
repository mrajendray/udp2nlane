# udp2nlane

**One UDP flow over N outbound lanes, delivered in order.** It sits under WireGuard and spreads its packets over several lanes
(UDP, TCP, WebSocket or TLS), then puts them back in order at the far end.

```
WireGuard --UDP--> udp2nlane client ==== N outbound lanes ====> udp2nlane server --UDP--> WireGuard
                                         (udp | tcp | ws | wss)
```

## Why

| Situation | What udp2nlane does | Measured | Details |
|---|---|---|---|
| The line limits each flow | N lanes are N flows | one stream: 337-343 Mbit on per-flow lanes, 456-486 striped ([real link 8](.agent/measurements/real-link.md)) | [why](docs/why.md#the-reasons) |
| Loss kills TCP inside the tunnel | repairs a lost packet on another lane | 1 % loss: 209 Mbit, plain WireGuard 5 (lab, [netns 19](.agent/measurements/netns.md)) | [repair](docs/handbook/repair.md) |
| UDP is blocked or throttled | TCP, WebSocket or TLS lanes, automatic fallback | wss 435-481 Mbit, same as TCP lanes ([real link 8d](.agent/measurements/real-link.md)) | [transports](docs/howto/transports.md) |
| No inbound port at the site | every lane is opened by the client | nothing to open behind NAT | [relay](docs/howto/relay.md) |
| Latency under load | CoDel intake queue, per-lane send cap | loaded ping 29 ms instead of 161 (lab, [netns step ii](.agent/measurements/netns.md)) | [cap](docs/handbook/cap.md) |

Also: a relay for sites that cannot reach each other, per-lane metrics, re-dial and parking of bad paths, a signed handshake
and cookie. More in the [handbook](docs/handbook/README.md).

## Is it for you?

- [ ] One WireGuard flow is slow, but several parallel downloads are fast.
- [ ] Your line loses packets and TCP in the tunnel crawls.
- [ ] UDP is blocked where you are and you need WireGuard over TCP or TLS on 443.
- [ ] You cannot open a port at your site, but you have a VPS.
- [ ] Latency jumps as soon as a download starts.

Not for you if: the line is clean with no loss and no per-flow limit (plain WireGuard is simpler and about 1-2 ms faster), the
path polices UDP (use TCP lanes), or you need IPv6 lanes today. See [limits](docs/handbook/limits.md).

## Try it in five minutes

```sh
cargo build --release   # target/release/udp2nlane; keys: udp2nlane genkey > x.key, udp2nlane pubkey < x.key

# server (198.51.100.10); peers holds one line: site my-site CLIENT_PUBLIC_KEY
udp2nlane server -listen 0.0.0.0:8300 -forward 127.0.0.1:51820 -key-file server.key -peers peers

# client, behind NAT
udp2nlane client -listen 127.0.0.1:3400 -connect 198.51.100.10:8300 -key-file client.key -server-key SERVER_PUBLIC_KEY
```

In the client's WireGuard config: `Endpoint = 127.0.0.1:3400` and `MTU = 1380`. The rest (UDP lanes, rate, measuring):
[getting started](docs/guide/getting-started.md).

## How it works

- Every datagram goes to the least loaded of N lanes.
- The far end holds early arrivals and delivers in order.
- A UDP lane resends a lost datagram on another lane.
- A per-lane send cap and a CoDel queue keep the bottleneck queue short.

More: [architecture](docs/handbook/architecture.md).

## Status

Version 0.0.56, experimental: tested in network namespaces and measured on real links, not yet production-proven. Both ends
must run the same version; Linux only. See the [CHANGELOG](CHANGELOG.md) and [limits](docs/handbook/limits.md).

## Docs

- [Getting started](docs/guide/getting-started.md)
- How-tos: [client](docs/howto/client.md), [server](docs/howto/server.md), [relay](docs/howto/relay.md),
  [transports](docs/howto/transports.md), [router build](docs/howto/router-build.md), [metrics](docs/howto/metrics.md)
- [Handbook](docs/handbook/README.md) and [troubleshooting](docs/troubleshooting.md)
- [Why, and when not](docs/why.md) and the [measurements](.agent/measurements/README.md)
- [Changelog](CHANGELOG.md), [contributing](CONTRIBUTING.md), [security](SECURITY.md), [licence](LICENSE) (MIT)

## Acknowledgements

Built with the help of Claude (Anthropic) as coding and reviewing agents; their notes are in [`.agent/`](.agent/README.md).
