# Handbook

How udp2nlane works and how to run it well. Read [architecture](architecture.md) first; the other chapters stand alone.

| Chapter | Contents |
|---|---|
| [Architecture](architecture.md) | the datagram's path, wire format, sessions, counters |
| [Lanes](lanes.md) | what a lane is, TCP lane tuning, rest, re-dial, lossless replay, parking |
| [Scheduler](scheduler.md) | intake queue (CoDel), token bucket, lane choice, fast path, reorder buffer |
| [Repair](repair.md) | loss repair on UDP lanes |
| [Cap](cap.md) | the per-lane send-rate cap of UDP lanes |
| [Transport tiers](transport-tiers.md) | udp, tcp, ws, wss; fallback and probe-back |
| [Security](security.md) | identities, handshakes, what is and is not protected |
| [Tuning](tuning.md) | every knob, its default and what it adapts to |
| [Limits](limits.md) | what is known not to work well, and what is still open |

The design notes behind each chapter, with every measurement, are in [`.agent/kb/`](../../.agent/kb/).
