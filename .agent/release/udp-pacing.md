# Pacing the UDP lanes (design note, branch `0.1.2-dev`, no code)

Status: NOTE for the thinker's review. No code before that review; the 0.1.2 hold stands. The code read is of `src/ulane.rs`
(`writer`, `send_batch`, `repair`, `pto_fire`) and `src/main.rs` (`lane_cap_loop`, `Session::pick`, `bucket_take`, `set_pacing`)
at 1874eb4.

## The finding this answers

On the real path (the 5G router <- the relay, plain iperf3 UDP, `-l 1300`, 20 s per cell; the thinker's runs):

| Rate | Smooth | Bursts of 32 | Bursts of 128 |
|---|---|---|---|
| 195 Mbit | 1.7 % | 6.3 % | 9.8 % |
| 65 Mbit | 0.27 % | 6.5 % | |

Loss follows the burst size, not the rate: at one lane's rate, bursts of 32 cost about 24x the smooth loss (65 Mbit). The UDP
lanes judge 2-9 % loss on that path. So the lanes' own bursts are the likely cause of the path-wide loss, the loss cuts and the
loss-lock starvation.

## 1. Where bursts come from today

The rate control and the wire timing are separate. The cap decides how much a lane may take over 10 ms. Nothing decides
when inside those 10 ms the datagrams leave.

**a. The writer: one batch of up to 32 datagrams at line rate (the main source).**
- `ulane::writer` wakes on a frame and takes everything queued, up to `BATCH = 32` datagrams. It does not wait for more,
  except for the thin-traffic gather below.
- It sends them with one `sendmmsg`.
- With `-lane-gso 1`, the default since 0.0.57, `send_batch` turns each run of equal-size datagrams into one message with
  `UDP_SEGMENT`. Under bulk traffic every datagram is full size, so a batch is one 32-segment skb. The kernel segments it and
  the NIC sends it back to back at line rate.
- Then the writer loops at once. While the lane queue holds frames, the wire sees 32-datagram trains, separated only by the
  writer's own loop time.
- Numbers, for 32 x 1450 B = 46 KB:
  - At 1 Gbit line rate the train lasts 0.37 ms.
  - At a 195 Mbit lane rate the bottleneck needs 1.9 ms to drain it, so the train puts about 37 KB into the bottleneck
    queue per lane.
  - Three lanes whose trains coincide put about 110 KB into the queue at once. That is more than a 64 KB buffer (job 302's
    model).
- The lane queue is not empty in bulk. The queue limit is `cap x 25 ms / 1400` frames, 16-256, and qlen > 0 at a window's
  end is the most common reason a lane counts as limited. So under load the writer almost always has 32 datagrams to take.

**b. The thin-traffic gather (`-lane-gather-us 1000`) makes batches bigger at low rates.**
- Below `GATHER_OFF_PPS` (16 thousand datagrams a second per lane, about 186 Mbit) the writer waits up to min(1 ms,
  7 datagrams at the lane's rate) to collect about 7 datagrams per batch.
- At 65 Mbit (5.8 thousand a second) that is about 1.2 ms, so bursts of about 7 even when the queue is short.
- Above about 186 Mbit the gather is off, and the backlog alone makes the 32-trains.

**c. The cap allowance: 2 ticks (20 ms) of the cap, refreshed every 10 ms (`lane_cap_loop`).**
- Every 10 ms tick, `cap_allow = cap x 125 x 0.02` bytes and `cap_base = d_bsent`.
- `pick()` skips a lane once `sent since the tick + qlen x 1400 > allow`.
- This bounds admission into the lane queue to 20 ms of the cap per 10 ms tick:
  - 65 Mbit: 162 KB, about 116 datagrams;
  - 195 Mbit: 487 KB, about 350 datagrams.
- The tick is a tokio `sleep(10 ms)`, so it is also late by up to a timer quantum.
- The allowance does not time the wire. It only lets a backlog form, which (a) then sends as 32-trains.
- The session bucket (`bucket_take`: depth 5 ms of the session rate, overdraft 1 ms) smooths admission at the intake to about
  1 ms granularity. But under the cap the bucket rate is min(ceiling, the sum of the caps). Without `-rate-total`, which is
  the lab's gates and the relay's default sessions, it rarely binds.

**d. Repair: retransmits skip the cap and the lane's queue limit.**
- `repair()` charges the bucket (exempt) and enqueues each lost frame with `pick(Some(l), fast = true)`.
- That pick ignores the allowance and the queue limit, and the frame goes to the FRONT queue (`ftx`).
- `pto_fire` with the tail repair judges up to `-lane-probe-run` (512) stored datagrams lost in one probe, once the evidence
  wait has passed. All of them come back as frames at the front of some lane, and the writer sends them as back-to-back
  32-trains.
- This is a burst that loss itself triggers, so it can feed on itself: bursts cause loss, the loss is repaired in a burst,
  and that burst causes more loss.

**e. Acks, keepalives, probes.**
- A standalone ack goes out alone from the writer's timer branch, or as one more datagram at the end of a batch.
- Keepalives go out one at a time.
- Neither adds a train.

**f. The fast path and hedge.**
- Frames up to `-fast` bytes (150) skip the cap and go to the front of the least-loaded lane.
- With `-hedge 1` a twin goes to a second lane.
- They are small and few (pings, TCP acks inside the tunnel). They add no train of their own, but they ride inside the
  writer's batches.

**g. What is NOT a burst source today.**
- `-pacing-total` calls `set_pacing`, which sets SO_MAX_PACING_RATE only on TCP lane sockets (`tcp connect` and the server's
  accept). UDP lane sockets are never paced.
- The relay's NIC runs pfifo_fast, so nothing on the host paces any socket.

**Summary.** The unit of a burst is the writer's batch: one GSO skb of up to 32 segments, sent at line rate, repeated while a
backlog exists. Admission (allowance, bucket) shapes the backlog, not the wire. Repair adds 32-trains on top whenever loss
is judged.

## 2. Options

The target: a lane's burst at its cap rate stays at or under about 4-8 datagrams, with no new dependency on the host's qdisc.

### (a) SO_MAX_PACING_RATE = the lane cap on each UDP lane socket (kernel pacing)

- **Mechanism:**
  - Set `SO_MAX_PACING_RATE` on the lane socket to the cap, and update it when the cap moves (at most every window).
  - For UDP the kernel does nothing with it by itself. Only the `fq` qdisc reads `sk_pacing_rate`; TCP's internal pacing
    fallback is TCP only.
  - So it paces nothing without `fq` on the sender's egress NIC.
- **Host dependence:**
  - The relay's NIC is pfifo_fast today.
  - The router (OpenWrt) defaults to fq_codel on its WAN, which does not pace either.
  - Every host would need `tc qdisc replace dev X root fq`, which is a setup step, and on the router it would replace the
    queue management the operator chose.
- **Precision:** fq paces per skb, and a GSO skb is one unit. A 32-segment skb still leaves as a 46 KB train, followed by a
  pause 32 times longer. So it also needs smaller GSO runs ((d)) to help.
- **The decisive problem on the server:**
  - The server's UDP lanes of every session share ONE listen socket (`USock { sock, peer: Some(..) }`).
  - SO_MAX_PACING_RATE is per socket, and fq takes the socket as the flow.
  - So the rate would pace the sum of all lanes of all sessions as one flow, with no per-lane pacing.
  - Per-lane pacing in this mode would need per-lane connected server sockets: a larger change, and a change of how the
    server demultiplexes.
- **CPU:** none in the tool. fq itself is cheap.
- **Interaction:** the cap loop would push its cap into the socket. The delay measurements stay correct, because the RTT is
  stamped at the writer, so the fq queueing time is counted as path queue: a small bias towards delay cuts.
- **Verdict:** not as the first step. It is qdisc-dependent and wrong on the shared server socket.

### (b) SO_TXTIME / EDT (per-datagram departure times)

- **Mechanism:**
  - Set `SO_TXTIME` on the socket and send each datagram (or GSO skb) with an `SCM_TXTIME` cmsg naming its departure time.
  - `fq` (EDT-aware since 4.20) or `etf` holds it until then.
  - With a shared socket the times are per packet, so per-lane pacing works on the server too.
- **Host dependence:** needs fq or etf on the egress NIC, as (a). Without one the timestamps are ignored and the datagrams
  go at once, so a silent no-op on the relay today and on OpenWrt's fq_codel.
- **Precision:** fine (fq's horizon, µs). But a GSO skb carries one time, so the train within it remains. It needs runs of
  4-8 too.
- **CPU:** one cmsg per message, negligible. Fewer segments per GSO message costs syscalls (below).
- **Verdict:**
  - The best precision for the least CPU where fq exists.
  - Not the first step, for the qdisc dependence.
  - A good second step: the same writer change as (c), with the departure time handed to the kernel instead of slept on,
    when the socket accepts SO_TXTIME and the operator installed fq.

### (c) User-space pacing in the writer (a per-lane token bucket released in runs of N)

- **Mechanism:**
  - The writer keeps a per-lane bucket at rate R = the lane cap x g. Here g is a small gain such as 1.25, so pacing shapes
    the micro-timing but the cap stays the rate control.
  - The bucket's depth is N datagrams (N = 8 to start; 4 and 16 in the lab).
  - A batch is cut into runs of at most N datagrams. A GSO message carries at most N segments, so `send_batch` limits run
    length.
  - Before each run the writer waits until the bucket holds the run's bytes.
  - Every datagram the lane sends draws from the bucket, so the pacing covers retransmits and repair runs too: they all
    pass the writer.
  - Fast-path frames and standalone acks are charged but never wait. The bucket may go negative by one run, so a ping is not
    delayed behind pacing.
- **Timer precision:**
  - Tokio's timer wheel has 1 ms granularity: `sleep` rounds up to the next millisecond.
  - The spacing needed for runs of 8 datagrams of 1450 B is:

    | Lane rate | Spacing |
    |---|---|
    | 65 Mbit | 1.4 ms |
    | 195 Mbit | 0.48 ms |
    | 300 Mbit | 0.31 ms |

  - With tokio `sleep` alone, a 1 ms quantum gives runs of about cap x 1 ms: 17 datagrams at 195 Mbit, 26 at 300. That
    halves today's 32 but misses the 4-8 target above about 100 Mbit.
  - For sub-millisecond waits: a per-lane `timerfd` (CLOCK_MONOTONIC, `timerfd_settime` absolute) registered with tokio's
    `AsyncFd`.
    - It is woken through the same epoll as the sockets, with hrtimer precision.
    - Linux's default timer slack is 50 µs; `prctl(PR_SET_TIMERSLACK)` can lower it per thread, not needed at first.
    - No new thread, no spinning, no new crate (libc has `timerfd_create`/`timerfd_settime`).
  - Rule:
    - waits of 1 ms or more use tokio `sleep_until` as today;
    - shorter waits use the timerfd;
    - a wait under about 50 µs is not taken: the run goes, and the bucket carries the debt.
- **CPU, the cost to watch** (the router sends the uploads; the relay the downloads):
  - **Wake-ups:**
    - One per run instead of one per batch: at the router's lane rate of about 10 thousand datagrams a second, 1,250 a
      second per lane with N = 8.
    - A timerfd wake-up plus the epoll round is a few µs on x86 and roughly 10-20 µs on the MT7981B's A53 cores, my
      estimate, to measure.
    - That is about 1.2-2.5 % of one core per lane on the router. Two lanes upload, so 2.5-5 % of one core of two, under the
      5 % bar for a two-core host only at the low end.
  - **Syscalls and GSO:**
    - `sendmmsg` with runs of 8 instead of 32 is four times the calls.
    - GSO amortises the per-skb cost over 8 segments instead of 32. Most of GSO's gain comes from the first several
      segments, so I expect a small cost, but on the router it is unmeasured.
    - The 0.0.56/57 measurements: GSO off was 0.67-0.70x of TCP lanes on a 2 vCPU VPS. GSO with 32 restored parity.
    - N = 8 sits between and must be measured on both hosts.
  - **GRO on the receiver** (the router, for downloads):
    - Paced datagrams arrive with gaps, so GRO coalesces at most a run.
    - Today the lab sees about 9 datagrams per received message, so runs of 8 should keep that close.
    - Runs of 4 would roughly halve GRO's batching and raise the router's receive CPU, which is its known ceiling (~200
      Mbit).
    - This argues for N = 8, not 4, as the default.
- **Interaction with the cap loop and delay cuts:**
  - **Timestamps:**
    - The writer stamps `sent_ns` (RTT, loss-judgement time) at batch build.
    - With pacing, a batch's later runs leave up to (batch / N - 1) x spacing later: 3 x 0.48 ms at 195 Mbit.
    - The stamp must move to the run's actual send, or the RTT includes the pacing wait and reads as path queue (false
      delay cuts).
    - The store entry (`Ent.sent_ns`) and `sent_ns[pn % RING]` are written per datagram already, so stamping per run is
      local to the writer.
  - **Queue and allowance:**
    - Pacing at g x cap with g = 1.25 does not hold a lane below its cap. The bucket refills faster than the allowance
      admits.
    - So `qlen` is the backlog as today, and the `limited` signal and the queue limit keep their meaning.
    - If the lab shows the allowance's 20 ms admission plus pacing building a standing lane queue, the allowance can drop to
      one tick. That is a later step.
  - **Loss judgement:** fewer, shorter trains mean fewer drops at the bottleneck. The loss cut and the loss-lock should
    fall, which is the point.
  - **Repair:** a 512-datagram probe run is spread at g x cap instead of 16 back-to-back trains, so repair stops causing
    its own loss.
  - **Gather:** at a low rate the gather (≤ 7 datagrams) already makes small runs. It stays as is: the pacing bucket only
    bites when a run is ready and the bucket is empty.
- **Verdict:** no host dependence, per-lane on the shared server socket too, covers every send path. Costs CPU that must be
  measured on the router.

### (d) Simply smaller bursts (GSO run limit and a 1-2 ms allowance)

- **Mechanism:**
  - Cap a GSO message at N segments and a writer batch at N datagrams.
  - Shrink the allowance to 1-2 ms of cap, refreshed every 1 ms.
- **What it buys:**
  - The GSO limit alone turns one 32-segment train into four 8-segment skbs.
  - But the writer still hands all four to the kernel in one `sendmmsg`, and the NIC sends them back to back. On the wire
    that is still a 32-train with three tiny gaps.
  - The batch limit alone makes the writer loop: the next batch follows after the loop time (µs), still a train.
  - The 1 ms allowance only spaces admission into the queue, and a backlog in the lane queue is drained at line rate
    anyway. It also needs a 1 ms tick in the cap loop, 1,000 wake-ups a second per session on a 1 ms tokio granularity,
    for effectively the tokio-only form of (c).
- **Verdict:** cheap, but not enough alone. Bursts come from draining a backlog without a clock, and only a clock between
  runs (c or b) breaks the train. Its GSO and batch limits are part of (c).

## 3. Recommendation

**Do (c) with N = 8 and g = 1.25, waits under 1 ms on a per-lane timerfd, and stamp `sent_ns` per run. That is the smallest
change that meets "a burst of about 4-8 datagrams at the cap rate" without the host's qdisc.**

- **Where:** only `ulane::writer` and `send_batch`.
  - The bucket state is local to the writer task: rate from `l.cap_kbit` (read per run; 0 = cap off, no pacing), depth
    N x 1450 B.
  - `send_batch` gets a run limit.
  - No change to the cap loop, `pick`, the allowance, the bucket or the wire.
  - About 80-120 lines with the timerfd wrapper.
- **When the cap is off** (mixed sessions, `-lane-cap 0`) there is no rate to pace at. Pacing is off, as today. A later step
  could pace at the delivery estimate.
- **Lab switches:**
  - `U2N_CAPX` bit 131072, "no writer pacing", restores today's writer (32-batches, no bucket), for the A/B.
  - For the lab only, `U2N_PACE` = "N,g" to try 4/8/16 and g without a rebuild.
  - It becomes a flag (`-lane-pace-burst N`, 0 = off) only if the lab finds the best N differs by host.
- **Fallback:** if the timerfd cannot be created, waits round up to tokio's 1 ms (runs of about cap x 1 ms). That is still
  better than today and is counted in a new counter (`udp2nlane_lane_pace_coarse_total`).
- **New gauges, metrics only:**
  - `udp2nlane_lane_pace_waits_total`: runs that waited.
  - `udp2nlane_lane_pace_wait_seconds_total`: time waited, so the CPU and wait share can be read.
  - The existing `udp_send_datagrams_total / udp_send_messages_total` ratio shows the run length.
- **Later, not in the first cut:**
  - (b) SO_TXTIME on hosts with fq: the same run cutting, the departure time handed to the kernel instead of the timerfd.
    Less CPU, better precision.
  - The allowance at one tick, if the A/B shows a standing lane queue.

## 4. The lab test

Model: job 302 (300 Mbit bottleneck with a 64 KB buffer, running now). If it reproduces the router's path, meaning lanes judging
several % loss where a paced UDP stream at the same rate loses well under 1 %, it is the A/B model.

**Arms, 3 UDP lanes, the default command line (no `-rate-total`, as the gates):**
- B: today, U2N_CAPX = 464 + 131072.
- P8: pacing N = 8, g = 1.25.
- P4 and P16, to find the knee.
- A plain-WireGuard arm as the latency reference.
- Download and upload.

**Read per arm:**
- **Loss:**
  - judged loss per lane (`udp_lost` / sent);
  - the loss cuts (`lane_cap_cuts_loss_total`);
  - starved lane-seconds.
- **Goodput and latency:** goodput; ping p50 and p95.
- **Send shape:**
  - datagrams per send message (the run length);
  - the GRO ratio on the receiver (datagrams per received message);
  - the pacing waits.
- **CPU:**
  - the tool's CPU on the sender;
  - the receiver's softirq (`/proc/softirqs` NET_RX delta), because pacing lowers GRO coalescing.
- **Bottleneck:** drops at the bottleneck from the model's `tc -s`. Those drops are the direct reading of the burst
  hypothesis.

**Pass, for the first cut:**
- judged loss and loss cuts clearly down;
- goodput within the 5 % bar or better;
- p95 not worse;
- the sender's tool CPU up by less than 5 % of one core per lane on x86.

The router CPU cell (the router uploading on two lanes) is the deciding read for N. It is production data, so informational under
the owner's rule, and it runs only on the owner's word.

**Risks:**
- Router CPU at N = 8, both wake-ups and GSO amortisation.
- RTT stamping: if missed, false delay cuts. The unit test is a paced batch whose later runs carry later stamps.
- g too low turns pacing into a second rate limit below the cap. g = 1.25 is chosen to stay above the allowance's average
  rate; the lab should confirm lanes still reach their caps.

## As built (after the thinker's review)

Code: `src/ulane.rs` (`Pace`, `pace_rate`, `pace_run_limit`, `HrTimer`, the pacing wait in `writer`) and `src/metrics.rs`.
Where it differs from the plan above or adds to it:

**The pacer.**
- It is a debt-form bucket: `next_ns` is the earliest start of the next run, and a run of B bytes moves it by B / rate from
  max(`next_ns`, now).
- An idle pacer saves no credit, so at most one run leaves at once.
- The rate is 1.25 x the lane cap. The cap can sit above the lane's real share, at the ceiling. That is accepted: the job is
  to cut trains into spaced runs. The session bucket (`-rate-total`) still bounds the aggregate, and the cap's allowance still
  bounds what the lane takes.
- No pacing while the cap rule is off.

**The timer.** Every wait uses the per-lane timerfd, not only waits under 1 ms. It costs the same as tokio's timer and is
more precise. Tokio's timer is the fallback, counted as coarse.

**Timing stays out of the measurements.**
- The run is built and stamped only after the pacer lets it go.
- So `sent_ns`, the store entries, the RTT sample (the ack delay of a piggy-backed ack included), `first_out_ns` and the
  probe timer never count pacer time.

**While waiting:**
- An ack that falls due goes out alone. It is charged and never waits.
- A probe that falls due fires.
- A fast-path frame ends the wait and goes as a run of one datagram, charged.
- Other front-queue frames (repairs) are kept for the next run, in order.
- Keepalives are charged and never wait.

**Run length.** At most N = 8 (`U2N_PACE`, lab only, 1-32). It is one fewer when an ack is pending, so a trailing ack
datagram keeps the run at 8 or fewer.

**Repair.**
- Retransmits pass the same writer, so the same bucket paces them.
- **The one place where this changes the shape of a repair is the tail probe.** One probe can judge up to 512 stored
  datagrams lost (`-lane-probe-run`), and their frames used to leave as back-to-back trains of 32. Now they leave in runs
  of 8 at 1.25 x the cap: 512 full datagrams at 100 Mbit take about 47 ms instead of a few ms.
- The repair counters (`retx_*`, `judged_*`, the per-rule counts) are counted in `repair()` and `pto_fire` at judgement
  time, before the pacer, so they read as before.
- The age limit (half the reorder wait) is applied at judgement time too. A frame that ages in the pacer is still sent.

**Switch.** `-lane-pace 0|1`, default 0 (unpaced, batches of 32), since 0.1.1-paceoff and 0.1.2; it replaced `U2N_CAPX` bit 131072.
Why off by default: on a real path the paced writer gained nothing, and a Pi 4 sender was CPU-bound in its single worker. The loopback
bench (`bench_cpu`, one worker) put the paced writer at +23 % (100 Mbit), +90 % (200) and +50-70 % (400) CPU per MB over the
unpaced one. The cost is the worker's sleep and wake-up per run (about 8 us), not the timer syscalls: a periodic timer and fewer
locks (branch `cpu-micro`) saved nothing measurable.

**Metrics:**
- `udp2nlane_lane_udp_pace_waits_total`;
- `udp2nlane_lane_udp_pace_wait_seconds_total`;
- `udp2nlane_lane_udp_pace_coarse_total`;
- `udp2nlane_lane_udp_pace_run_max`, the longest run in the last second: 8 or fewer paced, up to 32 unpaced.

**Tests:**
- `the_pacer_spaces_runs_at_its_rate_and_never_holds_urgent_runs`: the bucket arithmetic (spacing, no credit, slack,
  urgent runs, run limits).
- `the_writer_sends_a_backlog_as_spaced_runs_of_8_or_fewer`, on loopback with a sink on its own thread:
  - paced: 64 datagrams left as 8 runs of 8 over 5.4 ms;
  - the same backlog without the cap: one train of 64, run gauge 32.
  - It passed 30 of 30 repeats.
