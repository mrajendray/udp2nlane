#!/bin/bash
# loopback hard kill of client lane 0 (RST) under load. usage: kill_test.sh BIN "FLAGS(both ends)"
. /tmp/u2nbench/keys.env
BIN=$1; FL="$2"
$BIN server -listen 127.0.0.1:18320 -forward 127.0.0.1:19200 $SK -stats 1s $FL 2>/tmp/u2nbench/k_srv.err & SP=$!
sleep 0.4
$BIN client -listen 127.0.0.1:18420 -connect 127.0.0.1:18320 -lanes 4 $CK -stats 1s -kill-lane0-after 30000 -test-kill-rst 1 $FL 2>/tmp/u2nbench/k_cli.err & CP=$!
sleep 1
/tmp/u2nbench/blast sink 19200 8 > /tmp/u2nbench/k_sink.out & KP=$!
sleep 0.3
/tmp/u2nbench/blast blast 18420 20000 6 1380 > /tmp/u2nbench/k_blast.out
wait $KP
kill $SP $CP; wait 2>/dev/null
echo "$(cut -c1-60 /tmp/u2nbench/k_blast.out) | $(cut -c1-170 /tmp/u2nbench/k_sink.out)"
echo "server: $(tail -1 /tmp/u2nbench/k_srv.err | grep -o 'delivered=[0-9]*\|late=[0-9]*\|(dropped [0-9]*, dup [0-9]*)\|skipped=[0-9]*\|hold_max_ms=[0-9.]*' | tr '\n' ' ')"
echo "client lane0 reconnects: $(tail -1 /tmp/u2nbench/k_cli.err | grep -o ' 0{[^}]*}' | grep -o 're=[0-9]*')"
