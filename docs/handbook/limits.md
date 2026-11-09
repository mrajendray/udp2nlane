# Limits

Known limits at 0.0.57. "Open" means there is no fix yet.

- **No flow fairness.** The traffic is encrypted, so the tool cannot tell flows apart. Shape inside WireGuard (CAKE or fq_codel
  on the WireGuard interface) if you need fairness.
- **UDP-policed paths.** A path that polices UDP upload holds UDP lanes to the police rate (measured: about 58 Mbit where TCP lanes
  got 464-475), and the tool does not detect it; `-transport auto` only falls back on failed connects. Use TCP lanes there. A
  detector for a rate-flat upstream is open.
- **Reordering above about 5 %** is read as loss on UDP lanes (10 %: 58 Mbit, 25 %: 17 Mbit in netns). Open.
- **A standing queue shared with other flows.** With cross traffic through the same bottleneck, 0.0.56 brought UDP lanes to
  203 / 181 Mbit against 110 / 133 for TCP lanes in netns, but latency under wandering delay is still open.
- **TCP lane black hole:** a black-holed TCP lane costs its in-flight bytes (about 1.5 MB at the tested rate); they are replayed
  after the 5 s detection, later than the reorder wait, so they count as loss. A re-dial costs a few hundred packets
  (0.015 %) even with `-lossless`. Open. UDP lanes repair instead.
- **`-rate-auto` is a limiter only**; set `-rate-total` per line.
- **Fast-path frames** bypass CoDel and the bucket (they are counted).
- **CPU on small hosts.** On a 2 vCPU VPS the kernel, not the tool, is the limit: UDP lanes with `-lane-gso 0` (the default until 0.0.56) carried 0.67-0.70x of TCP lanes at 480 Mbit (the receiver gets 1.0 datagram per message); with `-lane-gso 1`, now the default, 387-396 against 383-399 Mbit. The tool itself stays below half a core.
- **CPU on small routers.** On an MT7981B the UDP lane costs about 1.7x plain WireGuard per Mbit, duplex ceiling about 250-265
  Mbit; user space is at its limit there. An in-kernel (eBPF) data path is a planned item, not built.
- **Linux only.** `TCP_INFO` field offsets are hard-coded for 6.x/7.0 kernels.
- **MTU.** No path MTU discovery: the UDP lane datagram size is a constant (at most 1450 bytes, `MTU` in `ulane.rs`) and the tool does not probe the path; keep the WireGuard MTU at 1380.
- **Same version on both ends.** The wire format changed in several 0.0.x versions.
- **Not yet in long production use**; there is no 0.1 release.
