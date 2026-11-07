#!/bin/bash
# loopback: restart of the server under load (epoch reset) and the 2^32 wrap. usage: epoch_test.sh BIN
. /tmp/u2nbench/keys.env
BIN=$1
echo "== wrap test: start 10,000 below 2^32, 30,000 packets"
$BIN server -listen 127.0.0.1:18320 -forward 127.0.0.1:19200 $SK -stats 1s -epoch 1 -test-seq-start 4294957296 2>/tmp/u2nbench/ew_srv.err & SP=$!
sleep 0.4
$BIN client -listen 127.0.0.1:18420 -connect 127.0.0.1:18320 -lanes 4 $CK -stats 1s -epoch 1 -test-seq-start 4294957296 2>/tmp/u2nbench/ew_cli.err & CP=$!
sleep 1
/tmp/u2nbench/blast sink 19200 5 > /tmp/u2nbench/ew_sink.out & KP=$!
sleep 0.3
/tmp/u2nbench/blast blast 18420 10000 3 1380 > /tmp/u2nbench/ew_blast.out
wait $KP
kill $SP $CP; wait 2>/dev/null
echo "sink: $(cat /tmp/u2nbench/ew_sink.out | cut -c1-120)"
echo "server: $(tail -1 /tmp/u2nbench/ew_srv.err | grep -o 'delivered=[0-9]*\|skipped=[0-9]*\|late=[0-9]*' | tr '\n' ' ')"
echo "== restart test: server killed and restarted at t=5 s under 5,000 pkt/s (14 s)"
$BIN server -listen 127.0.0.1:18320 -forward 127.0.0.1:19200 $SK -stats 1s -epoch 1 2>/tmp/u2nbench/er_srv1.err & SP=$!
sleep 0.4
$BIN client -listen 127.0.0.1:18420 -connect 127.0.0.1:18320 -lanes 4 $CK -stats 1s -epoch 1 2>/tmp/u2nbench/er_cli.err & CP=$!
sleep 1
/tmp/u2nbench/blast sink 19200 16 > /tmp/u2nbench/er_sink.out & KP=$!
sleep 0.3
/tmp/u2nbench/blast blast 18420 5000 14 1380 > /tmp/u2nbench/er_blast.out & BP=$!
sleep 5
kill $SP; sleep 0.5
$BIN server -listen 127.0.0.1:18320 -forward 127.0.0.1:19200 $SK -stats 1s -epoch 1 2>/tmp/u2nbench/er_srv2.err & SP2=$!
wait $BP; wait $KP
kill $SP2 $CP; wait 2>/dev/null
echo "blast: $(cut -c1-100 /tmp/u2nbench/er_blast.out)"; echo "sink: $(cut -c1-140 /tmp/u2nbench/er_sink.out)"
python3 - <<'P'
import re
d=[int(re.search(r'delivered=(\d+)',l).group(1)) for l in open('/tmp/u2nbench/er_srv2.err') if 'delivered=' in l]
print("restarted server delivered per second:", [d[0]]+[d[i]-d[i-1] for i in range(1,len(d))])
c=[l for l in open('/tmp/u2nbench/er_cli.err') if 'delivered=' in l][-1]
print("client resets:", re.search(r'resets=(\d+)',c).group(1), "| server2 skipped", re.search(r'skipped=(\d+)',open('/tmp/u2nbench/er_srv2.err').read().split('\n')[-2]).group(1) if True else '')
P
