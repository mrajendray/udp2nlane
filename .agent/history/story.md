# How udp2nlane came about

**The problem (2026-11-06).** A site behind NAT on a ~520 Mbit fibre line with a lossy uplink wanted its WireGuard tunnel to a
VPS to give one ordinary TCP stream the whole line, with a loaded latency close to the idle RTT (about 20 ms; goal 25 ms, at
most about 30 ms). Per-flow lanes (several tunnels, one stream each) capped a single stream at one lane's speed; per-packet
striping over TCP reordered packets; MPTCP did not reach the speed.

**udp2ntcp, the prototype.** A Go program striped WireGuard's datagrams over N outbound TCP connections and restored the order
at the far end. It worked on loopback the same day and was ported to Rust (tokio) to take the garbage collector off the packet
path; the Rust port, wire-compatible with the Go one, became 0.0.1.

**The first night (0.0.2-0.0.16).** Each feature was a flag and a lab matrix on the real link, alternating with per-flow lanes so
line drift could not fool the comparison. Never skipping a gap early (0.0.5) stabilised single streams; parity and replay
experiments (0.0.6) were reviewed as the wrong approach and removed. A total pacing cap first brought all four cells (1 and 8
streams, up and down) to about 450 Mbit, then a shared token bucket (0.0.10) and a CoDel intake queue (0.0.11) brought the
loaded latency down; epoch, lossless replay, lane rest across BBR's ProbeRTT and re-dial of weak lanes followed.

**The reference recipe (0.0.17-0.0.25).** Sizes became time at the lane's rate, defaults became the measured recipe (0.0.22),
and a fault suite in network namespaces went into every tag. It found a real bug at once: since 0.0.16 a server restart under
load replayed the old session's frames into the new one (fixed in 0.0.23). On the fibre line the recipe gave 456-486 Mbit at
p50 23-27 ms.

**udp2nlane (0.0.26-0.0.35).** Renamed when lanes stopped being only TCP. Ed25519 identities replaced the shared secret (0.0.27),
a relay mode let two NATed sites meet, a metrics endpoint and static aarch64 builds followed, then WebSocket and TLS lanes with
automatic fallback for networks that pass only HTTP(S).

**The UDP lane (0.0.36-0.0.52).** For a small router on a mobile line the TCP lanes cost too much CPU. A lane carried in UDP
datagrams was designed, reviewed and built in steps: datagrams without repair (0.0.37; its 0.0.38 build failed the router CPU gate
at 2.4x plain WireGuard), then GRO, pooled buffers and GSO (down to about 1.7x), loss repair modelled on QUIC with retransmission on
another lane (0.0.44), a per-lane send-rate cap (0.0.47), UDP in the transport tiers (0.0.48) and lane security with a stateless
cookie and header tags (0.0.52). A user-space hot-path rewrite was measured not to be worth it (the kernel dominated the
router's CPU); an eBPF data path went onto the 0.1 list instead.

**The cap and the standing queue (0.0.53-0.0.56).** Real-link runs showed the cap could go blind when a queue stood longer than
its floor window; a bisect in netns convicted one feature and fixed the floor (0.0.55). Cross traffic and wandering delay were
the next weak cases; 0.0.56 restores cuts that did not help and stops reading spurious retransmits as loss. A lossier path
showed that UDP lanes cannot beat a UDP policer, so TCP lanes stay the tier for such paths.

**How the work was done.** The maintainer set goals and acceptance bars; a reviewing agent wrote or reviewed every design
before code and read every measurement; building agents wrote the code, ran the lab through a job queue and kept these notes.
Every behaviour went in behind a flag, every version got a tag and a fault-suite run, and a default changed only with numbers.
