# Repair (UDP lanes)

TCP lanes get loss repair from the kernel. UDP lanes repair loss themselves, following QUIC's loss detection (RFC 9002) with
one difference: a lost frame is retransmitted on **another** lane.

## Pieces

- **Inflight store.** Every sent datagram's frames stay in a per-lane store (no copy, at most 4,096 datagrams) until they are
  acknowledged or judged.
- **Acks.** The receiver sends an ack block (largest packet number, ack delay, a 1024-bit window) attached to a data datagram when
  it fits, otherwise as its own datagram; at once on a gap and on a 2 ms timer otherwise. Lost acks are covered by the next
  ack's window (netns: 10 % loss on the ack direction, 0 retransmits, 0 skipped).
- **Loss judging** on every ack: packet threshold 3, time threshold 9/8 x max(smoothed RTT, latest RTT). Datagrams that slid out
  of the window unjudged are freed, never retransmitted.
- **Retransmission** to the front of the best other lane, with the same session sequence number, charged to the session
  bucket; two attempts, and not when older than half the reorder wait. Fast-path frames are not retransmitted while hedging.
- **Probe timeout** for tail loss: the two oldest stored datagrams after 2 x RTT + 5 ms, doubling per consecutive probe up to
  x16.
- **Hand-over:** when a lane connection ends, its store moves to the other lanes.
- **Skip notice:** frames the sender gives up are announced (control channel 255), so the receiver skips them at once instead of
  waiting for the reorder timeout.

## Measured (x86 netns, 20 ms RTT, one CUBIC stream unless noted)

| Test | Result |
|---|---|
| 200 Mbit paced, 1 % loss per direction | 209 Mbit with repair; without repair 2; plain WireGuard 5; TCP lanes 200 |
| 8 streams x 25 Mbit, 1 % loss per direction | 211 Mbit; TCP lanes 199 |
| 30 % loss on one of four lanes, 200 Mbit | 210 Mbit |
| 0 % loss | 0 retransmits |
| fault suite over UDP lanes | 9 / 9 |

## Reordering is read as loss

The packet threshold does not adapt to late arrivals yet. In netns with netem reordering on one lane: up to 5 % reordering
goodput stays at 100 Mbit; at 10 % it falls to 58 Mbit and at 25 % to 17 Mbit, because the spurious retransmissions feed the
cap's loss rule. See [limits](limits.md).

Design and review notes: `.agent/kb/REPAIR.md`, `.agent/kb/UDPLANE.md` section 19.
