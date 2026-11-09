# How to connect two sites through a relay

When neither site can accept inbound connections, both dial a relay. The relay joins their conversations by **channel**:
a one-byte number inside a session. Channel 0 is the relay's own WireGuard (`-forward`), channels 1..63 are static routes
between sites, 64..255 are allocated to away devices.

```
site A  WG --UDP--> client A =lanes=> |  relay  | <=lanes= client B <--UDP-- WG  site B
```

The relay never parses WireGuard; it moves opaque datagrams between channels, and each hop (site A to relay, relay to site B)
repairs order and loss on its own, with the destination site's bucket and latency budget.

## Relay

```
# /etc/udp2nlane/peers on the relay
site site-a  <SITE_A_PUBLIC>  rate 400
site site-b  <SITE_B_PUBLIC>  rate 300
route site-a:10 site-b:10
```

```sh
udp2nlane server -listen 0.0.0.0:8300 -listen-udp 0.0.0.0:8301 \
    -key-file /etc/udp2nlane/server.key -peers /etc/udp2nlane/peers -threads 2
```

`rate` and `intake` on a `site` line give that site's session its own bucket and CoDel target. A `route` is bidirectional and
only the two named sites may use it; a datagram on a channel without a route is dropped and counted.

## Each site

```sh
udp2nlane client -listen-chan 10:3410:127.0.0.1:51820 -connect-udp RELAY:8301 -lanes 4 \
    -key-file /etc/udp2nlane/client.key -server-key RELAY_PUBLIC
```

`-listen-chan K:PORT[:HOST:WGPORT]`: channel K is the local UDP port PORT. The site's WireGuard peer for the other site uses
`Endpoint = 127.0.0.1:3410`. The optional `HOST:WGPORT` is where the site's WireGuard listens, so frames reach it even before
it has sent anything itself.

**Keepalive rule:** give `PersistentKeepalive` to one side of each WireGuard pair only. When both peers initiate at the same
moment, each drops its own pending handshake while answering the other's and the pair can retry for 20-30 s or longer
(reproduced without udp2nlane on a plain veth pair). If both sides need a keepalive, use 25 s, not 5 s.

## Away devices

```
device-port 51821 site-a
```

opens a public UDP port on the relay; a phone or laptop with a normal WireGuard configuration uses `RELAY:51821` as its
endpoint, and its packets reach site A on a dynamic channel. The site's client needs `-device-forward 127.0.0.1:51820` (its
WireGuard). A device that changes address simply gets a new channel and WireGuard's own roaming follows it; idle channels are
freed after 180 s. Limits: 192 dynamic channels per port, 20 new channels per second (burst 40), a per-source bucket of 5,000
packets/s.

## What the relay costs

Measured in network namespaces (10 ms one-way delay per hop, per-site bucket 300 Mbit, WireGuard + iperf3, 0.0.29/0.0.30):
goodput through the relay stayed within 2.5 % of a single hop (270-277 against 277-281 Mbit); the second re-framing hop added
about 2 ms to the median on top of the extra path delay; tails add up (8-stream p95 68-78 ms for one hop, 99-117 ms for two).
A relay restart cost 1-2 s without delivery and both sites reconnected by themselves. Tables: `.agent/kb/RELAY.md` section 6a.
