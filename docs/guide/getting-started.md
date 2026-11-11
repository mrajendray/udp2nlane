# Getting started

This guide builds udp2nlane, puts it under an existing WireGuard tunnel between two hosts and takes a first measurement.
Names used: **site** = the host behind NAT that dials out (runs the client), **server** = the host with a reachable address
(198.51.100.10 in the examples). Both run Linux.

## 1. Build

```sh
git clone https://github.com/mrajendray/udp2nlane && cd udp2nlane
cargo build --release
sudo install -m 755 target/release/udp2nlane /usr/local/bin/
udp2nlane --version
```

TCP lanes use the BBR congestion control (`-cc bbr`, the default). Check that your kernel offers it to an ordinary user:
`cat /proc/sys/net/ipv4/tcp_allowed_congestion_control` must list `bbr`. If it does not, load it and allow it
(`sudo modprobe tcp_bbr`, then add `bbr` to `net.ipv4.tcp_allowed_congestion_control`), or run both ends with `-cc cubic`.
Without either, udp2nlane prints `warning: cannot set congestion control "bbr"` and the TCP lanes use the system default.
`udp2nlane client --help` lists every flag with its value and default.

For a small aarch64 router, see [router build](../howto/router-build.md). Both ends must run the **same version**: the wire
format changes between some 0.0.x versions. UDP lanes check this in the handshake: a server of another build answers with a refusal and the client stops with "wire version mismatch: ... both ends must be the same udp2nlane build" (`udp2nlane_udp_wire_mismatch_total` counts it).

## 2. Keys

Each end has its own Ed25519 key pair, like WireGuard keys.

```sh
sudo install -d -m 700 /etc/udp2nlane
udp2nlane genkey | sudo tee /etc/udp2nlane/server.key >/dev/null   # on the server
udp2nlane pubkey < /etc/udp2nlane/server.key                        # -> SERVER_PUBLIC
udp2nlane genkey | sudo tee /etc/udp2nlane/client.key >/dev/null   # on the site
udp2nlane pubkey < /etc/udp2nlane/client.key                        # -> CLIENT_PUBLIC
```

On the server, list the site in the peers file (one `site NAME PUBLICKEY` line per allowed client):

```sh
echo "site my-site CLIENT_PUBLIC" | sudo tee /etc/udp2nlane/peers
```

## 3. Start the server

The server receives lanes and forwards the datagrams to its local WireGuard (here listening on 51820).

```sh
udp2nlane server -listen 0.0.0.0:8300 -listen-udp 0.0.0.0:8301 \
    -forward 127.0.0.1:51820 -key-file /etc/udp2nlane/server.key -peers /etc/udp2nlane/peers
```

Open TCP 8300 and UDP 8301 in the server's firewall. The site needs no open port.

## 4. Start the client and point WireGuard at it

```sh
udp2nlane client -listen 127.0.0.1:3400 -transport auto \
    -connect-udp 198.51.100.10:8301 -connect 198.51.100.10:8300 -lanes 4 \
    -key-file /etc/udp2nlane/client.key -server-key SERVER_PUBLIC -rate-total 500
```

In the site's WireGuard configuration, the server peer's endpoint becomes the client's local port and the MTU leaves room
for the lane overhead:

```ini
[Interface]
MTU = 1380
...
[Peer]
Endpoint = 127.0.0.1:3400
PersistentKeepalive = 25      # on one side only, see the relay how-to
```

`-rate-total` is the line's usable rate in Mbit/s (start a little below what a plain speed test gives). It is the one setting
that depends on the line; the other defaults are the tested recipe.

## 5. Check it works

- Every lane prints `[lane] lane N: up on TRANSPORT` on the client's stderr once it is connected; a lane that cannot connect
  prints why ([troubleshooting](../troubleshooting.md)).
- The client prints a stats line every 10 s (`-stats`); healthy means `skipped=0`, `late=0` and `overflow=0`, and
  `delivered=` growing while traffic flows.
- `wg show` on both ends shows a recent handshake; `ping` the far WireGuard address.
- Add `-metrics 127.0.0.1:9100` and read `curl -s 127.0.0.1:9100/metrics` ([metrics how-to](../howto/metrics.md)).

## 6. First measurement

Run `iperf3 -s` on the far WireGuard address, then on the site:

```sh
PEER=<far WireGuard address> tests/realworld/measure.sh
```

It runs 1 and 8 CUBIC streams up and down with a full-size ping and prints Mbit/s and the loaded ping p50/p95. Compare it with
the same run over plain WireGuard on the same line.

## Next

- Choose transports for your path: [transports](../howto/transports.md).
- Two sites behind NAT: [relay](../howto/relay.md).
- What the knobs do: [tuning](../handbook/tuning.md). When something looks wrong: [troubleshooting](../troubleshooting.md).
