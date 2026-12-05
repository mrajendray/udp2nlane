#!/usr/bin/env bash
# Self-test of scripts/scrub_scan.py: a clean commit passes, a planted hit fails in the tree and in a commit message, and an
# entry in scrub_accepted.txt clears exactly that object. Runs in a throwaway repository; prints check names and counts only.
set -euo pipefail
src="$(cd "$(dirname "$0")/../.." && pwd)"
t="$(mktemp -d)"; trap 'rm -rf "$t"' EXIT
cd "$t"; git init -q; mkdir scripts
cp "$src/scripts/scrub_scan.py" "$src/scripts/scrub_terms.txt" "$src/scripts/scrub_identity.txt" "$src/scripts/check_conflict_markers.sh" scripts/
mkdir .githooks; cp "$src/.githooks/pre-push" .githooks/
: > scripts/scrub_accepted.txt
id="$(grep -v '^#' scripts/scrub_identity.txt | head -1)"
export GIT_AUTHOR_NAME="${id% <*}" GIT_AUTHOR_EMAIL="$(echo "$id" | sed 's/.*<\(.*\)>.*/\1/')"
export GIT_COMMITTER_NAME="$GIT_AUTHOR_NAME" GIT_COMMITTER_EMAIL="$GIT_AUTHOR_EMAIL"
scan() { python3 -I scripts/scrub_scan.py "$@" >"$t/out" 2>&1; }
fail() { echo "FAIL: $1"; cat "$t/out"; exit 1; }
addr="$(printf '%s.%s.%s.%s' 9 9 9 9)"           # built at run time so this file does not hold it

echo clean > a.txt; git add -A; git commit -qm "clean"
scan || fail "clean tree refused"
echo "PASS clean tree"

echo "peer $addr" > b.txt; git add b.txt; git commit -qm "add b"
scan && fail "planted address in a blob passed"
echo "PASS planted blob refused"

blob="$(git rev-parse HEAD:b.txt)"
echo "public IPv4 | blob | $blob" > scripts/scrub_accepted.txt
scan || fail "accepted blob still refused"
grep -q '^ACCEPTED' "$t/out" || fail "accepted hit not printed as ACCEPTED"
echo "PASS accepted blob cleared"

git commit -q --allow-empty -m "route via $addr"
scan && fail "planted address in a commit message passed"
scan --range HEAD~1..HEAD && fail "range scan missed the commit message"
echo "PASS planted message refused (full and range)"

# the pre-push hook reads the same list: a push range whose only hit is accepted passes, an unlisted one is refused
z=0000000000000000000000000000000000000000
git reset -q --hard HEAD~1                        # drop the planted message; the accepted blob stays
echo "public IPv4 | blob | $blob" > scripts/scrub_accepted.txt   # the reset restored the committed (empty) list
echo "refs/heads/main $(git rev-parse HEAD) refs/heads/main $z" | sh .githooks/pre-push origin x >"$t/out" 2>&1 \
  || fail "pre-push refused a range whose only hit is accepted"
echo "PASS pre-push honours scrub_accepted.txt"
echo "peer2 $addr" > c.txt; git add c.txt; git commit -qm "add c"
echo "refs/heads/main $(git rev-parse HEAD) refs/heads/main $(git rev-parse HEAD~1)" | sh .githooks/pre-push origin x >"$t/out" 2>&1 \
  && fail "pre-push passed an unlisted hit"
echo "PASS pre-push refuses an unlisted hit"
