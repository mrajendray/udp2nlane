#!/bin/sh
# Refuse tracked text files that still hold merge conflict markers (a line starting with <<<<<<< or >>>>>>>; a lone =======
# line is a legitimate heading underline, so it counts only together with one of the other two).
# usage: scripts/check_conflict_markers.sh [REF]      REF = the commit to check (default HEAD)
ref=${1:-HEAD}
hits=$(git grep -InE '^(<<<<<<<|>>>>>>>)( |$)' "$ref" -- . 2>/dev/null)
if [ -n "$hits" ]; then
  echo "conflict markers in tracked files at $ref:" >&2
  echo "$hits" | cut -c1-160 >&2
  exit 1
fi
exit 0
