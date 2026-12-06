# How to read the metrics

## The endpoint

`-metrics 127.0.0.1:9100` serves Prometheus text at `http://127.0.0.1:9100/metrics` from its own task; nothing on the packet
path waits for it. Bind it to loopback unless a scraper elsewhere needs it.

```yaml
# prometheus.yml
scrape_configs:
  - job_name: udp2nlane
    static_configs: [{ targets: ['127.0.0.1:9100'] }]
```

## What to watch

| Metric | Healthy | Meaning |
|---|---|---|
| `udp2nlane_delivered_total` | grows with traffic | datagrams delivered in order |
| `udp2nlane_skipped_total` | 0, or a few on a lossy line | gaps given up after the reorder wait: real loss as the inner TCP sees it |
| `udp2nlane_late_total` | 0 | frames that arrived after their gap was skipped (dropped) |
| `udp2nlane_redials_total` | rare | lanes reset and dialled again because they retransmitted far more than the others |
| `udp2nlane_redial_parked_total` | 0 | lanes parked for 10 min after 3 re-dials in 5 min |
| `udp2nlane_hold_seconds` (histogram) | mostly < 5 ms | time a datagram waited in the reorder buffer |
| `udp2nlane_intake_sojourn_seconds` (histogram) | around `-intake-delay` under load | time in the CoDel intake queue |
| `udp2nlane_lane_rtt_seconds`, `_cwnd_segments`, `_queue_frames` | per lane, labelled `lane`, `port` | TCP lane state |
| `udp2nlane_udp_sendmmsg_calls_total`, `_send_messages_total`, `_send_datagrams_total`, `_recvmmsg_calls_total`, `_recv_messages_total`, `_recv_datagrams_total` | datagrams per message above 1 on a busy UDP lane | batching of the UDP lanes: with `-lane-gso 1` a sender message holds a run of equal-size datagrams (up to the batch of 32), and with GRO a received message holds several (about 9 on average in the lab runs); a ratio near 1 under load means GSO or GRO is not working on that host |
| `udp2nlane_lane_udp_*` | | UDP lane repair: lost, retransmitted, probe timeouts, handed over, inflight |
| `udp2nlane_lane_udp_pace_run_max{lane}` | 8 or fewer | the longest run of datagrams the lane sent in one go in the last second. The writer paces runs of at most 8 at 1.25 x the lane cap while the cap rule runs; up to 32 without it. `_pace_waits_total`, `_pace_wait_seconds_total` count the pacer's waits, `_pace_coarse_total` waits taken on a 1 ms timer (no timerfd) |
| `udp2nlane_lane_cap_*` | | UDP lane send-rate cap: current cap, floor, cuts by cause |
| `udp2nlane_lane_cap_weight{lane}` | 256 when the caps are equal | the weight `pick()` gives the lane from the caps, x256 (0 = cap rule off). A lane cut far below the others gets up to 4096 and carries little traffic until its cap grows back |
| `udp2nlane_lane_cap_loss_percent{lane}` | below 0.5 | the loss share the cap's growth test reads (the cap grows only below 0.5 %). It is judged once per 1 MB sent, so on a lane carrying little it can be many seconds old |
| `udp2nlane_lane_cap_growth_limited{lane}` | 1 on a busy lane | 1 if the lane counted as limited for cap growth in its last window (its own signal: 80 % of its cap used, frames queued, or the bucket binding); a lane at 0 does not grow |
| `udp2nlane_lane_cap_restores_total` | rare | effect checks that gave the pre-cut caps back because a delay cut did not lower the delay (the queue was not ours) |
| `udp2nlane_socket_rcvbuf_bytes{socket="local"}`, `{socket="lane",lane}` | 2 x what was asked | the receive buffer the kernel granted (Linux reports double the effective size), for the local UDP socket and each client UDP lane's own socket. Below 2 x the request (`-udpbuf`, 4 MiB for a lane socket) means `net.core.rmem_max` capped it; the process also prints one warning at start (see `docs/handbook/limits.md`) |
| `udp2nlane_lane_transport{lane,transport,proxied}` | | the current tier of each lane |
| `udp2nlane_relay_*`, `udp2nlane_site_info` | | relay mode: routes, channels, connected sites |

### Health facts (0.1.2-obs)

New families are labelled by the session labels plus `lane` (no `port`, so a re-dial creates no new series).

| Metric | Healthy | Meaning |
|---|---|---|
| `udp2nlane_lane_state{lane}` | 2 | 0 down, 1 dialing, 2 up, 3 resting, 4 parked (up, but the re-dial rule parked it) |
| `udp2nlane_lane_cap_lane_cuts_total{lane,kind}` | a few per minute under load | this lane's cap cuts, `kind` = `delay`, `loss` or `shared` (a session-wide cut). More than 1/s for 30 s = the cap is flapping |
| `udp2nlane_lane_cap_lane_restores_total{lane}` | rare | cuts given back because they did not lower the delay |
| `udp2nlane_lane_cap_delay_muted{lane}`, `udp2nlane_cap_loss_only` | 0 most of the time | delay cuts are off for the lane / the session (the queue is judged the line's) |
| `udp2nlane_lane_cap_floor_hits_total{lane}`, `udp2nlane_lane_cap_at_floor{lane}` | flat / 0 | cuts the floor clamped; the cap sits at its floor. Rising for long = the cap is stuck low |
| `udp2nlane_lane_remote_info{lane,remote_ip}`, `udp2nlane_lane_remote_port{lane}` | | the far end of each lane (the port is the value) |
| `udp2nlane_transport_level`, `_best_level` | equal | transport rank (0 udp, 1 tcp, 2 ws, 3 wss) now and the best configured; level above best = fallen back (client) |
| `udp2nlane_transport_fallbacks_total`, `_probes_total{result}`, `_next_probe_seconds` | | fallback steps, probes of the better transport, time to the next probe (client) |
| `udp2nlane_socket_drops_total{socket}` | 0 | datagrams the kernel dropped on OUR UDP sockets before we read them (`local`, `lane`, `listen`): the host is the ceiling |
| `udp2nlane_worker_busy_seconds_total{worker}` | rate below 0.9 | busy time per tokio worker; a worker near 1.0 is the ceiling (try `-threads 2` on a multi-core host) |
| `udp2nlane_workers`, `udp2nlane_workers_auto` | | worker threads; 1 if the count came from the auto rule |
| `udp2nlane_process_cpu_seconds_total{mode}` | | CPU of the process, user and system |
| `udp2nlane_intake_queue_peak_bytes` | | peak bytes in the intake queue over the last 5-10 s (up to 0.1.2: since start, now `_total_max`) |
| `udp2nlane_intake_sojourn_max_seconds` | below 20 ms | the longest wait in the intake queue over the last 5-10 s: queueing delay inside the tool |
| `udp2nlane_rate_follow_kbit`, `_line_est_kbit`, `_queue_est_seconds`, `_phase`, `_probes_total`, `_drains_total` | phase mostly 0 | `-rate-follow 1` only: the follower's rate, line and queue estimates, phase (0 cruise, 1 probe, 2 drain); drains should be rare once the queue is gone |
| `udp2nlane_vdso_clock_fast` | 1 | 0 = clock reads are system calls (static musl build on a kernel whose vDSO lacks DT_HASH): use the `-gnu` build |

Histograms have buckets 1, 2, 5, 10, 20, 50, 100, 200, 500 ms and no `_sum`.

## The stats line

`-stats 10s` (default) prints the same counters to stderr once per interval, with a per-lane block after `lanes:`.
Healthy: `skipped 0`, `late 0`, `overflow 0`, `rest_bad` near 0, `udp_out_drop 0`. The field list is in
[handbook/architecture](../handbook/architecture.md#counters).

## A quick soak

`METRICS=127.0.0.1:9100 PEER=<far WireGuard address> tests/realworld/soak.sh` prints one line per minute with the key counters
and an idle full-size ping.
