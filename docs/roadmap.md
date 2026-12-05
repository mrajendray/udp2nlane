# Roadmap

Open ideas, in plain terms. Nothing here is promised or dated. Each item lands as a small prerelease that is measured
before it goes into a numbered release. The wire stays at version 1 throughout 0.1.x. Known limits of the current
release are in [handbook/limits.md](handbook/limits.md); what has shipped is in the [CHANGELOG](../CHANGELOG.md).

## 0.1.x

### Observability
Make the problems we have met readable from the metrics endpoint, without a profiler:
- per-lane counters of the lane cap: cuts by cause (delay, loss), restores, whether delay cuts are muted, hits on the floor;
- a lane state gauge (down, dialing, up, resting, parked) and transport fallback and probe counters;
- kernel socket drops of the tool's own sockets, and the busy share of each runtime worker (a single busy worker is the
  sign that `-threads 2` would help);
- an intake peak that decays, plus the longest time a datagram waited in the intake. The current peak never decays.

### Latency under full load
- **Problem:** under full load UDP lanes sit 12-20 ms above the raw path. The send budget follows the sum of the lane caps,
  and each cap tolerates a few milliseconds of queue before it cuts.
- **Idea:** a budget that follows the measured delivery rate of the line. It holds slightly below that rate, probes upwards
  briefly, and drains when a queue builds. It would ship as an opt-in flag, kept only if it lowers the delay without costing
  goodput.
- The same work covers a path whose delay drifts. Today the cap there either holds back too much or lets a queue build.

### Resilience on networks that change
- **UDP blocked mid-session:** detect it faster and step down to TCP or WebSocket lanes sooner; return when UDP works again.
- **Re-dial rule:** judge a TCP lane by the direction that carries the data. Today a lossy uplink during a download can
  re-dial a healthy lane (see "needless re-dials" in the limits).
- **Policed UDP paths:** some networks police UDP to a low rate. The idea is to detect that from loss that rises with rate,
  and prefer TCP lanes on such a path.

## 0.2: less CPU on small hosts
- **Problem:** on a two-core router or a Raspberry Pi the tool, not the line, is the limit. Every packet crosses the kernel
  twice (WireGuard to the tool, the tool to the lanes).
- **Order:**
  1. io_uring with registered buffers for the local leg and the lane sends, behind a flag, with the current path kept as
     the fallback.
  2. Then, if the router is still far from plain WireGuard, a tc-eBPF send path for fresh data. Repair stays in user space.
- In-process WireGuard and a kernel module are not planned.

## Later, or only on demand
Lane migration across address changes and IPv6 lanes, hole punching between two clients, forward error correction,
and a relay behind an HTTP proxy.
