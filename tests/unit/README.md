# Unit tests

The unit tests live next to the code in `src/` (`#[cfg(test)] mod tests` in `main.rs`, `ratectl.rs`, `ulane.rs` and others), as is usual
for a single-binary Rust crate. They cover the frame header and channel byte, the peers-file parser, the handshake signatures
and private key files, CoDel, the loss-share window, the rate controller simulator (loss floor, drops, queue bottleneck, bursty
loss), the WebSocket accept key and masking, and the UDP lane: ack window, loss judging across packet-number wrap, the inflight
sweep, probe timeout arithmetic, SipHash and X25519 reference checks, the stateless cookie and the header tag.

    cargo test            # all of them
    cargo test ratectl    # one module

At 0.0.56 there are 40 tests. A new behaviour behind a flag gets a unit test where the logic can be exercised without sockets;
anything that needs a real path goes to `tests/netns/`.
