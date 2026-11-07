# udp2nlane lane transports: tcp, ws, wss (APPROVED 2026-11-07 with the decisions in section 7; steps 1-3 built in v0.0.33-34)

Maintainer's decisions (2026-11-07): the lane transport becomes an abstraction: **tcp** now, **ws** and **wss** next, a **UDP lane with its own loss repair** later (backlog, after v0.1).
WSS defaults to **our own port (8443) with TLS terminated in the tool**, so the lanes keep their own socket and every per-lane behaviour (BBR, pacing, lowat, tcp_info, rest, re-dial);
**behind a reverse proxy on 443** is the last resort and then the socket is only the local hop to the proxy, so the lane rules that act on the path are disabled.
Fallback per lane: plain TCP -> WS -> WSS after **two failed connects within 10 s**, with a periodic retry of the better transport. One 0.0.N line, all behind flags.

## 1. Where the transport sits
Everything above the lane stays unchanged: frames (`len | seq | [chan] | payload`), the handshake (U2N4: challenge, signatures, epoch), reorder, intake queue, bucket, lane scheduler, lossless ring, metrics.
A lane is today a `TcpStream` split into a reader task and a writer task (`run_lane`). The transport changes only how that byte stream is obtained and carried:

| transport | how the bytes travel | port (default) | notes |
|---|---|---|---|
| `tcp` | the frames are written to the TCP stream as today | `-listen` | unchanged |
| `ws` | one WebSocket connection per lane (HTTP/1.1 Upgrade, `Sec-WebSocket-Protocol: udp2nlane.u2n4`); frames are packed into **binary messages** (many frames per message, up to ~14 KB, as the writer already batches) | 8080 | passes proxies that only allow HTTP |
| `wss` | the same inside TLS (rustls) | **8443** | passes DPI that blocks plain HTTP-looking traffic; the handshake and the WebSocket run inside TLS |

The U2N4 handshake runs **inside** the stream, as the first bytes after the WebSocket upgrade (a binary message each way), so identities, epoch and takeover work unchanged on every transport.
No data-plane crypto is added: TLS is there to look like and pass as HTTPS; WireGuard is still the confidentiality of the payload and Ed25519 the authentication of the lane.

## 2. Server: one listener per transport in the same service
`-listen` stays the plain TCP lane port. New: `-listen-ws ADDR` and `-listen-wss ADDR -tls-cert FILE -tls-key FILE`. All three accept lanes into the **same session table**: the lane's transport is a property of the lane, a session may mix them
(for example three lanes plain TCP and one fallen back to ws). The HTTP side answers only the WebSocket path (`/u2n`) and a boring 404 elsewhere.
TLS certificate: the server loads PEM files (a real certificate for the server's domain, or any self-signed one); the client either verifies it with the webpki roots / a custom CA (`-tls-ca FILE`), or **pins** the server certificate by SHA-256 (`-tls-pin HEX`) so a self-signed certificate works without a CA.
The tool's own identity (`-server-key`) still decides who may talk: a wrong TLS certificate alone never lets anyone in, a right one alone never lets them in either.

## 3. Client: transport per lane, fallback order
Flags: `-transport tcp|ws|wss|auto` (default `tcp`), `-connect HOST:PORT` for tcp, `-connect-ws URL`, `-connect-wss URL` (URL with host and path; the SNI is the host). With `auto` each lane starts with tcp and keeps a small state machine:
- tcp -> ws after two failed connects (or handshakes) within 10 s; ws -> wss likewise; a lane that works stays on its transport;
- every 5 minutes, for a lane on a worse transport, **one probe connect** of the next better one; if its handshake completes the lane moves there (through the usual replacement: the new connection takes over the lane index, the old one is closed after draining);
- the state (current transport per lane, failures, last switch) is in the metrics (`udp2nlane_lane_transport{lane,transport}`) and in the stats line.
A session-wide default is also possible: when most lanes fall back, the others do not wait for their own two failures (a lane starting while its siblings run ws begins at ws).

## 4. Behind a reverse proxy (a reverse proxy on 443): `-behind-proxy 1`
The lane's TCP socket then ends at the proxy, not at the peer. Per-lane rules that read or steer the path through that socket are wrong there:
- `TCP_INFO` based things measure the local hop only: **lane rest** (BBR min-RTT timer), **re-dial by retransmitted share**, **lane weight**, `-queue-ms`/`-lowat-ms` sizing from the delivery rate, rate-auto;
- socket options that act on the wire: `SO_MAX_PACING_RATE` (pacing cap), `TCP_NOTSENT_LOWAT` tuning, `TCP_CONGESTION bbr` (harmless, but pointless on a loopback/LAN hop).
With `-behind-proxy 1` the tool disables exactly these (counters keep running, rules off) and relies on the **bucket (`-rate-total`)** and the **intake queue (CoDel)** for latency, which act before the proxy. Re-dial on **loss of the lane** (not on shares), epoch, lossless replay and the reorder buffer stay.
Expected cost: no BBR ProbeRTT avoidance across the proxy, so the 200 ms stalls come back; the lanes are a last resort.

## 5. Implementation plan (each step its own 0.0.N, flags off by default, netns tests)
1. `LaneStream` abstraction: a trait object / enum over `TcpStream`, `WsStream<TcpStream>`, `WsStream<TlsStream<TcpStream>>` with `AsyncRead + AsyncWrite` and `raw_fd()` for the per-lane socket options; `run_lane`/`reader`/`writer` take it (the reader already parses frames out of one big buffer; the writer already builds batches of up to 14 KB: both fit message framing). Tests: unchanged `faults.sh` on tcp.
2. **ws**: a minimal WebSocket (RFC 6455: client masking, binary messages, ping/pong, close) over the stream; hand-written (about 300 lines) instead of a framework to keep the dependency and CPU cost small; `-listen-ws`, `-connect-ws`. Tests: `faults.sh` over ws (all nine), CPU per packet against tcp, interop with a real client (`websocat`) for the upgrade.
3. **wss**: `rustls` + `tokio-rustls`, certificate files, pinning, `-tls-ca`; `-listen-wss`. Tests: as ws, plus wrong certificate / wrong pin refused, and the identity check still decides.
4. **auto fallback** state machine and its metrics; netns test with a firewall that drops plain TCP to the lane port (and one that also drops non-TLS), expecting convergence to ws, then wss, and the return to tcp after the block is lifted.
5. `-behind-proxy`: the rule set above, tested through a local reverse proxy (Traefik/nginx in a netns, TLS terminated there, `/u2n` forwarded to the tool's ws listener), measuring what is lost.

## 6. Open points for the review
1. Hand-written WebSocket vs a crate (`tokio-tungstenite`): I propose hand-written for CPU and size (the router build is 1.3 MB static today); a crate would be quicker and well tested. Your call.
2. TLS library: `rustls` (pure Rust, static musl-friendly) is assumed; `ring` as the crypto provider builds for aarch64-musl (the router) but adds ~1 MB.
3. Certificate default for 8443: a self-signed certificate generated at first start with its pin printed (so a lab/site-a pair needs no CA), versus requiring files. I propose generating one when no files are given, and printing `-tls-pin`.
4. In `auto`, who decides that a block is lifted: the periodic probe of the better transport (proposed, every 5 min, one lane) is cheap but slow to return; a faster probe (every 60 s) risks flapping on a flaky line.
5. HTTP camouflage: the WebSocket path and a plausible `Host`/`User-Agent`; the minimum is fine for the maintainer's own proxy; real DPI evasion is out of scope.

## 7. Review decisions (2026-11-07) - these replace the proposals above where they differ
1. **WebSocket: hand-written but RFC-correct enough for real proxies**: `Sec-WebSocket-Key`/`Accept`, client masking, fragmentation handled on receive, ping/pong, close. It is tested through a **real proxy (nginx or Traefik in a netns) already in step 2**, not only in step 5: proxies are what complain about a framing bug.
2. **TLS: rustls with the `ring` provider set explicitly** (rustls 0.23 defaults to aws-lc-rs, a cmake/C build, bad on aarch64-musl). The extra ~1 MB is accepted.
3. **Certificate**: self-signed by default; the server prints the pin (SHA-256) at start and the client echoes it when it pins; PEM files for a real certificate; no ACME.
4. **Probe back with backoff**, not a fixed 5 min: first probe 60 s after the fallback, then 2, 4, 8 min, capped at 10; ONE lane probes; if it holds for 60 s the other lanes follow.
5. **Camouflage**: the minimum (path, Host, a plain User-Agent); DPI evasion is out of scope.
6. **Fallback trigger**: two failed connects in 10 s, and ALSO "connected but the lane died within 5 s" counted twice as a failure (a network that RSTs after the first bytes, or throttles without blocking, would otherwise never fall back).
7. **Idle lanes behind a proxy**: on ws/wss send a WebSocket ping every 30 s on a lane that carried nothing (proxies close idle WebSockets, often at 60 s; TCP keepalive does not help through a proxy).
8. **Masking cost** (client side: the router's upload): one random key per message, XOR in 8-byte words, not per byte.
9. **Handshake rate limit per source address on the public ws/wss listeners** (and the same sane limit on the plain listener if it has none): a 404 server on 8443 will be scanned.
10. **`-behind-proxy`**: skip `TCP_CONGESTION`, `SO_MAX_PACING_RATE` and the lowat `setsockopt`s entirely (not only the rules), and say so in the metrics: `udp2nlane_lane_transport{lane,transport,proxied="1"}`.
11. **Order of value**: wss on 8443 is what the router needs on hotel networks; ws on 8080 matters less. If time is short: steps 1, 2 (minimal), 3, then 4 and 5.

## 8. Build log
- **v0.0.33 (steps 1+2)**: `reader`/`writer`/`run_lane` generic over AsyncRead/AsyncWrite halves, `serve_lane` (server handshake) and `client_handshake` shared by every transport; `src/ws.rs` hand-written WebSocket (RFC 6455 accept key test vector, fragmentation, ping/pong, close, masking tested at every offset); `-listen-ws`, `-connect-ws`; 30 s idle ping; per-address handshake limit (64 / 10 s); lossless offsets in wire bytes.
  Verified through caddy 2.8.4 (static binary in /tmp, test only): 120,000/120,000, skipped 0, also with a lane RST. Not yet done: CPU per packet against tcp, wss, fallback, `-behind-proxy`.
- **v0.0.34 (step 3, wss)**: `src/tls.rs` (rustls 0.23 + ring, tokio-rustls, rcgen for the self-signed certificate; no aws-lc); `-listen-wss`, `-connect-wss`, `-tls-cert/-tls-key/-tls-pin/-tls-ca`; pin printed at start and kept in `<key-file>.tls.*`; a byte counter under TLS keeps the lossless offsets exact; the writer flushes each message on ws/wss so "sent" means in the socket.
  Tested: pinned handshake and wrong pin (unit test), direct, wrong pin, RST of lane 0 on loopback. Not yet: wss behind a TLS-terminating proxy (step 5), CPU per packet of tls vs tcp, fallback (step 4). Lesson: `localhost` resolves to ::1 first; the client takes the first address.
- **v0.0.35 (steps 4+5, without the proxy measurement)**: `-transport auto` state machine (`Fb`, `probe_back`), `-behind-proxy`, `-probe-s` (test knob that scales the probe intervals), `tr=` in the stats line, `udp2nlane_lane_transport` and `udp2nlane_lane_ws_overhead_bytes_total` metrics, `U2N_TEST_WS` (test hook: plain `-listen`/`-connect` speak ws; `faults.sh` sets it through a wrapper with `FAULT_TRANSPORT=ws`).
  Tests: fallback_test.sh (tcp -> ws -> wss -> back), faults.sh 9/9 on tcp and on ws, 25 unit tests. Not yet: `-behind-proxy` measured through a TLS-terminating proxy, CPU per packet of ws/wss against tcp and wstunnel (W1 matrix is ready in bufexp2.py).
  Note: a test script of mine with a recursive shell function forked until the host ran out of memory on 2026-11-07 (see memory test-script-hygiene).
- **v0.0.36 (UDP lane step 1)**: `udp2nlane_process_cpu_seconds_total{mode}` and `udp2nlane_wg_in_total` in the metrics, so per-packet CPU is readable from the tool on any host (see UDP2NLANE-UDPLANE.md section 16). faults.sh 9/9, 25 unit tests, metrics families 83.
