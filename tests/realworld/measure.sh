#!/bin/bash
# Throughput and loaded latency through a running tunnel, from the client side: iperf3 (CUBIC) 1 and 8 streams, up and down,
# with a full-size ping (1200 bytes, no fast path) during each run. Prints one line per cell: Mbit/s and ping p50/p95.
# env: PEER (the far WireGuard address, an iperf3 server must run there: iperf3 -s), SECS (15), REPEAT (3), STREAMS ("1 8").
# Compare against plain WireGuard on the same line by running it once with the tunnel replaced by a direct WireGuard peer.
set -euo pipefail
case "${1:-}" in -h|--help) sed -n '2,6p' "$0"; exit 0;; esac
: "${PEER:?missing env PEER (see --help)}"; SECS=${SECS:-15}; REPEAT=${REPEAT:-3}; STREAMS=${STREAMS:-1 8}
command -v iperf3 >/dev/null || { echo "iperf3 not found"; exit 2; }
pct() { sort -n | awk -v p=$1 '{a[NR]=$1} END {if (NR==0) {print "-"; exit}; i=int(NR*p/100+0.5); if (i<1) i=1; print a[i]}'; }
for r in $(seq 1 $REPEAT); do for s in $STREAMS; do for dir in up down; do
  ping -s 1172 -i 0.2 -w $SECS "$PEER" 2>/dev/null | grep -o 'time=[0-9.]*' | cut -d= -f2 > /tmp/measure.ping &
  pp=$!
  rev=$([ $dir = down ] && echo -R || true)
  mbit=$(iperf3 -c "$PEER" -P $s -t $SECS -O 3 $rev -J 2>/dev/null | python3 -c 'import json,sys; print(round(json.load(sys.stdin)["end"]["sum_received"]["bits_per_second"]/1e6))' || echo "-")
  wait $pp || true
  echo "run $r streams $s $dir: $mbit Mbit, ping p50 $(pct 50 < /tmp/measure.ping) p95 $(pct 95 < /tmp/measure.ping) ms"
done; done; done
rm -f /tmp/measure.ping
