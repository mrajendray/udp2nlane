# udp2nlane relay mode: design (approved 2026-11-07; static routes implemented in v0.0.27)

Status: design only. Builds on v0.0.26 (per-client keys with a key id in the handshake, a reserved channel byte in the frame header).
Example deployment rule (not of the tool): **site-a and site-b never open a WAN port**, so all their site-to-site traffic goes through the relay.
The tool does not forbid a direct route: the client is structured as a set of **sessions**, each dialled to a far end with its own key, channels and rate
(today the command line starts one; `run_client` takes a list). A direct site-to-site route is simply a session dialled to the other site, which runs the
listener; the relay case is two sites each dialling the relay. A direct route is **supported by structure, not built or tested** now. The relay records each site's
public address and port from its lane connections (`sites_pub`; exposed in the metrics, also the basis for later hole punching).
No WireGuard parsing anywhere: the relay moves opaque UDP datagrams between channels.

## 1. What changes
Today one session = one UDP flow = one WireGuard: the client's `-listen` port is the far end of its local WireGuard, the server's `-forward` is the
relay's own WireGuard (this is **channel 0** and stays exactly as is). Relay mode adds more channels to a session. A channel is a 1-byte number
inside one session; the relay's **channel table** says where a datagram that arrives on (session, channel) goes.

```
site A  WG --UDP--> client A =lanes=> |          | <=lanes= client B <--UDP-- WG  site B
                                      |  RELAY   |
away device --UDP--> public port ---> | table    |
```

## 2. Frame layout (already in v0.0.26)
`len u16 | seq u32 | [channel u8] | payload`. `len` bit 15 = fast path (no sequence number), bit 14 = a channel byte follows. **The two bits are independent and may both be set**: a WireGuard handshake initiation (148 B) and keepalives (32 B) are <= the fast threshold and take the fast path, and on a non-zero channel the frame is `fast + channel`. Tests 3 and 4 depend on it and cover it explicitly (unit test: the header round trip in v0.0.26 already has the combination). Channel 0 has no extra
byte (today's frames, no overhead). Channels 1..255 cost one byte. The channel travels in both directions of a lane: it is the *name of the
conversation inside this session*, interpreted by the end that receives it.

Channel ranges: 0 local WireGuard, 1..63 **static** (site-to-site routes, set in the table), 64..255 **dynamic** (away devices, allocated by the relay).

## 3. The client side (a site)
- `-listen` (channel 0) as today.
- `-listen-chan K:PORT` (repeatable): channel K, local UDP port PORT. The site's WireGuard uses `127.0.0.1:PORT` as the endpoint of the far site.
  Datagrams that arrive on PORT are sent as channel K; frames received on channel K are written to PORT's socket, to the address that last sent
  there (the same rule the client already uses for channel 0).
- `-device-forward ADDR` (e.g. `127.0.0.1:51820`): where frames of **dynamic** channels (64..255) go. The client creates a UDP socket **per dynamic
  channel on first use** (ephemeral local port, connected to ADDR) and sends the frame from it; whatever that socket receives comes back as the same
  channel. To the site's WireGuard every away device is therefore a different source port: roaming works because WG updates a peer's endpoint to
  the source of the last authenticated packet. Idle channel sockets are closed after 180 s (the relay uses the same timer).

## 4. The relay side
### 4.1 Table file (`-peers FILE`, read at start and on SIGHUP; the server key stays in `-key-file FILE`; the one file holds the sites, the routes and the device-ports)
```
# sites are public keys (the peers file, `-peers`); rate = the bucket toward that site (Mbit/s), intake = its CoDel target (ms)
site site-a    <PUBLIC KEY of site-a>    rate 520  intake 5
site site-b  <PUBLIC KEY of site-b>  rate 400  intake 5
# site to site: channel 10 at site-a <-> channel 10 at site-b (the same number at both ends is the convention, not a rule)
route  site-a:10  site-b:10
route  site-a:11  site-b:12
# away devices of a site connect to a public UDP port on the relay; their packets go to that site on dynamic channels
device-port  51821  site-a
device-port  51822  site-b
```
- A `route` is bidirectional. Only the two named sites may use it: a datagram arriving on (site, channel) with no route is dropped and counted.
- A site is bound to its **current session**: the newest authenticated session of that public key (a restarted client replaces its old session at once;
  the old one is closed after its lanes die). This is also the takeover path if a key leaks, so every replacement is **logged** (public key, site name,
  old and new source address) and counted (`site_takeover`); the keys remain the security boundary, there is no extra rule.
- **Per-site rate**: `rate` and `intake` give the site's session its own bucket and CoDel target (today one `-rate-total` serves all sessions of a server). The
  re-framer hands a frame to the destination session's normal send path, so site-to-site traffic into B shares **B's bucket** with B's channel-0 traffic
  (correct: it is B's downlink), never a separate one.
- `device-port` opens a public UDP socket. No other public ports exist. Channel 0 is untouched (the relay's own WireGuard, `-forward`).

### 4.2 Datagram path
1. A frame arrives on a lane of session S with channel k, goes through S's reorder buffer (in order per session), then:
   - k = 0: to `-forward` (today).
   - k static with a route to (T, m): handed to T's session as channel m, through T's normal send path (T's bucket, intake queue/CoDel, lane scheduler, own sequence numbers). The relay is a **re-framer**: each hop repairs order and loss independently, and the relay-to-site direction gets its own latency budget.
   - k dynamic: look up the device-address bound to (S, k) and send from the device-port's socket to it.
2. A datagram arrives on a public device-port from address X (**IPv4 or IPv6**: the device-port socket is dual-stack from the start, X is a full `SocketAddr` in the table, v4-mapped addresses are normalised): look up X; if known, take its channel; otherwise allocate the lowest free dynamic channel of the port's site, bind (X, channel), then send the datagram to the site's current session as that channel. If the site is not connected: drop, count.
3. No parsing: the only inputs are the receiving socket / channel and the table.

### 4.3 Roaming of away devices
A device that changes address (mobile network, NAT rebind) keeps its WireGuard session; its next datagram arrives at the device-port from a **new source (ip:port)**. The relay sees an unknown X, allocates a **new channel** and forwards; the site's client opens a new local socket for that channel; the site's WireGuard receives an authenticated packet from a new endpoint and re-points the peer to it (WG's own roaming). Replies go to the new local port, hence channel, hence X. The old channel idles out after 180 s and is freed. Cost: none beyond the first packet's one extra socket; no state moves, nothing is guessed from content. A spoofed source can at most waste a channel (below).

### 4.4 Limits and protection
- 192 dynamic channels per device-port. When the pool is full the least recently used one is reused only if idle > 30 s; otherwise the new source is dropped (counted).
- New-channel allocation is rate limited (20 per second per device-port, burst 40) and each source address has a token bucket (default 5,000 pkt/s, burst 2,000) so a spoof flood cannot starve legitimate devices.
- Per route and per device-port counters: packets and bytes each way, `route_down` (destination site not connected), `no_route`, `chan_new`, `chan_expired`, `chan_full`, `rate_drop`. Printed in the stats line and logged once a minute.
- Auth: a site can only send on channels of routes it owns, enforced by its authenticated session's key id (the channel byte is not trusted beyond the table).
- Confidentiality is WireGuard's: the relay only ever sees ciphertext. An unauthenticated party can send junk to a public device-port; it is forwarded to the site's WireGuard like it would be to any exposed WG port, and dropped there. A party that sends junk from a source address never bound by a real device only consumes channels (limited above).

## 5. What does not change
Lane scheduling, reorder, CoDel intake, bucket (`-rate-total`), re-dial, lane rest, lossless ring, epoch/restart reset, per-client keys. A relay session set (site A, site B, ...) is just several ordinary sessions with a table between them. `-rate-total` applies per session and per direction; relay-to-site uses the relay's own bucket per destination session.

## 6. Test plan (netns, no link; script `tests/netns/relay_*.sh`)
Topology: namespaces `relay` (public 198.18.1.1), `siteA`, `siteB`, `dev` (an away device), connected through veths with 10 ms delay each; WireGuard in siteA, siteB, dev (dev peers with siteA); three clients/servers: relay server, client in siteA and siteB (no inbound port in siteA/siteB: their firewall drops everything inbound, to prove the hard rule).
1. Regression: faults.sh on the relay binary with an empty table (channel 0 only).
2. Site to site: iperf3 siteA <-> siteB over the routes, 1 and 8 streams, both directions; goodput and full-size ping, **compared with the same two sites each talking to the relay's own WireGuard (channel 0)**, 1 and 8 streams, so the cost of the second hop is a measured number (goodput, full-size p50/p95), written into this document, not an assumption. Pass: goodput within 5% of the single-hop figure at the same bucket.
3. Device to site: dev -> relay:51821 -> siteA; iperf3 and ping; latency budget; the handshake initiation and keepalives take the fast path with a channel byte (counters `fast_rx` on the channel); the same over IPv6 (dev reaches the relay's v6 address).
4. Roaming: during a 30 s iperf3 flow, change the device's source port (conntrack/NAT rebinding or an address change) at t = 10 s; require the flow to resume within one WireGuard keepalive / rekey interval (< 5 s with PersistentKeepalive 5), and the old channel to be freed after 180 s.
5. Two devices on one device-port to the same site: distinct channels, each keeps its own session, replies not mixed.
6. Isolation: a client with another key id sends on a channel it does not own: dropped, `no_route` counted; the unknown-key case is already test 6 of faults.sh.
7. Flood: 20,000 pkt/s of spoofed sources at the device-port while a legitimate device runs: the device keeps its goodput within 5%, `chan_full`/`rate_drop` count the rest, the relay's RSS and fds stay flat.
8. Faults on the relay: kill and restart the relay (epoch reset of both sites, routes come back, devices re-handshake), kill a site client (route_down, then recovery), black-hole one lane of a site.
9. 24 h soak with two sites and one device at 20 Mbit each, as the current soak.

## 6a. Measured so far (netns, 10 ms one-way delay per veth hop, per-site bucket 300 Mbit, WireGuard + iperf3, full-size 1200 B ping; v0.0.29/0.0.30)
**Second-hop cost** (`relay_hop.sh`; 1 hop = site a to the relay's own WireGuard, RTT 20 ms; 2 hops = site a to site b through the relay, RTT 40 ms):

| streams, direction | 1 hop Mbit | 2 hops Mbit | 1 hop p50 / p95 ms | 2 hops p50 / p95 ms |
|---|---|---|---|---|
| 1, up | 277 | 270 | 24.9 / 28.6 | 42.0 / 48.7 |
| 1, down | 281 | 275 | 23.4 / 43.4 | 42.7 / 49.2 |
| 8, up | 277 | 277 | 28.5 / 68.3 | 50.7 / 98.6 |
| 8, down | 277 | 273 | 28.3 / 77.6 | 49.5 / 117.0 |

Goodput is within 2.5% of the single hop (the bucket binds both). The p50 of the relayed path is the single-hop value plus the second path delay (+20 ms RTT): the queueing excess over the idle RTT is 2-10 ms at both, i.e. the second re-framing hop adds about 2 ms to the median. The tails add up: p95 at 8 streams is 68-78 ms for one hop and 99-117 ms for two (two independent hops' tails).

**Relay faults** (`relay_faults.sh`, 5,000 pkt/s of 1,000 B from site a to site b through the route for 26 s): relay killed at 8 s and restarted 1 s later: 98.1-98.7% delivered, 1-2 s without delivery, both sites reconnect by themselves (epoch reset); client b killed at 8 s and restarted at 11 s: 88.0% (the 3 s outage plus 1 s), relay counted 15,232 `route_down` frames while b was away and forwarded again 1 s after b came back; one lane of site a black-holed t=8..20 s with the route up: 99.9% delivered, no outage second.

## 6b. Do not give both WireGuard ends a 5 s persistent keepalive
A WireGuard pair in which BOTH ends have an endpoint and `PersistentKeepalive = 5` can fail to complete the handshake for as long as it runs: measured with no udp2nlane at all (plain veth, 20 ms RTT, kernel 6.8): no handshake in 40 s (the same pair at 0 ms completes at once). The cause (the reviewer's reading, confirmed by the control) is the exact 5 s timer: the keepalive with no session fires on an exact 5.000 s period on both ends, so the initiations cross in flight every round and WireGuard's jittered retry (up to 333 ms) never gets a turn. The same pair with `PersistentKeepalive = 25` (the usual value) completes within the first rounds, and with no keepalive the first packet of traffic starts it. Through the relay it behaves identically (both directions are delivered: the channel byte and the fast path are fine). Rule: use 25 s (or none) on both ends, or make one site passive (no endpoint, no keepalive). The relay soak keeps site b passive.

## 7. Work packages (each a version on the 0.0.N line, behind flags)
- 0.0.27: `-peers` table parser (the sites, routes and device-ports file; the server key is `-key-file`) (unit tests; per-site rate/intake), `-listen-chan`, channel demux in the client and the relay's re-framer for static routes through the destination session's bucket, session takeover log + `site_takeover`; tests 1, 2 (incl. the second-hop measurement), 6, 8.
- 0.0.28: **`-metrics 127.0.0.1:PORT`**: Prometheus text over HTTP, off the packet path (a separate task reading atomics): everything the stats line has (session counters, hold-time and intake histograms as histogram metrics, rate_now, redials/rests/resets) and per-lane values labelled by lane index and local port (bytes sent, retransmitted, rtt, cwnd, ca state, queue depth, resting). The lab then reads the endpoint instead of parsing the stats line (which broke twice on 2026-11-07).
- 0.0.29: `device-port` (dual-stack), dynamic channels, roaming, limits, `-device-forward`; per-route and per-device-port counters in the metrics endpoint; tests 3, 4, 5, 7.
- 0.0.30: soak with two sites and a device, dashboard; relay mode is considered complete when tests 2-8 pass and the soak is clean (no v0.2 tag: everything stays on the 0.0.N line until v0.1 is tagged after a week of use).
- Later (transport abstraction): lanes choose tcp / ws / wss (WSS default port 8443, TLS in the tool; behind a reverse proxy on 443 the socket is only the local hop and the lane rules that act on the path are disabled); ws is a later minor number, not a tag now.

## 8. Decisions (review 2026-11-07)
8.1 dynamic channels per device-port, NAT-style: **approved**. 8.2 re-framing at every hop: **approved**. Amendments 1-5 above are in. Original open points:
1. One public port per **site** with dynamic channels (this document) instead of one port per **device** with a static channel each. The dynamic scheme needs no per-device configuration and handles roaming for free; the price is a small state table and the 190-channel cap. If you prefer static, the table gets `device  PORT  SITE:CHAN`.
2. Re-framing at the relay (one reorder/CoDel/bucket per hop) versus forwarding the original frame bytes to the other session (saves a queue, but the two sessions' sequence spaces differ so a re-frame is needed anyway). I assume re-framing.
3. Where the relay's own WireGuard (channel 0) fits when a site is also a relay client: unchanged.
4. The idle timeout (180 s) against WireGuard's keepalives: a device with PersistentKeepalive 25 keeps its channel; an idle one loses it and gets a fresh channel on its next packet, which WG treats as roaming.

**Server deployment note (UDP lane port).** A server that listens with `-listen-udp` can put a per-source rate limit in front of the socket so a flood of forged datagrams never reaches the process (recipe, not applied anywhere): `iptables -A INPUT -p udp --dport <udp-lane-port> -m hashlimit --hashlimit-name u2nlane --hashlimit-mode srcip --hashlimit-above 3000/sec --hashlimit-burst 6000 -j DROP`. Measured (UDPLANE 21): without it a 50,000 datagrams-per-second flood costs the server about 11 points of a core and nothing else.

## Cold-start note: WireGuard peers that both initiate (2026-11-08, found with relay_hop.sh)
Symptom: after a cold start of both sites the site-to-site WireGuard path (a <-> b through the relay) did not come up for 20-30 s or longer, first pings 3-4 s, the first iperf run 30-40 Mbit. **Cause: WireGuard, not udp2nlane and not the relay.** With `PersistentKeepalive` set on BOTH peers both send a handshake initiation at start; each answers the other's initiation, but each has overwritten its own pending-initiation state, so both 92-byte responses are refused and the pair retries every ~5 s (probe: both sides count rx 148 B per retry, never the 92 B response; relay counters show no route misses). Reproduced WITHOUT udp2nlane on a plain 20 ms veth pair: both peers with keepalive 5 -> no handshake in 30 s in 6/6 starts; only one peer with keepalive -> handshake in 0.3 s in 6/6. Through the relay (UDP lanes, relay restarted every time): both keepalive 5: path up after 23-31+ s in 10/10 probed starts; keepalive 1 on one side only: 3-13 s; one initiator (a: 0): 0.1 s in 20/20.
**Deployment rule:** give `PersistentKeepalive` to ONE side of each site pair (the side that should reach out, usually the one behind NAT), not both; if both need it, start them at different times (more than one RTT apart) or accept the retry delay at cold start.
**Mechanism, precisely:** each side receives the other's initiation, answers it (92 B response) and in doing so drops its own pending-initiation state, so when the peer's response to ITS initiation arrives there is nothing left to complete: both responses are refused, and the keepalive timers on both sides re-fire together about every 5 s, so the collision repeats.
**Operator check:** `wg show <iface> transfer` and `wg show <iface> latest-handshakes` on both sites: both show received bytes growing in steps of 148 (initiations) with no 92-byte response ever received, and latest handshake 0 on both. Fix: keepalive on one side only, then `wg-quick down/up` that side.

## Relay over WSS and mixed lanes (2026-11-09, 0.0.55dev, relay_hop.sh `CT=wss` / `CT_A`, `CT_B`; netns, 10 ms per veth hop, bucket 300 Mbit, 15 s cells)
Both sites on WSS (TLS in the tool, `-listen-wss` on the relay, pinned certificate), PersistentKeepalive on site b only (job 53):

| streams, direction | 1 hop Mbit | 2 hops Mbit | 1 hop p50 / p95 ms | 2 hops p50 / p95 ms |
|---|---|---|---|---|
| 1, up | 277 | 271 | 25.1 / 29.6 | 44.9 / 53.4 |
| 1, down | 281 | 264 | 27.2 / 29.9 | 41.8 / 49.6 |
| 8, up | 278 | 277 | 29.0 / 82.5 | 48.6 / 119.0 |
| 8, down | 281 | 277 | 28.3 / 62.8 | 48.3 / 105.0 |

Bar (two hops >= 235 Mbit, 0.9 x the WS result of 262-272): **met, 264-277 Mbit**, equal to the single hop within 6 %. Cold start: relay path up after **0.1 s** (bar < 2 s). A 60 s run (job 55, 1 stream up): 1 hop 279, 2 hops 269 Mbit, p50 / p95 27.2 / 34.9 and 50.2 / 68.4 ms; **skipped 0** on the relay and both sites at the end of the run. With NO keepalive on either site and `-listen-chan 10:3410:127.0.0.1:WGPORT` (the client knows its WireGuard's address, job 59): path up after 0.1 s, 2 hops 270 Mbit, skipped 0.
**Keepalive side matters in channel mode.** With keepalive on site a only (jobs 50, 51) the pair never came up (`relay path up after 30.2 s, first reply none`, every 2-hop iperf failed): a site client has no local destination for its channel until its own WireGuard has sent one datagram to the `-listen-chan` port, so a site whose WireGuard never sends first drops the other's initiation. Rule: either give the client the WireGuard address (`-listen-chan K:PORT:HOST:WGPORT`, then no keepalive is needed on either site and the 5 s both-ends problem of 6b cannot occur), or put the keepalive on the site that would otherwise not send first.
**Mixed lanes** (site a on UDP lanes, site b on WSS, keepalive on site b only, job 60): 2 hops 277 / 275 / 255 / 272 Mbit (1 up, 1 down, 8 up, 8 down; 1 hop 278-281), p50 / p95 43.5 / 49.9, 45.2 / 49.4, 56.6 / 119.0, 59.0 / 80.1 ms; path up after 0.1 s; skipped 0 on the relay and both sites. Bar (>= 235 Mbit) met in every cell. (A first attempt, job 54, produced no output and was killed by the queue; the cause was the `timeout ... | tail` pipe, see LAB-HANDOVER, not the transport mix.)

## Runbook: the relay on vps-a (lab-vps, 198.51.100.10) with site-a and site-b as relay clients
Prepared 2026-11-09 from the topology session's checklist (`review/topology.md`, sections 3, 7, 8) and the 0.0.55 tag. **NOTHING BELOW HAS BEEN RUN. Every command is marked `[NOT RUN]`; no host was touched; vps-a and site-b stay as they are until the maintainer says go in the terminal of the session that runs it.** Placeholders in `<>`; keys are never written into this file or the repo (paths only). Rule of the maintainer: site-a and site-b open no port on their WAN; vps-a is the one public host. The lab runs nothing on vps-a.
Versions: the 0.0.55 tag on all three hosts (x86 on vps-a and site-a, aarch64 static on site-b: `bin/udp2nlane-0.0.55`, `bin/udp2nlane-0.0.55-aarch64`).

### R0. Facts to confirm first (read-only, before any change)
1. `[NOT RUN]` on vps-a: `ss -lntup` and Traefik's routes; whether the provider has a security group in front. Choose the numbers: `<LANE_TCP>` (relay `-listen`), `<LANE_UDP>` (relay `-listen-udp`), `<PORT_B>` 51820 (vps-a's WireGuard, phones), the Traefik path for ws on 443. The docs list as used or reserved: 8091-94, 8101-8104, 8199, 5299, 8301/8302, 53001/53002, 8443 (lab) and 519xx/520xx.
2. `[NOT RUN]` the list of "vps-a services" (placeholder in the topology) and which of them the sites need.
3. **Answered (the developer, main.rs:520): `-behind-proxy` is process-wide.** It turns off redial, lane rest, weight, rtt-auto, lowat, queue-ms, rate-auto, rcvlowat and the pacing / `TCP_NOTSENT_LOWAT` / `-cc` settings on every lane socket of that server process; it does not touch the UDP-lane cap (`-lane-cap`), and UDP lanes never go through Traefik. There is no per-listener switch (possible later, not planned before 0.1). Decision for the runbook: **default = ONE relay process with rules ON serving the direct paths (UDP and TCP lanes)**; ws behind Traefik is only the fallback of a site that lost the direct path (R6) and runs as a **second server process** with `-behind-proxy 1` on its own loopback port and its own session table. **Cross-process routing gap, stated plainly:** a site connected through the second process has no route to a site on the first (routes live inside one process's table) unless the relay bridges them as a client of the other process; until that is built, a site that fell back to ws can reach vps-a's own services (channel 0) but not the other site, which is the topology's hub-routing fallback (vps-a's WireGuard routes between the sites) and not channel 10.

### R1. Keys and files (vps-a, site-a, site-b); paths only
1. `[NOT RUN]` generate one Ed25519 identity per host: `udp2nlane genkey > <KEYFILE>` (mode 600, never in git); `udp2nlane pubkey < <KEYFILE>` gives the public key. Hosts: relay (vps-a) `/etc/udp2nlane/relay.key`, site-a `/etc/udp2nlane/site-a.key`, site-b `/etc/udp2nlane/router.key`. Each site gets the relay's public key as `-server-key`.
2. `[NOT RUN]` the relay's peers file `/etc/udp2nlane/peers.txt` (re-read when it changes; no restart to add or revoke a site):
```
site site-a    <PUBLIC KEY OF SITE_A>    rate 520  intake 5
site site-b  <PUBLIC KEY OF SITE_B>  rate 400  intake 5
route site-a:10 site-b:10
```
   No `device-port` lines: the phones use hub mode (vps-a's own WireGuard on `<PORT_B>`). The `rate` of a site is its bucket towards that site (Mbit/s): site-a 520 is the fibre (UDPLANE/recipes), site-b 400 is a start value from the 5G baseline (plain WG 308-355 down) to be re-derived on the first week of data.

### R2. Vps-a (production host): relay process and vps-a's WireGuard
Needs: R0 answered, R1 done, a copy of the current vps-a config for rollback (R9 step 1).
1. `[NOT RUN]` install the binary as `/usr/local/bin/udp2nlane-0.0.55` (root:root, 755).
2. `[NOT RUN]` systemd unit `udp2nlane-relay.service` (Restart=always, `User=` a dedicated account with `CAP_NET_BIND_SERVICE` only if a port below 1024 is chosen, otherwise none):
   `ExecStart=/usr/local/bin/udp2nlane-0.0.55 server -listen 0.0.0.0:<LANE_TCP> -listen-udp 0.0.0.0:<LANE_UDP> -forward 127.0.0.1:<PORT_B> -key-file /etc/udp2nlane/relay.key -peers /etc/udp2nlane/peers.txt -metrics 127.0.0.1:9101 -threads 2 -stats 60s`
   (`-threads 2` because the relay serves two sites at once; channel 0 is forwarded to vps-a's WireGuard on loopback, one UDP socket per session, so vps-a runs ONE WireGuard interface with both sites as peers.)
3. `[NOT RUN]` vps-a's WireGuard interface `wghub0` (198.19.0.2/24): listen port `<PORT_B>`, peers site-a (AllowedIPs 198.19.0.1/32, 198.19.100.0/22) and site-b (198.19.0.3/32, 198.19.1.0/24), later each phone (198.19.2.x/32); **no PersistentKeepalive on any vps-a peer**; the site peers' endpoints are learned (WireGuard roams to the session's loopback source). `sysctl net.ipv4.ip_forward=1` and a FORWARD allow between the interface's peers.
4. `[NOT RUN]` firewall: allow `<LANE_TCP>`/tcp, `<LANE_UDP>`/udp and `<PORT_B>`/udp; the hashlimit rule for the UDP lane port from the "Server deployment note" above; metrics stay on loopback.
5. `[NOT RUN]` check: `curl -s 127.0.0.1:9101/metrics | grep -E 'udp2nlane_(uptime_seconds|sessions_lanes_up)'` shows the process up and no sessions yet; `ss -lntup | grep -E '<LANE_TCP>|<LANE_UDP>'` shows exactly one maintainer of each port.
6. Phone cutover (only if the current vps-a is kept rather than reinstalled): the old phone interface wg0 (198.19.80.1/24) is replaced by `wghub0` on 51820, AFTER site-a and site-b work (R3, R4) and BEFORE the phones move (R7); keep the phone keys, change address and peer. On a fresh install just configure 51820.

### R3. Site-a (the first relay client; behind NAT, no inbound port)
Needs: R2 done and checked.
1. `[NOT RUN]` the client: `udp2nlane-0.0.55 client -listen 127.0.0.1:3400 -listen-chan 10:3410:127.0.0.1:<SITE_A_WG_PORT> -connect-udp <VPS_A>:<LANE_UDP> -connect <VPS_A>:<LANE_TCP> -transport auto -lanes 4 -key-file /etc/udp2nlane/site-a.key -server-key <RELAY PUBLIC KEY> -lowat 65536 -fast 150 -batch 32 -hedge 1 -rate-total 520 -metrics 127.0.0.1:9100 -stats 60s`. The address form of `-listen-chan` lets site-a's WireGuard stay passive (no keepalive needed for the channel to open, RELAY "Relay over WSS" note). The site-a recipe is pending the maintainer's lane-type call (UDP2NLANE section 9): if the maintainer chooses TCP lanes, drop `-connect-udp`.
2. `[NOT RUN]` WireGuard `wghub0` (198.19.0.1): peer vps-a, endpoint `127.0.0.1:3400`, AllowedIPs 198.19.0.2/32 + vps-a services + 198.19.2.0/24, **PersistentKeepalive 25**; peer site-b, endpoint `127.0.0.1:3410`, AllowedIPs 198.19.0.3/32 + 198.19.1.0/24, **no PersistentKeepalive** (one keepalive per pair: the keepalive of the site-b pair sits on site-b's side; two both-ends 5 s keepalives can fail to handshake, section 6b).
3. `[NOT RUN]` return path for the LAN: masquerade 198.19.0.0/16 on `wghub0` first, or a route for 198.19.0.0/16 via site-a on the LAN gateway to keep real source addresses.
4. `[NOT RUN]` check: `wg show wghub0 latest-handshakes` shows vps-a within seconds; `ping 198.19.0.2`; relay metrics show one session lane count.

### R4. Site-b (the router; behind double NAT on 5G, no inbound port; never without the maintainer's word in the session that runs it)
Needs: R2 and R3 done; SSH from site-a to the router works over a path that does not depend on the new tunnel until the rollback in R9 is proven (the current `wgold0` stays until step R8).
1. `[NOT RUN]` LAN move 192.0.2.0/24 to 198.19.1.0/24 (router .1) with the watchdog's config revert armed (the router reverts to the last known good config if the tunnel to site-a stays down after a change).
2. `[NOT RUN]` the client (aarch64 static, router profile): `/usr/bin/udp2nlane client -listen 127.0.0.1:3400 -listen-chan 10:3410:127.0.0.1:<SITE_B_WG_PORT> -connect-udp <VPS_A>:<LANE_UDP> -connect <VPS_A>:<LANE_TCP> -transport auto -lanes 2 -threads 1 -hedge 0 -key-file /etc/udp2nlane/router.key -server-key <RELAY PUBLIC KEY> -rate-total 400 -metrics 127.0.0.1:9100`, cap rule 4 at its default (cap OFF gave 257 against 373 Mbit; UDP2NLANE section 9), procd respawn.
3. `[NOT RUN]` WireGuard `wghub0` (198.19.0.3): peer vps-a (endpoint `127.0.0.1:3400`, **PersistentKeepalive 25**), peer site-a (endpoint `127.0.0.1:3410`, **PersistentKeepalive 25**: this is the pair's one keepalive, site-a has none).
4. `[NOT RUN]` check: handshake with vps-a; `ping 198.19.0.1` through channel 10 (path up within 1-2 s expected, RELAY "Relay over WSS": 0.1 s); relay counters `relay_fwd` rising, `relay_no_route` and `relay_down` 0.

### R5. Check of the whole path, still before any user relies on it
`[NOT RUN]` iperf3 site-a <-> site-b through channel 10 for 15 s, 1 and 8 streams (bar: within the site-b acceptance of UDP2NLANE section 9; goodput equal to the single hop within 6 % as in the lab: 264-277 of 300 Mbit); `wg show` handshake ages; relay `skipped` 0; and the lab's fault ideas on a small scale: kill the client at one site (the other keeps vps-a; `route_down` counts), restart the relay (both sites reconnect by themselves within 1-2 s, 98-99 % delivered in the lab).

### R6. Optional, after R5: ws behind Traefik on 443 and the wstunnel last resort
`[NOT RUN]` Traefik path `/u2n` to a loopback `-listen-ws 127.0.0.1:<WS_PORT>` (`-behind-proxy 1` on a SECOND server process with its own `-key-file`/`-peers` copy and loopback `-forward` to the same vps-a WireGuard; the cross-process routing gap of R0.3 applies); the sites add `-connect-wss <VPS_A>:443 -tls-pin ...` or `-tls-ca` as the third tier of `-transport auto`. The wstunnel carrier for plain WireGuard (topology decision 6) and the site-a/site-b watchdogs (route switch, carrier switch, probe back) are a separate build from the topology session, not part of this runbook.

### R7. Phones (hub mode, after R2 step 6)
`[NOT RUN]` each phone: one peer "vps-a" at `<VPS_A>:<PORT_B>`, AllowedIPs per topology section 3, keepalive 25, address 198.19.2.x. Behind site-b the phone's WireGuard is off (ordinary LAN client).

### R8. Retire, only after R4, R5 and the tests of topology section 8 F pass
`[NOT RUN]` stop `wgold0` hub and spokes, free 198.19.82.0/24; remove site-a's masquerade of 198.19.80.0/24 and vps-a's inert NAT rule, each with the maintainer's OK. Not before: the control plane is the router's only remote path today.

### R9. Rollback (written before the first change; every step is the undo of one above)
1. Before R2: `[NOT RUN]` on vps-a, a snapshot of what is about to change: `/etc/wireguard`, the firewall rules (`iptables-save` or the nft ruleset), `systemctl list-unit-files | grep -i wg`, the routing table; stored on vps-a and copied site-a (no keys in the repo).
2. Relay unit misbehaves or a site cannot connect: `systemctl disable --now udp2nlane-relay` on vps-a; `wghub0` can stay down; sites keep their last working state (see 4, 5).
3. Vps-a's WireGuard problems: `wg-quick down wghub0` and restore the snapshot's phone interface (R2.6); phones return to the old address plan.
4. Site-a: `systemctl disable --now udp2nlane-client`, `wg-quick down wghub0`; the site-a LAN is unaffected (it only gains the routes of R3).
5. Site-b: the router's own revert restores the last known good config if the tunnel to site-a stays down; by hand: `/etc/init.d/udp2nlane stop`, `wg-quick down wghub0`, LAN back to 192.0.2.0/24 from the saved config; the control plane `wgold0` is untouched until R8.
6. Open the ports only after R2 step 5; closing them again (`<LANE_TCP>`, `<LANE_UDP>`, `<PORT_B>`) is the first rollback action when the relay is attacked (the per-source hashlimit rule is the second).
