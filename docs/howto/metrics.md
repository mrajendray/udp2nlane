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

Histograms have buckets 1, 2, 5, 10, 20, 50, 100, 200, 500 ms and no `_sum`.

## The stats line

`-stats 10s` (default) prints the same counters to stderr once per interval, with a per-lane block after `lanes:`.
Healthy: `skipped 0`, `late 0`, `overflow 0`, `rest_bad` near 0, `udp_out_drop 0`. The field list is in
[handbook/architecture](../handbook/architecture.md#counters).

## A quick soak

`METRICS=127.0.0.1:9100 PEER=<far WireGuard address> tests/realworld/soak.sh` prints one line per minute with the key counters
and an idle full-size ping.
