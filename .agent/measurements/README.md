# Measurements

| File | What |
|---|---|
| [real-link.md](real-link.md) | WireGuard + iperf3 over real internet paths: recipes, per-flow lanes, ws/wss, wstunnel, UDP lanes |
| [router.md](router.md) | CPU per Mbit and acceptance rounds on an aarch64 router |
| [netns.md](netns.md) | fault suites, loss repair, lane cap, reordering, relay, in network namespaces |

Method, in short: 15 s iperf3 runs (3 s omitted), 1 and 8 CUBIC streams, up and down, a full-size (1200-byte) ping under load,
3 repeats, medians; arms of a comparison alternate in one session so line drift shows up. Site names are generic
(site-a, site-b, site-c, vps-a, lab-vps); lab record paths in the text refer to the original lab and are not in this repository.
