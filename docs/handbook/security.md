# Security

udp2nlane is a transport for traffic that is already encrypted and authenticated (WireGuard). Its own security decides
**who may open lanes** and keeps the public ports cheap to defend; it does not encrypt payloads.

## Identities

Every end has an Ed25519 key pair (`udp2nlane genkey`, `udp2nlane pubkey`). The server lists allowed clients in its peers file;
the client is given the server's public key (`-server-key`).

**TCP / ws / wss lanes (handshake U2N4), per lane:** the server sends a magic and a fresh 32-byte challenge; the client answers
with its public key, session id, lane index and count, a nonce and a signature over all of them and the challenge; the server
looks the key up in the peers file, verifies, and answers with the epoch and its own signature over the transcript; the client
refuses a server that cannot sign with the expected key. A lane of another key cannot join a session.

UDP lane handshake and versions: the HELLO carries a two-byte wire version and the signed transcripts bind it, so a build with a different datagram layout is refused with a message at the first datagram instead of being dropped tag by tag; the refusal is 7 bytes and carries no signature (a magic and the server's version), so an attacker on the path who can forge it can make a client stop with the mismatch message; it cannot admit anyone.

**UDP lanes (since 0.0.52):** the first datagram from a new source gets a **stateless cookie** (SipHash of address, port and a
rotating secret); signatures are verified only when the cookie comes back, and an unvalidated source is never answered with
more than it sent. An **ephemeral X25519** exchange is bound into the Ed25519 transcripts, and the derived lane key gives every
datagram header a **SipHash-2-4 tag**, verified before the header is parsed. The tag protects the lane token, the acks and the
address migration; WireGuard authenticates the payload. Measured: handshake floods at 50 kpps left a 200 Mbit session
untouched (+11 points of one core).

## TLS (wss)

rustls with the ring provider. The client pins the server certificate (`-tls-pin`, SHA-256) or trusts a CA (`-tls-ca`). TLS is
camouflage and a second layer; admission is still the Ed25519 handshake.

## Relay

The relay sees only ciphertext. A site can send only on the channels of routes it owns (enforced by its authenticated key, not
by the channel byte). A newer session of the same key replaces the old one; every replacement is logged and counted
(`site_takeover`), so a leaked key shows up. Device ports accept anything (like an exposed WireGuard port) but limit new
channels and per-source rates.

## Not protected

- Traffic analysis: lane count, packet sizes and timing are visible on the path.
- A compromised private key lets its holder take over that site's session until the key is removed from the peers file.
- The tool has had no external audit. Report problems as described in [SECURITY.md](../../SECURITY.md).
