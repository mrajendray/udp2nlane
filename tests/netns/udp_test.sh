#!/bin/bash
# lanes over UDP datagrams (step 2, no repair) on loopback: 120,000 packets at 20 kpps of 1380 bytes. usage: udp_test.sh BIN   (bash; run under timeout)
ulimit -u 2000
. /tmp/u2nbench/keys.env
BIN=$1; W=/tmp/u2nbench
$BIN server -listen 127.0.0.1:18320 -listen-udp 127.0.0.1:18390 -forward 127.0.0.1:19200 $SK -stats 1s -metrics 127.0.0.1:19101 2>$W/udp_srv.err & SP=$!
sleep 0.6
$BIN client -listen 127.0.0.1:18420 -connect-udp 127.0.0.1:18390 -lanes 4 $CK -stats 1s -metrics 127.0.0.1:19102 2>$W/udp_cli.err & CP=$!
sleep 1.5
$W/blast sink 19200 8 > $W/udp_sink.out & KP=$!
sleep 0.3
$W/blast blast 18420 20000 6 1380 > /dev/null
wait $KP
for p in 19102:client 19101:server; do port=${p%%:*}; who=${p##*:}; curl -s --max-time 4 http://127.0.0.1:$port/metrics | grep -E "^udp2nlane_lane_(transport|udp_(datagrams_tx|datagrams_rx|acks_tx|acked|lost)_total)" | sed "s/^/$who /" | cut -c1-150 | head -12; done
echo "$(cut -c1-175 $W/udp_sink.out)"
kill $SP $CP 2>/dev/null; wait 2>/dev/null
