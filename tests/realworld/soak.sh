#!/bin/bash
# Long-running check of a tunnel: every INTERVAL seconds one line with the tool's key counters (from the metrics endpoint)
# and an idle full-size ping through the tunnel. Healthy: skipped and late stay at 0, redials rare.
# env: METRICS (host:port of the client's -metrics endpoint), PEER (far WireGuard address), INTERVAL (60), OUT (stdout).
set -euo pipefail
case "${1:-}" in -h|--help) sed -n '2,5p' "$0"; exit 0;; esac
: "${METRICS:?missing env METRICS (see --help)}"; : "${PEER:?missing env PEER}"; INTERVAL=${INTERVAL:-60}
while :; do
  m=$(curl -s --max-time 5 "http://$METRICS/metrics" || true)
  g() { echo "$m" | awk -v k="$1" '($1==k || index($1, k"{")==1) {s+=$2; n++} END {print n ? s : "-"}'; }  # summed over labels
  p=$(ping -c 5 -s 1172 -q "$PEER" 2>/dev/null | awk -F/ '/rtt/ {print $5}')
  echo "$(date -u +%FT%TZ) delivered=$(g udp2nlane_delivered_total) skipped=$(g udp2nlane_skipped_total) late=$(g udp2nlane_late_total) redials=$(g udp2nlane_redials_total) ping_avg_ms=${p:--}"
  sleep "$INTERVAL"
done
