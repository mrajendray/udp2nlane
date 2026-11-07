#!/bin/bash
# lanes over WebSocket on loopback: direct (client -> -listen-ws) or through a real reverse proxy (caddy) in front of the ws listener; optional hard kill of lane 0 (RST).
# usage: ws_test.sh BIN direct|proxy [kill]      (proxy needs CADDY=/path/to/caddy, default /tmp/caddy-dl/caddy)
. /tmp/u2nbench/keys.env
BIN=$1; MODE=$2; KILL=$3; CADDY=${CADDY:-/tmp/caddy-dl/caddy}; W=/tmp/u2nbench
$BIN server -listen 127.0.0.1:18320 -listen-ws 127.0.0.1:18380 -forward 127.0.0.1:19200 $SK -stats 1s 2>$W/ws_srv.err & SP=$!
PP=""; TGT=127.0.0.1:18380
if [ "$MODE" = proxy ]; then
  printf '{\n admin off\n auto_https off\n}\n:18480 {\n reverse_proxy 127.0.0.1:18380\n}\n' > $W/Caddyfile
  $CADDY run --config $W/Caddyfile --adapter caddyfile 2>$W/ws_caddy.err & PP=$!
  TGT=127.0.0.1:18480; sleep 1.5
fi
KF=""; [ -n "$KILL" ] && KF="-kill-lane0-after 30000 -test-kill-rst 1"
$BIN client -listen 127.0.0.1:18420 -connect-ws $TGT -lanes 4 $CK -stats 1s $KF 2>$W/ws_cli.err & CP=$!
sleep 1
$W/blast sink 19200 8 > $W/ws_sink.out & KP=$!
sleep 0.3
$W/blast blast 18420 20000 6 1380 > $W/ws_blast.out
wait $KP
kill $SP $CP $PP 2>/dev/null; wait 2>/dev/null
echo "$MODE ${KILL:+kill}: $(cut -c1-60 $W/ws_blast.out) | $(cut -c1-170 $W/ws_sink.out)"
echo "server: $(tail -1 $W/ws_srv.err | grep -o 'delivered=[0-9]*\|late=[0-9]*\|(dropped [0-9]*, dup [0-9]*)\|skipped=[0-9]*\|hold_max_ms=[0-9.]*' | tr '\n' ' ')"
echo "client lane0 reconnects: $(tail -1 $W/ws_cli.err | grep -o ' 0{[^}]*}' | grep -o 're=[0-9]*')"
