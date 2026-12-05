# Security policy

## Reporting a vulnerability

Please do not open a public issue for a security problem. Report it privately:
- through GitHub's private vulnerability reporting on this repository: the "Security" tab, then "Report a vulnerability"; or
- by opening a draft security advisory there.

Include:
- the version (`udp2nlane --version`);
- your setup: transports, client, server or relay;
- what you did, what happened and what you expected.

The maintainer will acknowledge the report and keep you informed in the advisory. This is a one-person project, so there is
no formal response time. Fixes are released as a new 0.1.x version, and the advisory is published when the fix is out.

## Supported versions

| Version | Supported |
|---|---|
| latest 0.1.x | yes |
| older 0.1.x prereleases, 0.1.0-0.1.1, 0.0.x | no: please update |

## Scope

**In scope:**
- the `udp2nlane` binary: client, server and relay modes;
- its lane handshake and authentication, the peers file handling, the metrics endpoint;
- the release assets.

**Out of scope:**
- WireGuard itself;
- the operating system and kernel;
- the TLS library's own bugs (report those upstream; tell us if udp2nlane uses it wrongly);
- denial of service by an attacker who can already drop or delay all of your traffic on the path.

## What udp2nlane protects, and what it does not

**Encryption of your traffic comes from WireGuard.** udp2nlane carries datagrams that are already encrypted and adds no
encryption of its own to the payload. The confidentiality and integrity of the tunnelled traffic are WireGuard's.

**udp2nlane's own security is about who may open lanes and how lanes resist abuse:**
- **Identities:**
  - Every end has an Ed25519 key pair. A client proves its identity to the server (it must be listed in the server's peers
    file), and the server proves its identity to the client (`-server-key`).
  - A lane of another key cannot join a session, and a client refuses a server that cannot sign with the expected key.
- **UDP lanes:**
  - a stateless SipHash cookie as the challenge, so a spoofed source cannot make the server keep state;
  - an ephemeral X25519 exchange bound into the Ed25519 transcripts;
  - a SipHash-2-4 tag on every datagram header, verified before the header is parsed.
- **wss lanes:**
  - TLS (rustls) with a pinned certificate (`-tls-pin`) or a CA file (`-tls-ca`).
  - TLS makes the lane look like HTTPS; the Ed25519 handshake inside still decides who gets in.
- **Resource limits:**
  - handshake rate limits per source address, and per-source buckets on device ports;
  - datagrams over 16,383 bytes refused;
  - bounded queues.

**Not externally reviewed.** The lane authentication described above was designed and written for this project: the handshake,
the cookies and the SipHash datagram tags. It uses standard primitives from maintained crates, but neither the protocol nor
its implementation has had an external review or audit. Treat it as such.

Known limits are listed in [docs/handbook/limits.md](docs/handbook/limits.md); the protocol is described in
[docs/handbook/security.md](docs/handbook/security.md).

## Handling keys

- `udp2nlane genkey` writes a private key with mode 0600 (umask 077).
- Keep private keys out of version control, logs and shell history. Pass them by file (`-key-file`), never on the command line.
- The peers file holds public keys only. It is re-read when it changes, so a site can be revoked without a restart.
- Bind the metrics endpoint (`-metrics`) to loopback unless a scraper on another host needs it.
