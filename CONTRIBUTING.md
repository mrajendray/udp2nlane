# Contributing

Thank you for looking at udp2nlane. This file says where things go and how a change gets in.

## What lives in this repository

- The tool: `src/`, `Cargo.toml`, `build.rs`.
- Its tests: `tests/unit` (pointer to the in-source unit tests), `tests/integration`, `tests/netns`, `tests/realworld`.
- Human documentation: `README.md`, `docs/`.
- Working material of the AI agents that helped build it: `.agent/` (design notes, research, measurements, history).

**Tool changes land here; site labs, deployment recipes and per-site configuration live elsewhere.** A change that only makes
sense for one particular network (host names, addresses, keys, a site's runbook) does not belong in this repository; describe the
generic behaviour instead and keep the site specifics in your own deployment repository.

## Licence

The project is under the MIT licence (see `LICENSE`). The licence may change before the public release; contributions are
accepted under the repository licence at the time.

## How a change is made

1. **Behind a flag first.** New behaviour arrives switched off (or as a new value of an existing flag) until measurements show
   it helps; a default changes only with the numbers that justify it, written in the commit message and `CHANGELOG.md`.
2. **One version per change.** Versions are `0.0.N`; each release bumps `Cargo.toml`, gets a `CHANGELOG.md` entry (what,
   why, measured result) and a tag `v0.0.N` on the commit that names the version.
3. **Tests.** `cargo test` and `tests/integration/loopback.sh` must pass. A change to the lane, the scheduler, the repair or the
   handshake also runs `tests/netns/faults.sh` (TCP lanes and `FAULT_TRANSPORT=udp`); paste the PASS/FAIL lines into the pull
   request. Logic that can be checked without sockets gets a unit test.
4. **Wire compatibility.** If both ends must run the same version after your change, say so in the commit message and the
   changelog.
5. **Style.** `cargo fmt` and `cargo clippy` (see `.github/workflows/ci.yml` for what CI enforces; lint becomes blocking after
   the 0.0.57 merge). Commit messages: plain,
   imperative subject, the reason and the measured effect in the body.
6. **Numbers.** Every number in the docs or the changelog comes from a measurement you can name (netns script and settings,
   or a real-link run with date and setup). Say when a result is lab-only or still open.

## Scrub scan before every push

This repository must not carry anything that identifies a particular private setup: host, site, user or place names,
addresses outside the documentation ranges, e-mail addresses, home-directory paths, keys, or a commit identity other than the
maintainer's. `scripts/scrub_scan.py` checks exactly that, over the objects a push would send, and `.githooks/pre-push` runs it
and refuses the push on a hit. Enable it once per clone:

    git config core.hooksPath .githooks

The same hook refuses a push whose tip still holds merge conflict markers in a tracked file (`scripts/check_conflict_markers.sh [REF]`, also a CI step): a `<<<<<<<` or `>>>>>>>` line at the start of a line.

Run it by hand with `scripts/scrub_scan.py` (everything reachable from HEAD), `--all` (every object) or `--range A..B`. It prints
the check, the object and a count, never the matched text. The words it refuses are kept as salted hashes in
`scripts/scrub_terms.txt`; add one with `scripts/scrub_scan.py --hash WORD >> scripts/scrub_terms.txt`. The allowed commit identity
is in `scripts/scrub_identity.txt`. A hit in the kept history that the maintainer has accepted is listed by check, object
type and full hash in `scripts/scrub_accepted.txt`; it prints as ACCEPTED and does not fail, and the same check on any other
object still does. Use generic names in text and examples: site-a, site-b, vps-a, relay, 198.51.100.x,
198.18.0.0/15, example.org.

## Reporting bugs

Open an issue with `udp2nlane --version`, both command lines (keys removed), the `-stats` lines or `/metrics` output around
the problem, and the kernel version (`uname -r`). Security problems: see `SECURITY.md`.
