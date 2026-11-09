# Tests

| Level | Where | Needs | Run |
|---|---|---|---|
| Unit | `src/*.rs` (`#[cfg(test)]` modules), see [unit/](unit/) | cargo | `cargo test` |
| Integration | [integration/](integration/) | a release build, python3 | `tests/integration/loopback.sh` |
| Network namespaces | [netns/](netns/) | root (sudo), iproute2, tc/netem, WireGuard tools, iperf3, gcc, python3 | `tests/netns/faults.sh target/release/udp2nlane` |
| Real world | [realworld/](realworld/) | two or three hosts you control, WireGuard, iperf3 | see `tests/realworld/*.sh --help` |

`tests/run_all.sh` runs the unit and integration levels (no root needed). The netns suites change network state inside
their own namespaces only, but they need root; read a script before you run it.
