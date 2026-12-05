# udp2nlane

**Make one WireGuard tunnel use your whole line, keep going when the line drops packets, and need no open port at home.**

**Status:** 0.1.2, in daily use on four sites: a home server, a datacenter host, a two-core router and a Raspberry Pi.
What changed is in the [CHANGELOG](CHANGELOG.md); the known limits are in [docs/handbook/limits.md](docs/handbook/limits.md).

## The problem

Your line is fast in a speed test, but the VPN tunnel gets only part of it. A few lost packets and everything inside the
tunnel slows to a crawl. Some networks block the UDP that WireGuard needs, and at home you often cannot open a port at all.

The common cause: many lines and networks share bandwidth per connection, and a WireGuard tunnel is just one connection.

## The trick

A download manager gets more speed by opening several connections at once. udp2nlane does the same for one tunnel. It sends
the tunnel's packets over several connections, called lanes, and puts them back in order on the other side, so WireGuard
never notices. When a packet is lost on one lane, it is sent again on another lane before the programs in the tunnel notice
the gap.

```
your WireGuard ──> udp2nlane client ═══ several lanes ═══> udp2nlane server ──> WireGuard on the far side
   (at home)          dials out          (UDP, TCP,            (on your VPS,
                                       WebSocket or TLS)        it listens)
```

## What you get

- **The speed of several downloads from one tunnel.** On the same fibre line, one connection carried about 340 Mbit/s; the
  same traffic over udp2nlane's four lanes carried 456 to 486.
- **A lossy line that still runs.** With 1 % of packets lost in each direction, the tunnel still moved 209 Mbit/s of a
  200 Mbit/s target; plain WireGuard fell to 5.
- **It works where UDP is blocked.** Lanes can be TCP, WebSocket or TLS on port 443, and on a real line the TLS lanes ran at
  about the same speed as TCP lanes. With automatic fallback on, a tunnel whose UDP gets blocked moves to TCP by itself and
  moves back later.
- **Nothing to open at home.** The client always dials out; only the server on your VPS listens.
- **Latency that stays low while you download.** In the lab, a ping during a full-speed download took 29 ms with udp2nlane's
  send limit and 161 ms without it.

Where each number comes from: [docs/why.md](docs/why.md).

## Is it for you?

- [ ] One tunnel is slow, but several downloads at the same time are fast.
- [ ] Your line loses packets, and video calls or downloads inside the tunnel stall.
- [ ] You are on a network (hotel, office, campus, mobile) that blocks or slows UDP.
- [ ] You cannot open a port at home, but you have a VPS.
- [ ] Your ping jumps as soon as someone starts a download.

**Probably not if** your line is clean with no losses and no per-connection limit (plain WireGuard is simpler and about 1 to
2 ms quicker), your network limits UDP to a low rate (then use TCP lanes), or you need IPv6 lanes today. More in
[limits](docs/handbook/limits.md).

## Five minutes to a tunnel

```sh
# 1. build it (Linux, Rust) and put it on the PATH, on both machines
cargo build --release && sudo install -m 755 target/release/udp2nlane /usr/local/bin/
#    (or take a release asset: udp2nlane-x86_64; udp2nlane-aarch64, static musl, for routers; udp2nlane-aarch64-gnu for
#    aarch64 hosts with glibc such as Raspberry Pi OS or Ubuntu, where the musl build reads the clock by syscall)
#    make a key pair on each side; pubkey prints the public half that the other side needs
udp2nlane genkey > server.key ; udp2nlane pubkey < server.key     # (client.key on the client)

# 2. on your VPS: listen for lanes and hand the packets to the WireGuard there
#    (the file "peers" holds one line: site my-home CLIENT_PUBLIC_KEY)
udp2nlane server -listen 0.0.0.0:8300 -forward 127.0.0.1:51820 -key-file server.key -peers peers

# 3. at home: dial out to the VPS and offer WireGuard a local port
udp2nlane client -listen 127.0.0.1:3400 -connect 198.51.100.10:8300 -key-file client.key -server-key SERVER_PUBLIC_KEY
```

Then point your home WireGuard at the client: `Endpoint = 127.0.0.1:3400` and `MTU = 1380`.
These lanes are TCP lanes, which use BBR. If the client or server prints `warning: cannot set congestion control "bbr"`
(an unprivileged process on a stock kernel may only choose reno or cubic), the lanes run on the system default; see
[troubleshooting](docs/troubleshooting.md). `udp2nlane client --help` lists every flag with its default.
For UDP lanes, setting your line's rate and measuring the result: [getting started](docs/guide/getting-started.md).

## Behind the curtain

- Each packet goes to whichever lane has the least waiting. [Scheduler](docs/handbook/scheduler.md)
- The receiving side holds early packets and releases them in order. [Architecture](docs/handbook/architecture.md)
- A UDP lane notices a lost packet and sends it again on a different lane. [Repair](docs/handbook/repair.md)
- Each lane limits its own sending rate so the line's buffer stays short. [Cap](docs/handbook/cap.md)

A few words used in the docs:

- **lane**: one connection between client and server; a tunnel uses several.
- **stripe**: spreading one tunnel's packets across the lanes.
- **repair**: resending a lost packet on another lane.
- **cap**: a lane's own speed limit, adjusted all the time, that keeps queues short.
- **relay**: a server that joins two sites which cannot reach each other.

## Where it comes from

udp2nlane was built for one home fibre line with a lossy uplink and for a small router on mobile data. Every change was
measured in a lab and on real lines. Version 0.1.0 is the first release meant to be used: the defaults are the tested recipe,
the numbers in the CHANGELOG come from one build run through the same lab gates, and the open points are listed in
[docs/handbook/limits.md](docs/handbook/limits.md). Both ends must speak the same wire version (0.1.2, every 0.1.1 prerelease, 0.1.1, 0.1.0 and 0.0.60 do).
The whole story is in the [CHANGELOG](CHANGELOG.md) and
[docs/why.md](docs/why.md).

## Docs

- [Getting started](docs/guide/getting-started.md)
- How-tos: [client](docs/howto/client.md), [server](docs/howto/server.md), [relay](docs/howto/relay.md),
  [transports](docs/howto/transports.md), [router build](docs/howto/router-build.md), [metrics](docs/howto/metrics.md)
- [Handbook](docs/handbook/README.md) and [troubleshooting](docs/troubleshooting.md)
- [Why, and when not](docs/why.md) and the [measurements](.agent/measurements/README.md)
- [Roadmap](docs/roadmap.md): open ideas, no dates
- [Changelog](CHANGELOG.md), [contributing](CONTRIBUTING.md), [security](SECURITY.md), [licence](LICENSE) (MIT)

## Acknowledgements

Built with the help of Claude (Anthropic) as coding and reviewing agents; their notes are in [`.agent/`](.agent/README.md).
