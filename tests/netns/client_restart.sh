#!/bin/bash
# loopback: the CLIENT is killed and restarted at t=5 s under 5,000 pkt/s (14 s); the server keeps its old session until idle. usage: client_restart.sh BIN
. /tmp/u2nbench/keys.env
BIN=$1
$BIN server -listen 127.0.0.1:18320 -forward 127.0.0.1:19200 $SK -stats 1s 2>/tmp/u2nbench/cr_srv.err & SP=$!
sleep 0.4
$BIN client -listen 127.0.0.1:18420 -connect 127.0.0.1:18320 -lanes 4 $CK -stats 1s 2>/tmp/u2nbench/cr_cli1.err & CP=$!
sleep 1
/tmp/u2nbench/blast sink 19200 16 > /tmp/u2nbench/cr_sink.out & KP=$!
sleep 0.3
/tmp/u2nbench/blast blast 18420 5000 14 1380 > /tmp/u2nbench/cr_blast.out & BP=$!
sleep 5
kill -9 $CP; sleep 0.5
$BIN client -listen 127.0.0.1:18420 -connect 127.0.0.1:18320 -lanes 4 $CK -stats 1s 2>/tmp/u2nbench/cr_cli2.err & CP2=$!
wait $BP; wait $KP
kill $SP $CP2; wait 2>/dev/null
echo "blast: $(cut -c1-100 /tmp/u2nbench/cr_blast.out)"; echo "sink: $(cut -c1-150 /tmp/u2nbench/cr_sink.out)"
python3 - <<'P'
import re
d=[int(re.search(r'delivered=(\d+)',l).group(1)) for l in open('/tmp/u2nbench/cr_srv.err') if 'delivered=' in l]
print("server delivered per second:", [d[0]]+[d[i]-d[i-1] for i in range(1,len(d))])
P
