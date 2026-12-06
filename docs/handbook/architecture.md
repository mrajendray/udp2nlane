# Architecture

```
WireGuard --UDP--> client == N outbound lanes ==> server --UDP--> WireGuard      lane = UDP datagrams, TCP, ws or wss
```

udp2nlane takes one UDP flow (normally a WireGuard tunnel), stripes its datagrams over N lanes and delivers them in order at
the far end. The goal it was built for: one unconfigured CUBIC stream inside the tunnel gets the whole line with low latency
under load, with no port opened at the site (all lanes are outbound) and no TCP-splitting proxy (WireGuard stays end to end).
Per-flow lanes pin a stream to one lane; plain per-packet striping reorders; udp2nlane stripes per packet **and** restores
the order.

## A datagram's path

1. **Intake.** The UDP reader takes datagrams in batches (`recvmmsg`, 32). Datagrams of at most 150 bytes (WireGuard
   keepalives and handshakes, small interactive packets) take the **fast path**: sent at once on the two least loaded lanes
   (hedge; WireGuard's replay window drops the second copy), never waiting for order.
2. Everything else enters the **intake queue** with CoDel (target `-intake-delay`, default 5 ms; interval max(100 ms, 5 x RTT)).
   This is the one place where latency is spent on purpose. A safety cap of 250 ms of the rate (or 16 MB) tail-drops.
3. The **dispatcher** takes the head, passes the session's **token bucket** (`-rate-total`, 5 ms deep) and queues the frame on
   the lane with the lowest score (queue depth plus a penalty for a lane that retransmits more than the others). Dead and
   resting lanes are skipped; each lane's queue is bounded in time (`-queue-ms`).
4. The **receiver** keeps out-of-order frames in a ring (0.5 s of packets, 8,192 to 65,536 slots) and delivers in order. A gap is
   skipped only after the reorder wait (clamp(8 x RTT, 500 ms, 1 s)); a frame that arrives after its gap was skipped is dropped,
   so the inner TCP never sees reordering or duplicates.

Details: [scheduler](scheduler.md), [lanes](lanes.md), [repair](repair.md).

## Wire format

- Frame: `len u16` (bits 0-13 length; bit 15 = fast path; bit 14 = a channel byte follows) + `seq u32` (absent on fast-path
  frames) + optional `channel u8` + payload. Overhead 6 bytes per datagram (about 0.4 %); datagrams over 16,383 bytes are refused.
- Channel 0 is the local WireGuard. Channels 1..63 are static relay routes and 64..255 dynamic device channels
  ([relay how-to](../howto/relay.md)).
- UDP lanes wrap frames in their own datagram: `type | token | pn | flags | [ack block: largest pn, ack delay, 1024-bit window] |
  frames`, at most 1450 bytes, with a SipHash tag over the header.
- The handshake (U2N4) authenticates both ends with Ed25519 keys ([security](security.md)). The tool adds no payload
  encryption: lanes carry WireGuard ciphertext untouched.

Both ends must run the same version; several 0.0.x versions changed the wire (see the changelog).

## Sessions

A client opens one session: N lanes with one session id. The server groups lanes by session and gives each session its own
UDP socket towards `-forward`. A lane of another key cannot join a session. Sessions expire after `-session-idle` (24 h) with
no live lane. A server restart is detected through the **epoch** in the handshake: the client resets once and the new
session starts clean (old frames are never replayed into it).

## Threads

tokio runtime with `-threads` workers (default since 0.1.2-obs: 1 on x86, 2 on other arches with 4+ cpus, else 1). One worker was the cheapest per packet on the real link and carried 470+
Mbit with headroom on x86; use 2 above about 500 Mbit there, or on a relay serving several sites. A Pi-class aarch64 host
(Raspberry Pi 4) runs out of one core sooner: one worker carried about 146 Mbit of upload, two about 195 Mbit, and three no
more at about 10 % more CPU per MB, so use `-threads 2` there above about 150 Mbit.

## Counters

The `-stats` line, once per interval:
`delivered reordered late (dropped, dup) skipped drops held fast_tx fast_rx wait oversize hold_hist (<1,2,5,10,20,50,100,200,500,>=500 ms)
hold_max_ms overflow rate_blocked_ms iq_codel iq_cap iq_peak iq_hist rate_now rate_min rate_max rate_changes resets redials rests rest_ok
rest_bad rest_ms retx_segs retx_bytes cwnd4_ep cwnd4_max_ms loss_entries recov_entries fast_drop udp_out_drop chan_drop`; per lane
`up tx rx q wr wb busy rwnd sndl dr pr cw ua ca ns lp rb sb re` (retransmitted share per lane = rb/sb).
Healthy: `skipped 0`, `late 0`, `overflow 0`, `rest_bad` near 0, `udp_out_drop 0`. The same values are on the
[metrics endpoint](../howto/metrics.md).

## Source layout

| File | Contents |
|---|---|
| `src/main.rs` | flags, sessions, handshake, TCP lanes, scheduler, intake, reorder buffer, relay |
| `src/ulane.rs` | the UDP lane: datagram format, acks, loss judging, repair, cap, security |
| `src/ws.rs`, `src/tls.rs` | WebSocket framing, TLS (rustls) |
| `src/metrics.rs` | the Prometheus endpoint |
