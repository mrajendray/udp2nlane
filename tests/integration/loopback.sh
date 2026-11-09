#!/bin/bash
# Loopback end-to-end test: one client and one server on 127.0.0.1, numbered UDP datagrams in, the same datagrams out, in order.
# No root, no namespaces, no WireGuard. Runs each lane transport the binary supports on loopback.
#   usage: tests/integration/loopback.sh [BIN] [TRANSPORT...]     (BIN default target/release/udp2nlane; TRANSPORT tcp udp ws wss, default all)
#   env:   COUNT (datagrams, default 20000), PPS (default 10000), BASE_PORT (default 47000), KEEP=1 keeps the work directory
set -u
HERE=$(cd "$(dirname "$0")" && pwd); ROOT=$(cd "$HERE/../.." && pwd)
case "${1:-}" in -h|--help) sed -n '2,5p' "$0"; exit 0;; esac
BIN=${1:-$ROOT/target/release/udp2nlane}; shift || true
[ -x "$BIN" ] || { echo "binary not found: $BIN (cargo build --release first)"; exit 2; }; BIN=$(readlink -f "$BIN")
TRS=${*:-tcp udp ws wss}; COUNT=${COUNT:-20000}; PPS=${PPS:-10000}; P=${BASE_PORT:-47000}
W=$(mktemp -d); PIDS=()
cleanup() { for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null; done; wait 2>/dev/null; [ "${KEEP:-0}" = 1 ] && echo "kept $W" || rm -rf "$W"; }
trap cleanup EXIT
"$BIN" genkey > "$W/srv.key" && "$BIN" genkey > "$W/cli.key" || { echo "FAIL genkey"; exit 1; }
SPUB=$("$BIN" pubkey < "$W/srv.key"); CPUB=$("$BIN" pubkey < "$W/cli.key")
echo "site test-client $CPUB" > "$W/peers"
# TCP lanes ask for BBR; on a kernel without it (some CI runners) use cubic
CC=""; grep -qw bbr /proc/sys/net/ipv4/tcp_available_congestion_control 2>/dev/null || CC="-cc cubic"
fail=0
for tr in $TRS; do
  LANE=$P; FWD=$((P+1)); CIN=$((P+2)); P=$((P+10))
  case $tr in
    tcp) SL="-listen 127.0.0.1:$LANE"; CL="-connect 127.0.0.1:$LANE";;
    udp) SL="-listen 127.0.0.1:$((LANE+5)) -listen-udp 127.0.0.1:$LANE"; CL="-connect-udp 127.0.0.1:$LANE";;
    ws)  SL="-listen 127.0.0.1:$((LANE+5)) -listen-ws 127.0.0.1:$LANE"; CL="-connect-ws 127.0.0.1:$LANE";;
    wss) SL="-listen 127.0.0.1:$((LANE+5)) -listen-wss 127.0.0.1:$LANE"; CL="-connect-wss 127.0.0.1:$LANE";;
    *) echo "unknown transport $tr"; fail=1; continue;;
  esac
  python3 "$HERE/udp_pump.py" sink $FWD $(( COUNT / PPS + 6 )) > "$W/$tr.sink" & PIDS+=($!)
  "$BIN" server $SL -forward 127.0.0.1:$FWD -key-file "$W/srv.key" -peers "$W/peers" $CC -stats 1s 2> "$W/$tr.srv" & PIDS+=($!)
  sleep 0.5
  PIN=""
  if [ $tr = wss ]; then PIN="-tls-pin $(grep 'certificate pin' "$W/$tr.srv" | grep -oE '[0-9a-f]{64}' | head -1)"; fi
  "$BIN" client -listen 127.0.0.1:$CIN $CL -lanes 4 -key-file "$W/cli.key" -server-key "$SPUB" $PIN $CC -stats 1s 2> "$W/$tr.cli" & PIDS+=($!)
  sleep 1.5
  python3 "$HERE/udp_pump.py" send $CIN $COUNT 1200 $PPS
  wait "${PIDS[0]}" 2>/dev/null
  r=$(cat "$W/$tr.sink"); got=$(echo "$r" | awk '{print $2}'); ord=$(echo "$r" | awk '{print $4}')
  if [ "${got:-0}" = "$COUNT" ] && [ "${ord:-0}" = "$COUNT" ]; then echo "PASS $tr: $r of $COUNT"
  else echo "FAIL $tr: ${r:-no output} of $COUNT (logs: KEEP=1)"; fail=1; fi
  for p in "${PIDS[@]}"; do kill "$p" 2>/dev/null; done; wait 2>/dev/null; PIDS=()
done
exit $fail
