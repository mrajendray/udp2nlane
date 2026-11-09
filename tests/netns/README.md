# Network-namespace suites

These scripts build small virtual networks with `ip netns`, veth pairs, `tc netem` / `tbf` and WireGuard, run the tool in them
and print PASS/FAIL or measured numbers. They need root (they call `sudo`), iproute2, wireguard-tools, iperf3, gcc (for the
traffic generator `blast.c`) and python3. Everything happens inside namespaces named `u2na`, `u2nb`, `u2nc`, `relay`, `siteA`,
`siteB`, `dev`; the work directory is `/tmp/u2nbench`.

Start with the fault suite, which is run on every release:

    cargo build --release
    tests/netns/faults.sh target/release/udp2nlane                       # nine checks over TCP lanes
    FAULT_TRANSPORT=udp tests/netns/faults.sh target/release/udp2nlane   # the same over UDP lanes (also ws, wss)

| Script | What it checks |
|---|---|
| `faults.sh` | the release gate: lane kill, black hole, server and client restart, sequence wrap, identities, relay routes, metrics, device ports |
| `kill_test.sh`, `ns_blackhole.sh`, `epoch_test.sh`, `restart_only.sh`, `client_restart.sh` | the single fault tests that `faults.sh` runs |
| `keys_setup.sh`, `keys_test.sh` | key pairs for the suites; identity checks |
| `relay_test.py`, `relay_hop.sh`, `relay_faults.sh`, `devport_test.py`, `recv_prime.py` | relay mode: static routes, second-hop cost, relay faults, device ports |
| `ws_test.sh`, `wss_test.sh`, `wss-wrap.sh`, `fallback_test.sh`, `behind_proxy_test.sh` | transports, automatic fallback, reverse-proxy mode (`CADDY=` path to a caddy binary) |
| `udp_test.sh`, `repair_test.sh`, `gro_test.sh`, `cpu_gate.sh`, `attack.py` | UDP lanes: loss repair and cap under shaped links, GRO/GSO, CPU per Mbit, handshake flood |
| `ns_up.sh`, `ns_loss.sh`, `ns_pol.sh`, `ns_wg3.sh` | building blocks: namespaces, loss, policer, WireGuard over the tool |
| `metrics_test.py` | the Prometheus text format of `-metrics` |
| `latency_bar.py` | the latency bar: tier T1 / T2 / T3 / DEGRADED / VOID of one cell from B, L, p50, p95 ([limits](../../docs/handbook/limits.md#the-latency-bar)); `--selftest` checks the rules |

Environment: `U2N_LOCK` (default `/tmp/u2nbench/lock`) is an exclusive lock some suites take so that two runs never share the
namespaces; `/tmp/soak.pause` is created while a suite runs so that a soak on the same host can pause its load.
`U2N_LABKEYS` points `behind_proxy_test.sh` at a directory with a test certificate. Most scripts take more knobs as
environment variables, documented in their first lines.

## Test hooks in the binary

These flags exist for the suites only and are never part of a recipe: `-test-drop-every N` (the writer silently skips every Nth
data frame, to simulate a frame lost on the wire), `-kill-lane0-after` and `-test-kill-rst` (close lane 0 after a time, cleanly
or with a reset), `-test-seq-start` (first sequence number, to cross the 2^32 wrap) and the `U2N_TEST` environment switch of the
key and handshake tests. `U2N_CAPX` (a bit mask of lane cap experiment switches, lab only) is covered separately.

## The latency bar

Every loaded-ping result is judged by the tier rule of [docs/handbook/limits.md](../../docs/handbook/limits.md#the-latency-bar): the scripts print the raw idle ping B (`idle_raw=`) and the raw line loss L (`line_loss=`) beside the loaded p50/p95, and the verdict names the tier per cell (T1, T2, T3, DEGRADED). T3 or better is the release limit, T2 the goal.

## The wander model in gate 4
Gate 4 (a cellular-like wandering delay, one stream down) uses the **smooth** wander (`SMOOTH=1` with `JWANDER=N`: each direction's delay moves 1 ms every 20 ms toward a target redrawn every 100 ms inside 10..10+N ms). The older **stepped** wander (`JWANDER=N` alone: a new random delay every 100 ms) makes packets overtake inside a lane, which a real cellular path does not; plain WireGuard's own p50 then swings between 80 and 165 ms from run to run, so any gap measured against it was noise, and UDP lanes pay about 35 times the spurious loss judgements. The stepped wander stays in the gate as a report line outside the verdict ("overtaking stress": spurious count and goodput of one UDP run).

