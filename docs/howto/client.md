# How to run a client

The client takes datagrams from a local UDP port (`-listen`), spreads them over N lanes to the server and delivers the
datagrams coming back to whoever last sent to that port (normally the local WireGuard).

```sh
udp2nlane client -listen 127.0.0.1:3400 -connect SERVER:8300 -lanes 4 \
    -key-file /etc/udp2nlane/client.key -server-key SERVER_PUBLIC -rate-total 500
```

| Flag | Meaning |
|---|---|
| `-listen ADDR` | the local UDP port; WireGuard's peer `Endpoint` points here |
| `-connect HOST:PORT` | TCP lanes |
| `-connect-udp HOST:PORT` | UDP lanes (used alone when no `-transport` is given) |
| `-connect-ws`, `-connect-wss` | WebSocket lanes ([transports](transports.md)) |
| `-transport udp\|tcp\|ws\|wss\|auto` | force a tier, or `auto`: start on the best tier with an address, fall back, probe back |
| `-lanes N` | number of lanes (default 4, at most 64) |
| `-lanes-udp K` | K of the N lanes on UDP, the rest on TCP (needs both addresses) |
| `-key-file FILE`, `-server-key PUBLIC` | this end's private key; the server's public key (a server that cannot prove it holds that key is refused) |
| `-rate-total MBIT` | one token bucket for the whole session, the line's usable rate |
| `-metrics ADDR` | Prometheus endpoint |
| `-threads N` | worker threads (default auto: 1 on x86; 2 on other arches with 4+ cpus, else 1. Use 2 above about 500 Mbit on x86) |

## Which binary

Release assets: `udp2nlane-x86_64`; `udp2nlane-aarch64`, a static musl build for routers (OpenWrt); `udp2nlane-aarch64-gnu`
for aarch64 hosts with glibc (Raspberry Pi OS, Ubuntu). On such a host take the `-gnu` one: the musl build reads the clock by
system call there ([router build](router-build.md)).

## Choosing `-rate-total`

The bucket sits at the intake, in front of all lanes, so when one lane weakens its share moves to the others instead of
the whole flow stalling. Set it slightly below the usable rate of the slower direction of the line (measured with a plain
speed test). Without it (`0`, the default) the lanes run unbounded and a lossy upload can collapse for seconds at a time.

## Several lanes, one source port each

Each lane is its own connection (or, for UDP lanes, its own socket and source port), so the network sees N flows. When one
lane keeps retransmitting more than the others it is re-dialled from a new source port (`-lane-redial`, on by default), and a
lane that has been re-dialled 3 times within 5 minutes without improving is parked for 10 minutes.

## Restarting the client

A restarted client starts a new session; the server replaces the old one. Datagrams sent while the client was down are lost
(the netns test shows exactly the downtime missing), nothing else.
