#!/bin/bash
# lanes over wss (TLS in the tool) on loopback. usage: wss_test.sh BIN direct|wrongpin|kill
# direct: client -connect-wss with the pin the server printed; wrongpin: a wrong pin must connect nothing; kill: hard RST of lane 0 (lossless replay with socket-byte offsets)
. /tmp/u2nbench/keys.env
BIN=$1; MODE=$2; W=/tmp/u2nbench
rm -f $W/wss_srv.key.tls.* ; cp -f $W/srv.key $W/wss_srv.key 2>/dev/null
SKW=$(echo "$SK" | sed "s#[^ ]*srv.key#$W/wss_srv.key#")
$BIN server -listen 127.0.0.1:18320 -listen-wss 127.0.0.1:18383 -forward 127.0.0.1:19200 $SKW -stats 1s 2>$W/wss_srv.err & SP=$!
sleep 0.8
PIN=$(grep -o 'pin[^:]*: [0-9a-f]*' $W/wss_srv.err | grep -o '[0-9a-f]\{64\}')
[ "$MODE" = wrongpin ] && PIN=$(printf '0%.0s' $(seq 64))
KF=""; [ "$MODE" = kill ] && KF="-kill-lane0-after 30000 -test-kill-rst 1"
$BIN client -listen 127.0.0.1:18420 -connect-wss 127.0.0.1:18383 -tls-pin $PIN -lanes 4 $CK -stats 1s $KF 2>$W/wss_cli.err & CP=$!
sleep 1
$W/blast sink 19200 8 > $W/wss_sink.out & KP=$!
sleep 0.3
$W/blast blast 18420 20000 6 1380 > $W/wss_blast.out
wait $KP
kill $SP $CP 2>/dev/null; wait 2>/dev/null
echo "$MODE: $(cut -c1-60 $W/wss_blast.out) | $(cut -c1-170 $W/wss_sink.out)"
echo "server: $(tail -1 $W/wss_srv.err | grep -o 'delivered=[0-9]*\|late=[0-9]*\|(dropped [0-9]*, dup [0-9]*)\|skipped=[0-9]*' | tr '\n' ' ')  pin: ${PIN:0:16}..."
echo "client lane0 re: $(grep -o ' 0{up=[01] tx=[0-9]* [^ ]* [^ ]* re=[0-9]*' $W/wss_cli.err | tail -1)"
