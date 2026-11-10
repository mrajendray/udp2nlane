# Public pass: checklist for making the repository public (draft, nothing here is done)

Status: a draft on the branch `public-pass`. The repository goes public on the maintainer's word. The steps run in this order:
the licence decision first; the history rewrite last before visibility changes. Every step names how it is checked.

## 1. Licence (the maintainer decides; no choice is made here)

Today: MIT (`LICENSE`, copyright mrajendray), and `CONTRIBUTING.md` says the licence may change before the public release.

| Option | One line |
|---|---|
| MIT (keep) | Do anything, keep the notice; no patent clause. This is the shortest text and matches "do whatever you want, credit me". |
| Apache-2.0 | Like MIT plus an explicit patent grant and a NOTICE file that keeps the credit visible; longer text. |
| MIT OR Apache-2.0 (dual) | The Rust ecosystem's usual pair: users pick either; two licence files. |
| BSD-2-Clause | Same effect as MIT, with different wording. |
| MPL-2.0 | Changes to the project's own files must stay open; using it in a larger work stays free. |
| GPL-3.0 / AGPL-3.0 | Every distributed (AGPL: also network-served) derivative must be open under the same licence; this excludes closed use. |

After the decision: replace `LICENSE` (and add `NOTICE` for Apache), set `license = "..."` in `Cargo.toml`, update the licence line in
`README.md` (Docs section) and `CONTRIBUTING.md` ("Licence"), and delete the sentence "may change before the public release".
Check: `grep -rn -i licen README.md CONTRIBUTING.md Cargo.toml` names one licence only.

## 2. History rewrite (plan; not executed)

**Why:** the full scan of reachable history (`python3 scripts/scrub_scan.py`) reports one hit: a listed word in the message of
commit `aed7d2f` ("Document -rcvbuf and -sndbuf, ..."). No blob or tree entry name is hit. The rewrite changes that one
message to the generic name `site-c`, and with it the hash of every later commit. The trees, authors, committers, dates and
tag targets' contents stay identical.

**Scope:** 70 commits after `aed7d2f` on main, and the branches `0.0.58`, `0.0.59` and `v0.1-prep`. Of the tags, `v0.0.57`, `v0.0.58`
and `v0.0.59` move; the annotated tags are rewritten with their tagger kept. `v0.0.1`..`v0.0.56` do not change.

**Dry run (done on a throwaway clone, 2026-11-10):**
- scan before: 1 hit; scan after (`--all`, after gc): 0 hits;
- the trees of `main`, the three branches and the four annotated tags are identical before and after;
- one author/committer identity on all commits and one tagger on all 4 annotated tags;
- the rewritten subject reads "... where the home, router and site-c-type recipes differ ...".

**Before:** builders stop pushing; everyone pushes what they have; the thinker announces the freeze. Every clone (the lab
clone included) is deleted and cloned again afterwards, because a pull onto rewritten history would bring the old commits back.

**Commands** (in a fresh scratch directory, outside every existing clone):

```sh
git clone https://github.com/mrajendray/udp2nlane.git pubpass && cd pubpass
for b in $(git branch -r | grep -v HEAD | sed 's#origin/##'); do git branch -f "$b" "origin/$b" 2>/dev/null || true; done
git fetch --tags origin
python3 scripts/scrub_scan.py | tail -1                       # expect: 1 hits
for r in $(git for-each-ref --format='%(refname:short)' refs/heads refs/tags); do echo "$r $(git rev-parse "$r^{tree}")"; done > ../trees_before.txt

cat > ../scrub_msg.py <<'EOF'
#!/usr/bin/env python3
"""msg-filter: replace each word whose salted hash is in MAP with its generic name."""
import hashlib, re, sys
SALT = "udp2nlane-scrub:"
MAP = {"b918b573f817a98776f4": "site-c"}   # the listed hash (also in scripts/scrub_terms.txt) -> generic name
h = lambda w: hashlib.sha256((SALT + w.lower()).encode()).hexdigest()[:20]
sys.stdout.write(re.sub(r"[A-Za-z0-9]+", lambda m: MAP.get(h(m.group(0)), m.group(0)), sys.stdin.read()))
EOF

FILTER_BRANCH_SQUELCH_WARNING=1 git filter-branch -f --msg-filter "python3 $PWD/../scrub_msg.py" \
  --tag-name-filter cat -- --branches --tags --not aed7d2f^

for r in $(git for-each-ref --format='%(refname:short)' refs/heads refs/tags); do echo "$r $(git rev-parse "$r^{tree}")"; done | diff - ../trees_before.txt && echo trees-identical
git for-each-ref --format='%(refname)' refs/original | xargs -rn1 git update-ref -d
git reflog expire --expire=now --all && git gc -q --prune=now
python3 scripts/scrub_scan.py --all | tail -1                 # expect: 0 hits
git log --format='%an <%ae> | %cn <%ce>' --branches --tags | sort | uniq -c   # expect: one line

git push --force origin --all          # main, 0.0.58, 0.0.59, v0.1-prep (+ public-pass if still open)
git push --force origin --tags         # moves v0.0.57, v0.0.58, v0.0.59
```

The pre-push hook (`.githooks/pre-push`) is not active in the scratch clone; the `--all` scan above takes its place.

**After:**
- re-clone every working copy, then check that `git rev-parse v0.0.59` is the same in all of them;
- check that CI on main is green;
- GitHub keeps the old commits reachable by their hash for a while. To make sure no old object stays reachable, the
  maintainer can choose to delete and re-create the repository before making it public (it has no issues or pull requests
  to lose) and push the rewritten clone into it. Or the maintainer can ask GitHub support to purge cached views. This is
  the maintainer's choice.

## 3. Final scrub (the gate; run last, on the rewritten clone)

- `python3 scripts/scrub_scan.py --all`: 0 hits (listed words, IPs outside the documentation ranges, e-mails, home paths,
  keys, foreign identities, AI trailers). The report prints the check names and counts only.
- The term list covers every site, host, user and place name in use today. Before the pass, the thinker adds any newer name
  (`scripts/scrub_scan.py --hash WORD` prints the line; the word itself never goes into the repository).
- `git log --format='%an %ae%n%cn %ce' --all | sort -u`: one identity, the noreply address.
- Release assets (when a release exists): the binaries contain no build paths of the build machine:
  `strings udp2nlane | grep -c "/home/"` is 0 (build with `--remap-path-prefix`, or in CI only).
- GitHub settings, which are not in git: no deploy keys, no secrets in Actions, no webhooks, no collaborators beyond the
  maintainer. The repository description and topics hold no site names.

## 4. README front page

- Status paragraph: the v0.1 text from `.agent/release/v0.1-draft.md` section 1 once 0.1.0 ships; until then, the current
  version (main still says 0.0.56; v0.1-prep has 0.0.59).
- Every number on the front page keeps its row in `docs/why.md` "The numbers on the front page"; recheck each against
  the release's CHANGELOG entry (the v0.1 consistency review lists 15 open mismatches in the draft, limits and changelog).
- The CI badge goes under the title (section 6), and the licence named in section 1 goes in the Docs line.
- Check that every relative link resolves:
  ```sh
  grep -rhoE '\]\([^)#: ]+' README.md docs | cut -c3- | sort -u
  ```
  Then confirm each listed path exists.

## 5. SECURITY.md and CONTRIBUTING.md (both exist; what changes for public)

- `SECURITY.md` already sends reports to GitHub's private vulnerability reporting. The maintainer enables it in the
  settings (Security, "Private vulnerability reporting") before the switch. Add a "Supported versions" line: the latest
  0.x release only.
- `CONTRIBUTING.md`:
  - keep "Scrub scan before every push" and the hook set-up (`git config core.hooksPath .githooks`);
  - add one line: outside contributions come as pull requests, and the scrub scan runs on them in CI as well (needs the CI
    job of section 6);
  - update the licence line (section 1);
  - remove the note that lint becomes blocking after 0.0.57, because it already is.

## 6. CI badge and a scrub job

- Badge, under the title of `README.md`:
  `[![ci](https://github.com/mrajendray/udp2nlane/actions/workflows/ci.yml/badge.svg)](https://github.com/mrajendray/udp2nlane/actions/workflows/ci.yml)`
- Job `scrub` in `.github/workflows/ci.yml` (built on this branch). It:
  - runs the scanner self-test (`tests/integration/scrub_scan_test.sh`);
  - scans everything reachable from the head (tree and every commit message);
  - scans the push or pull-request range.
  It fails on any hit not in `scripts/scrub_accepted.txt`. A pull request is checked at its own head, not at GitHub's
  synthetic merge commit. After the rewrite (section 2), delete the `aed7d2f` line from `scripts/scrub_accepted.txt`.
- Open for the maintainer: under the identity rule, a pull request with commits by anyone else fails the scan. Before
  outside contributions are accepted, decide whether to merge them by squash under the maintainer's identity or to relax
  the rule for pull requests.

- Release workflow `.github/workflows/release.yml` (built on this branch, not yet on main). On a `v*` tag push it:
  - builds the static x86-64 and aarch64 musl binaries from the tag;
  - runs the unit and loopback tests on the x86-64 binary;
  - prints and attaches the sha256 sums;
  - opens a **draft** release with the version's CHANGELOG section. It never publishes.
  It fails when the tag and the `Cargo.toml` version differ. `workflow_dispatch` (input: a ref) is the dry run: it creates a
  draft named `dryrun-<commit>` and no tag; delete that draft afterwards. The dry run was tested once (2026-11-10, through a
  temporary pull-request trigger; the draft was deleted).
  - **The workflow must never have a `pull_request` (or `pull_request_target`) trigger.** On a public repository a fork's
    pull request touching the file would run the release path. With `pull_request` the token is read-only and the run
    fails, but it should not try; with `pull_request_target` it would have write access. Check before every change:
    `grep -n pull_request .github/workflows/release.yml` prints nothing.
  - It lands on main with the public pass, or earlier if the maintainer wants v0.1's binaries built by CI.

## 7. Issue and pull request templates

- `.github/ISSUE_TEMPLATE/bug.md` asks for:
  - `udp2nlane --version` on both ends;
  - the lane transport and count;
  - the client and server command lines, with addresses replaced by documentation ranges;
  - the `[lane]` lines from stderr;
  - one stats line;
  - what was expected.
- `.github/ISSUE_TEMPLATE/measurement.md` asks for: line type and rate, idle ping, plain WireGuard under the same load, the
  lane result, and the latency-bar verdict line (`tests/netns/latency_bar.py`).
- `.github/ISSUE_TEMPLATE/config.yml`: `blank_issues_enabled: false`, and a link to SECURITY.md for vulnerabilities.
- `.github/pull_request_template.md`: what, why, the measurement that justifies a new default (the CHANGELOG rule), and a box
  "scrub scan run".

## 8. Claude credit (the maintainer's rule: docs only, never commits)

- **Credit goes in:**
  - `README.md` "Acknowledgements": "Built with the help of Claude (Anthropic) as coding and reviewing agents; their notes
    are in `.agent/`" (present);
  - `.agent/README.md`: how the agents worked (present);
  - the release notes of a GitHub release may carry the same line.
- **Never in:**
  - commit messages, trailers (no Co-Authored-By, no "Generated with" line) or the author and committer fields;
  - tag messages;
  - `Cargo.toml` `authors`.
- **Check:** the scan's "AI trailer" and "foreign identity" checks (section 3) enforce the commit side. The credit lines
  above are plain text in docs and are allowed.

## Order on the day

1. The licence decided (1), and its commit on main.
2. Templates, badge, scrub CI job, SECURITY and CONTRIBUTING edits (5-7), and the README pass (4), merged.
3. Freeze, then the history rewrite (2) and the final scrub (3) on the result.
4. Re-clone everywhere; CI green.
5. The maintainer switches the visibility to public (or pushes into a re-created repository first, see 2 "After").
