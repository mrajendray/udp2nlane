# Transport tiers

Ranked `udp > tcp > ws > wss`. All tiers carry the same frames and the same handshake; the session, scheduler, bucket and reorder
buffer do not change with the tier.

| Tier | Carrier | Strengths | Costs |
|---|---|---|---|
| udp | UDP datagrams, own repair and cap | no per-flow TCP limits, least kernel CPU on small routers | defeated by UDP policers; reordering above ~5 % reads as loss |
| tcp | TCP, BBR per lane | the most measured tier; passes UDP policers | kernel CPU per lane; head-of-line wait on loss |
| ws | WebSocket over TCP (`/u2n`) | passes HTTP-only paths and reverse proxies | 0.10 % framing at 1380-byte payloads, 0.75 % at 200 bytes |
| wss | WebSocket inside TLS (rustls) | passes HTTPS-only paths | about 10-15 % more CPU per packet on the download side |

Measured on a real link (0.0.35): ws lanes were as fast, as low-latency and as cheap per packet as TCP lanes; wss held the TCP
numbers. A per-flow WebSocket tunnel on the same lossy line fell to 50 / 119 Mbit upload with a loaded ping of 514 ms.

Fallback, probe-back, certificates and proxies: [transports how-to](../howto/transports.md).

**Choosing:** UDP where UDP passes unpoliced (verify with a measurement, `tests/realworld/measure.sh`, against TCP lanes on the
same path); TCP on any path with a UDP upload policer; ws/wss only when the network forces it.
