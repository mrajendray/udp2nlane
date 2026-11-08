#!/bin/bash
# one lane of four is black-holed (iptables DROP, both directions) at t=8 s while 20,000 packets/s flow; rule removed at t=20 s
. /tmp/u2nbench/keys.env
BIN=$1; SECS=26; RATE=20000
/tmp/u2nbench/ns_up.sh 0% >/dev/null
sudo ip netns exec u2nb $BIN server -listen 198.18.0.2:18360 -forward 127.0.0.1:19600 $SK -stats 1s -lowat 65536 -fast 150 2>/tmp/u2nbench/srv.err & SP=$!
sleep 0.4
sudo ip netns exec u2na $BIN client -listen 127.0.0.1:18460 -connect 198.18.0.2:18360 -lanes 4 $CK -stats 1s -lowat 65536 -fast 150 2>/tmp/u2nbench/cli.err & CP=$!
sleep 1.2
sudo ip netns exec u2nb /tmp/u2nbench/blast sink 19600 $SECS > /tmp/u2nbench/sink.out & KP=$!
sleep 0.3
sudo ip netns exec u2na /tmp/u2nbench/blast blast 18460 $RATE $SECS 1380 > /tmp/u2nbench/blast.out & BP=$!
sleep 8
PORT=$(sudo ip netns exec u2na ss -tnH dst 198.18.0.2:$((18360+${PORT_OFF:-0})) | awk '{print $4}' | head -1 | sed 's/.*://')
echo "t=8s: black-holing the lane with client port $PORT"
sudo ip netns exec u2nb iptables -A INPUT -p tcp --sport $PORT -j DROP
sudo ip netns exec u2nb iptables -A OUTPUT -p tcp --dport $PORT -j DROP
sleep 12
echo "t=20s: rule removed"
sudo ip netns exec u2nb iptables -F
wait $BP; wait $KP
sudo pkill -f "udp2n(tcp-rs|lane)-0.0.[0-9]* .* -key-file" 2>/dev/null; sleep 0.5
echo "RESULT: $(cat /tmp/u2nbench/sink.out)"
echo "lane states over time (client log, 1 s lines; digits = lanes up):"
python3 - <<'P'
import re
prev=None;t=0
for l in open('/tmp/u2nbench/cli.err'):
    m=re.findall(r'(\d)\{up=(\d)',l)
    if not m: continue
    t+=1
    st=''.join(u for _,u in m)
    re_=re.findall(r're=(\d+)',l)
    if st!=prev: print('  t~%2ds lanes up %s  reconnects %s'%(t,st,'/'.join(re_))); prev=st
last=[l for l in open('/tmp/u2nbench/cli.err') if 'delivered=' in l][-1]
sv=[l for l in open('/tmp/u2nbench/srv.err') if 'delivered=' in l][-1]
g=lambda l,k:(re.search(k+r'=(\d+)',l) or [0,'?'])[1]
print('  client: skipped',g(last,'skipped'),'drops',g(last,'drops'),'| server: delivered',g(sv,'delivered'),'skipped',g(sv,'skipped'),'late',g(sv,'late'),'overflow',g(sv,'overflow'))
P
sudo ip netns del u2na 2>/dev/null; sudo ip netns del u2nb 2>/dev/null
