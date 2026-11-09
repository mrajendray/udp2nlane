# Integration tests

`loopback.sh` starts one server and one client on 127.0.0.1 with fresh keys, sends numbered 1200-byte datagrams into the
client and checks that the server side delivers every one of them, in order. It runs once per lane transport: `tcp`, `udp`,
`ws` and `wss` (the wss server makes a self-signed certificate and the script hands its pin to the client).

    cargo build --release
    tests/integration/loopback.sh                       # all transports
    tests/integration/loopback.sh target/release/udp2nlane udp
    COUNT=100000 PPS=20000 tests/integration/loopback.sh

No root, no namespaces, no WireGuard. Ports from `BASE_PORT` (47000) upward must be free. `KEEP=1` keeps the logs.
