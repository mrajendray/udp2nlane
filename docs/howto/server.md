# How to run a server

The server accepts lanes from clients, authenticates them, puts the datagrams back in order and writes them to a local UDP
destination (`-forward`, normally the WireGuard listen port).

```sh
udp2nlane server -listen 0.0.0.0:8300 -forward 127.0.0.1:51820 \
    -key-file /etc/udp2nlane/server.key -peers /etc/udp2nlane/peers [options]
```

| Flag | Meaning |
|---|---|
| `-listen ADDR` | TCP lanes (always needed; also the fallback for the other tiers) |
| `-listen-udp ADDR` | UDP lanes on one UDP port; lanes are identified by a token, not by source address |
| `-listen-ws ADDR`, `-listen-wss ADDR` | WebSocket lanes, plain or with TLS (see [transports](transports.md)) |
| `-forward ADDR` | where delivered datagrams go (channel 0) |
| `-key-file FILE` | the server's private key (`udp2nlane genkey`) |
| `-peers FILE` | allowed clients and, in relay mode, routes ([relay](relay.md)) |
| `-rate-total MBIT` | the bucket toward the clients; a `rate` on a peers line overrides it for that site |
| `-metrics ADDR` | Prometheus endpoint, keep it on loopback |
| `-threads N` | worker threads (default auto: 1 on x86; 2 on other arches with 4+ cpus, else 1. Use 2 above about 500 Mbit on x86, or for a relay serving several sites) |

## Which binary

`udp2nlane-x86_64` on an x86 server. On an aarch64 server with glibc (Ubuntu, Debian, Raspberry Pi OS) take
`udp2nlane-aarch64-gnu`; the static musl `udp2nlane-aarch64` is for routers ([router build](router-build.md)).

## The peers file

```
# site NAME PUBLICKEY [rate MBIT] [intake MS]
site site-a  <PUBLIC KEY>  rate 500
site laptop  <PUBLIC KEY>
```

A client whose public key has no `site` line cannot open a lane. The file is re-read when it changes (by modification time),
so adding or revoking a site needs no restart. A newer authenticated session of the same key replaces the old one, and every
replacement is logged and counted (`site_takeover`).

## Running it as a service

A minimal systemd unit:

```ini
[Unit]
Description=udp2nlane server
After=network-online.target
Wants=network-online.target

[Service]
ExecStart=/usr/local/bin/udp2nlane server -listen 0.0.0.0:8300 -listen-udp 0.0.0.0:8301 -forward 127.0.0.1:51820 -key-file /etc/udp2nlane/server.key -peers /etc/udp2nlane/peers -metrics 127.0.0.1:9100
Restart=always
RestartSec=2

[Install]
WantedBy=multi-user.target
```

A server restart under load is handled by the session epoch: the client notices the new epoch, resets once and continues;
the netns fault suite checks that every datagram sent after the restart is delivered.

## Firewall

Open only the lane ports you use (TCP for `-listen`/`-listen-ws`/`-listen-wss`, UDP for `-listen-udp`). The forward target
and the metrics endpoint stay on loopback.
