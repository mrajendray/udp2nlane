# Troubleshooting

Start with the client's stats line (`-stats 10s`) or the metrics endpoint, and `wg show` on both ends.

| Symptom | Look at | Likely cause and fix |
|---|---|---|
| No lane comes up | the client's stderr, `[lane]` lines (since 0.0.59: a lane that does not come up says why) | `no answer to HELLO (udp blocked, or not a udp2nlane server)`: the path blocks the port (a mobile carrier, a firewall) or nothing listens there or the server is bound to another address: check with `tcpdump` on the server that the datagrams arrive. `handshake failed ...`: wrong `-server-key` (the server cannot prove the key), the client's key not in the server's peers file, or different versions on the two ends (`udp2nlane --version`). `connect or handshake failed on tcp ...`: the same for TCP lanes (connection refused, timeout, reset). `up on ...` and `udp2nlane_lane_up 1` mean the lane is connected |
| `warning: cannot set congestion control "bbr"` when a TCP lane starts (a warning after 0.0.59, a stop up to 0.0.59) | `/proc/sys/net/ipv4/tcp_allowed_congestion_control` | BBR is not loaded or not allowed for an unprivileged process, and the TCP lanes run on the system default: `sudo modprobe tcp_bbr` and add `bbr` to `net.ipv4.tcp_allowed_congestion_control`, or run both ends with `-cc cubic` (`-cc ""` keeps the system default) |
| `unknown flag -X`, `bad value for -X`, `-X needs a value` at start | the command line | a misspelt flag, a value that does not parse, or a flag without its value (every flag takes a value: `-hedge 1`, not `-hedge`); the program stops with exit code 2. `udp2nlane client --help` lists every flag with its value and default |
| wss lanes never connect | client log | `-tls-pin` does not match the pin the server printed, or neither `-tls-pin` nor `-tls-ca` given |
| WireGuard handshake does not complete for tens of seconds after a cold start (relay) | `wg show <iface> transfer` on both sites: received bytes grow in steps of 148, never 92 | both peers have `PersistentKeepalive`; keep it on one side only ([relay](howto/relay.md)) |
| Upload far below the line, UDP lanes | compare a run with `-transport tcp` | a UDP police on the path: use TCP lanes there |
| `skipped` grows | `udp2nlane_skipped_total`, per-lane retransmitted share | real loss beyond what repair covers; on TCP lanes a lane in trouble (re-dial should fire), on UDP lanes check reordering on the path |
| `late` grows | `late_after_skip_*` | frames arrive after their gap was skipped: the reorder wait is too short for the path (check `-wait`, `-rtt-auto`) |
| Loaded latency high | `udp2nlane_intake_sojourn_seconds`, `hold_seconds` | no `-rate-total` (the lanes fill the bottleneck queue) or `-rate-total` above the line's rate; lower it |
| Speed collapses for seconds on upload | `rate_blocked_ms`, per-lane `rb/sb` | one weak lane; make sure `-rate-total` is set so the others take its share |
| Lanes re-dial often | `udp2nlane_redials_total`, `redial_parked_total` | a path with per-flow loss; parked lanes return after 10 minutes |
| UDP lanes far below TCP lanes on a small host (2 vCPU) | `udp2nlane_udp_recv_datagrams_total` / `_recv_messages_total` | datagrams per received message near 1: lane GSO is off or refused (`-lane-gso 0`, or a kernel without UDP_SEGMENT), so the receiver pays per datagram; `-lane-gso 1` is the default since 0.0.57 |
| High CPU on a router | `top`, `cpu_gate.sh` in netns | use UDP lanes, 2 lanes, `-threads 1`, keep GRO/GSO on |
| `oversize` counter grows | WireGuard MTU | a datagram larger than the lane can carry; set the WireGuard MTU to 1380 |
| `udp_out_drop` grows | the local WireGuard | the forward target does not keep up or is not listening |
| `UdpRcvbufErrors` in `nstat`, or a `d` count on the tool's socket in `ss -ulmpn`, with the tool's counters clean | `sysctl net.core.rmem_max net.core.wmem_max`, and `rb` in `ss -ulmpn` | the kernel capped `-udpbuf` (stock Ubuntu: about 416 KB instead of 4 MiB); set both to 16777216 in `/etc/sysctl.d/` and restart the tool |
| One stream from a LAN host through the tunnel is far below the tunnel host's own result, with retransmits, while the tool's counters are clean | `ip route get <far tunnel address>` on the LAN host | the LAN host sends to its default gateway, which hairpins the traffic back to the tunnel host on the same LAN and drops under load; route the tunnel subnet to the tunnel host directly (a static route, or DHCP option 121) |

When reporting a problem, include both command lines (keys removed), `udp2nlane --version`, `uname -r` and the stats lines or
`/metrics` output around the event.
