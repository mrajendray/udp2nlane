# .agent: working material of the AI agents

udp2nlane was developed by the maintainer together with AI coding agents (Claude): a reviewing agent that wrote designs,
reviewed them and judged measurements, and building agents that wrote the code, ran the lab and kept the notes. This directory
keeps what they wrote, so that every design decision and every number in the human documentation can be traced.

It is **not** user documentation (that is `README.md` and `docs/`). The text is dense, dated and written for the next agent or
developer picking up the work: decisions, rejected ideas, measurements with their setups, open points.

| Directory | Contents |
|---|---|
| [kb/](kb/) | design and knowledge base: `UDP2NLANE.md` (the reference page of the tool), `UDPLANE.md` (the UDP lane: design, router gates, repair, cap, every measurement), `REPAIR.md`, `STEP4.md`, `HOTPATH.md`, `FEC.md`, `TRANSPORTS.md`, `RELAY.md` |
| [release/](release/) | design notes of shipped changes that the CHANGELOG, the limits and the code cite (`spurious-plan.md`, `spurious-fix.md`, `standing-queue-cap-delay-cut.md`, `udp-pacing.md`); open ideas are in [docs/roadmap.md](../docs/roadmap.md) |
| [research/](research/) | sync-up notes of the first days (`syncup-udp2ntcp.md`) and rejected experiments kept as source (`experiments/`) |
| [measurements/](measurements/) | the measured tables, extracted from kb/ by topic (real link, router, netns) |
| [history/](history/) | the development story (`story.md`), the per-version notes (`versions.md`: detailed for 0.0.1-0.0.52; later versions are in `CHANGELOG.md` and `kb/UDPLANE.md`), the first design note (`UDP2NTCP.md`) and the Go prototype (`prototype-go/`) |

Conventions in these notes:

- Sites are generic: **site-a** (a fibre site behind NAT), **site-b** (a router on a mobile line), **site-c** (a data-centre host
  on a lossier path), **vps-a** (the server/relay), **lab-vps** (a test server). Addresses are documentation or benchmark ranges
  (198.51.100.0/24, 198.18.0.0/15).
- "job N", "round N", "arm", "matrix" refer to runs of the original lab's job queue; the lab scripts and records themselves are
  not part of this repository. The netns suites in `tests/netns/` are.
- "the maintainer" is the person who leads the project; "the reviewer" is the reviewing agent.

## Rules for adding to it

Tool changes land in this repository; site labs, recipes and per-site configuration live elsewhere. Add a design note to `kb/`
before the code, the measurement under it after, and copy the final tables to `measurements/`. Keep host names, addresses and
keys out.
