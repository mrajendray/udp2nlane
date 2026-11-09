# Security policy

## What udp2nlane protects, and what it does not

udp2nlane carries datagrams that are **already encrypted** (typically WireGuard). It adds no encryption of its own to the
payload; confidentiality and integrity of your traffic come from WireGuard. What the tool does protect:

- **Who may open lanes.** Every end has an Ed25519 key pair. A client proves its identity to the server (listed in the
  server's peers file) and the server proves its identity to the client (`-server-key`); a lane of another key cannot join a
  session, and a client refuses a server that cannot sign with the expected key.
- **UDP lanes** (since 0.0.52): a stateless cookie (SipHash) as the challenge, so a spoofed source cannot make the server
  keep state; an ephemeral X25519 exchange bound into the Ed25519 transcripts; a SipHash-2-4 tag on every datagram header,
  verified before the header is parsed.
- **wss lanes**: TLS (rustls) with a pinned certificate (`-tls-pin`) or a CA file (`-tls-ca`). TLS makes the lane look like
  HTTPS; the Ed25519 handshake inside still decides who gets in.
- **Resource limits**: handshake rate limits per source address, per-source buckets on device ports, datagrams over
  16,383 bytes refused, bounded queues.

Known limits are listed in [docs/handbook/limits.md](docs/handbook/limits.md). The tool has not had an external audit.

## Handling keys

- `udp2nlane genkey` writes a private key with mode 0600 (umask 077). Keep private keys out of version control, logs and
  shell history; pass them by file (`-key-file`), never on the command line.
- The peers file holds public keys only; it is re-read when it changes, so a site can be revoked without a restart.
- Bind the metrics endpoint (`-metrics`) to loopback unless a scraper on another host needs it.

## Reporting a vulnerability

Please do not open a public issue for a security problem. Use GitHub's private vulnerability reporting on this repository
("Security" tab, "Report a vulnerability"). Include the version (`udp2nlane --version`), what you did, what happened and what
you expected. You will get an answer as soon as the maintainer can look at it; there is no formal response time.

Only the latest 0.0.x version receives fixes.
