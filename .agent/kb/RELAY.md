# udp2nlane relay mode: design (DRAFT for review, nothing coded)

Status: design only. Builds on v0.0.26 (per-client keys with a key id in the handshake, a reserved channel byte in the frame header).
Hard rules from the maintainer: **site-a and site-b never open a WAN port**; all site-to-site traffic goes through the relay; no direct path.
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
`len u16 | seq u32 | [channel u8] | payload`. `len` bit 15 = fast path (no sequence number), bit 14 = a channel byte follows. Channel 0 has no extra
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
### 4.1 Table file (`-relay FILE`, read at start and on SIGHUP; keys stay in `-keys FILE`)
```
# sites are key ids from the key file
site site-a    1
site site-b  2
# site to site: channel 10 at site-a <-> channel 10 at site-b (the same number at both ends is the convention, not a rule)
route  site-a:10  site-b:10
route  site-a:11  site-b:12
# away devices of a site connect to a public UDP port on the relay; their packets go to that site on dynamic channels
device-port  51821  site-a
device-port  51822  site-b
```
- A `route` is bidirectional. Only the two named sites may use it: a datagram arriving on (site, channel) with no route is dropped and counted.
- A site is bound to its **current session**: the newest authenticated session of that key id (a restarted client replaces its old session at once;
  the old one is closed after its lanes die).
- `device-port` opens a public UDP socket. No other public ports exist. Channel 0 is untouched (the relay's own WireGuard, `-forward`).

### 4.2 Datagram path
1. A frame arrives on a lane of session S with channel k, goes through S's reorder buffer (in order per session), then:
   - k = 0: to `-forward` (today).
   - k static with a route to (T, m): handed to T's session as channel m, through T's normal send path (T's bucket, intake queue/CoDel, lane scheduler, own sequence numbers). The relay is a **re-framer**: each hop repairs order and loss independently, and the relay-to-site direction gets its own latency budget.
   - k dynamic: look up the device-address bound to (S, k) and send from the device-port's socket to it.
2. A datagram arrives on a public device-port from address X: look up X; if known, take its channel; otherwise allocate the lowest free dynamic channel of the port's site, bind (X, channel), then send the datagram to the site's current session as that channel. If the site is not connected: drop, count.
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
2. Site to site: iperf3 siteA <-> siteB over the routes, 1 and 8 streams, both directions; goodput and full-size ping against the same lab with a direct veth (expected: two hops of re-framing cost ~one more intake delay, goodput within 5% of the single-hop figure at the same bucket).
3. Device to site: dev -> relay:51821 -> siteA; iperf3 and ping; latency budget.
4. Roaming: during a 30 s iperf3 flow, change the device's source port (conntrack/NAT rebinding or an address change) at t = 10 s; require the flow to resume within one WireGuard keepalive / rekey interval (< 5 s with PersistentKeepalive 5), and the old channel to be freed after 180 s.
5. Two devices on one device-port to the same site: distinct channels, each keeps its own session, replies not mixed.
6. Isolation: a client with another key id sends on a channel it does not own: dropped, `no_route` counted; the unknown-key case is already test 6 of faults.sh.
7. Flood: 20,000 pkt/s of spoofed sources at the device-port while a legitimate device runs: the device keeps its goodput within 5%, `chan_full`/`rate_drop` count the rest, the relay's RSS and fds stay flat.
8. Faults on the relay: kill and restart the relay (epoch reset of both sites, routes come back, devices re-handshake), kill a site client (route_down, then recovery), black-hole one lane of a site.
9. 24 h soak with two sites and one device at 20 Mbit each, as the current soak.

## 7. Work packages (each a version on the 0.0.N line, behind flags)
- 0.0.27: `-relay` table parser (unit tests), `-listen-chan`, `-device-forward`, channel demux in the client and the relay's re-framer for static routes; tests 1, 2, 6, 8.
- 0.0.28: `device-port`, dynamic channels, roaming, limits; tests 3, 4, 5, 7.
- 0.0.29: relay counters in the dashboard, soak; v0.2 is tagged when 2-8 pass and the soak is clean.

## 8. Open points for the review
1. One public port per **site** with dynamic channels (this document) instead of one port per **device** with a static channel each. The dynamic scheme needs no per-device configuration and handles roaming for free; the price is a small state table and the 190-channel cap. If you prefer static, the table gets `device  PORT  SITE:CHAN`.
2. Re-framing at the relay (one reorder/CoDel/bucket per hop) versus forwarding the original frame bytes to the other session (saves a queue, but the two sessions' sequence spaces differ so a re-frame is needed anyway). I assume re-framing.
3. Where the relay's own WireGuard (channel 0) fits when a site is also a relay client: unchanged.
4. The idle timeout (180 s) against WireGuard's keepalives: a device with PersistentKeepalive 25 keeps its channel; an idle one loses it and gets a fresh channel on its next packet, which WG treats as roaming.
