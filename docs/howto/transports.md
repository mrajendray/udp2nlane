# How to choose and configure lane transports

| Tier | Server | Client | Use it when |
|---|---|---|---|
| **udp** | `-listen-udp ADDR` | `-connect-udp HOST:PORT` | UDP passes the path unpoliced: lowest CPU on small routers, own repair and pacing |
| **tcp** | `-listen ADDR` | `-connect HOST:PORT` | UDP is blocked or policed; the most measured tier |
| **ws** | `-listen-ws ADDR` | `-connect-ws HOST:PORT` | only HTTP passes, or the server sits behind a reverse proxy |
| **wss** | `-listen-wss ADDR` | `-connect-wss HOST:PORT` + `-tls-pin` or `-tls-ca` | only HTTPS passes (port 443 / 8443) |

The server can listen on all of them at once; a session may mix tcp and ws lanes, or UDP and TCP lanes (`-lanes-udp K`).

## Automatic fallback

```sh
udp2nlane client -listen 127.0.0.1:3400 -transport auto \
    -connect-udp SERVER:8301 -connect SERVER:8300 -connect-wss SERVER:8443 -tls-pin HEX ...
```

The session starts on the best tier it has an address for (`udp > tcp > ws > wss`). Two failed connects within 10 s, or a
lane that dies within 5 s of connecting twice, move the whole session to the next tier. A probe then tries the better tier
after 60 s (`-probe-s`), then 2, 4, 8 and 10 minutes; a probe connects and completes the server's challenge but sends no data.
On success the lanes move back one by one. Events are logged as `[transport] ...` and each lane's tier is in the stats line
(`tr=`) and in `udp2nlane_lane_transport`.

**A path that connects but underperforms is not a failed connect.** A UDP policer (UDP upload held to a fixed rate while TCP
gets the full line) or a standing queue does not trigger the fallback. On such paths use TCP lanes explicitly
(`-transport tcp`); see [limits](../handbook/limits.md).

## wss and certificates

The server uses `-tls-cert FILE -tls-key FILE` (PEM), or, without them, generates a self-signed certificate next to its key
file (`<key-file>.tls.crt` / `.key`, kept across restarts) and prints its SHA-256 pin at start:

    [tls] wss on 0.0.0.0:8443: certificate pin (give it to the clients as -tls-pin): 108a...

The client needs `-tls-pin HEX` for a self-signed certificate, or `-tls-ca FILE` for a CA-issued one. A wrong pin connects
nothing. TLS only makes the lane look like HTTPS; the Ed25519 handshake inside still decides who gets in.

## Behind a reverse proxy

WebSocket lanes use an HTTP/1.1 Upgrade on the path `/u2n`; anything else gets a 404. A reverse proxy (caddy, nginx, Traefik)
can forward `/u2n` to the server's `-listen-ws` port. Give both ends `-behind-proxy 1`: the tool then stops setting TCP options
that the proxy hop makes meaningless (congestion control, pacing, not-sent low-water mark) and turns off the rules that steer
the path through the socket (re-dial by share, rest, weight). Lane loss handling, the epoch, lossless replay and the reorder
buffer stay. In the netns test through caddy the proxy hop cost +0.1 ms median; it has not been measured on a real link.

## UDP lane notes

- Lane datagrams are at most 1450 bytes (a fixed size; the tool does not probe the path MTU); keep the WireGuard MTU at 1380.
- An idle UDP lane sends a keepalive every 15 s to keep NAT mappings.
- GRO on the lane sockets (`-lane-gro 1`), GSO towards WireGuard (`-udp-gso 1`) and GSO on the lane's own sends
  (`-lane-gso 1`, since 0.0.57) are on by default. The lane GSO falls back by itself to plain `sendmmsg` when the kernel
  refuses it (`-lane-gso 0` switches it off). On a 2 vCPU host it is what lifts the UDP lanes from about 0.7x to the level of
  TCP lanes.
- The per-lane send-rate cap (`-lane-cap 1`, `-cap-rule 4`) is on by default; keep it on (on a two-core router, 8 streams:
  194 Mbit at a loaded p50 of 58 ms with the cap, 220 Mbit at 121 ms without).
