#!/bin/bash
# one lane of four throttled to 60 Mbit at t=8 s (tc htb on the client egress); 44000 pkt/s x 1380 B offered for 28 s.  usage: ns_weak.sh BIN "CLIENT FLAGS"
. /tmp/u2nbench/keys.env
BIN=$1; FL="$2"; SECS=60; RATE=${RATE:-40000}
sudo ip netns del u2na 2>/dev/null; sudo ip netns del u2nb 2>/dev/null
sudo ip netns add u2na; sudo ip netns add u2nb; sudo ip link add vA type veth peer name vB
sudo ip link set vA netns u2na; sudo ip link set vB netns u2nb
sudo ip -n u2na addr add 198.18.0.1/30 dev vA; sudo ip -n u2nb addr add 198.18.0.2/30 dev vB
sudo ip -n u2na link set vA up; sudo ip -n u2nb link set vB up; sudo ip -n u2na link set lo up; sudo ip -n u2nb link set lo up
sudo ip netns exec u2na tc qdisc add dev vA root netem delay 10ms loss 0.05% rate 480mbit limit 100000
sudo ip netns exec u2nb tc qdisc add dev vB root netem delay 10ms loss 0.05% rate 480mbit limit 100000
sudo ip netns exec u2nb $BIN server -listen 198.18.0.2:18360 -forward 127.0.0.1:19600 $SK -stats 1s 2>/tmp/u2nbench/srv.err & SP=$!
sleep 0.4
sudo ip netns exec u2na $BIN client -listen 127.0.0.1:18460 -connect 198.18.0.2:18360 $CK -stats 1s $FL 2>/tmp/u2nbench/cli.err & CP=$!
sleep 1.2
sudo ip netns exec u2nb /tmp/u2nbench/blast sink 19600 $SECS > /tmp/u2nbench/sink.out & KP=$!
sleep 0.3
sudo ip netns exec u2na /tmp/u2nbench/blast blast 18460 $RATE $SECS 1380 > /tmp/u2nbench/blast.out & BP=$!
sleep ${T0:-8}
PORT=$(sudo ip netns exec u2na ss -tnH dst 198.18.0.2:$((18360+${PORT_OFF:-0})) | awk '{print $4}' | sed -n 2p | sed 's/.*://')
echo "t=8s: throttling the lane with client port $PORT to 60 Mbit"
N="sudo ip netns exec u2na tc"
$N qdisc replace dev vA root handle 1: htb default 10
$N class add dev vA parent 1: classid 1:10 htb rate 480mbit ceil 480mbit
$N class add dev vA parent 1: classid 1:20 htb rate 480mbit ceil 480mbit
$N qdisc add dev vA parent 1:10 handle 10: netem delay 10ms loss 0.05% limit 100000
$N qdisc add dev vA parent 1:20 handle 20: netem delay 10ms loss ${LOSS:-3%} limit 100000
$N filter add dev vA parent 1: protocol ip u32 match ip sport $PORT 0xffff flowid 1:20
wait $BP; wait $KP
sudo kill $SP $CP 2>/dev/null; sleep 0.5
echo "RESULT: $(cat /tmp/u2nbench/sink.out)"
python3 - <<'P'
import re
rows=[l for l in open('/tmp/u2nbench/srv.err') if 'delivered=' in l]
d=[int(re.search(r'delivered=(\d+)',l).group(1)) for l in rows]
# goodput per second in Mbit (1380 B datagrams)
g=[(d[i]-d[i-1])*1380*8/1e6 for i in range(1,len(d))]
print('goodput Mbit per second (server delivered):',' '.join('%.0f'%x for x in g))
w=g[10:58]; print('mean over t=10..58 s (after the loss starts): %.0f Mbit'%(sum(w)/len(w)))
P
sudo ip netns del u2na 2>/dev/null; sudo ip netns del u2nb 2>/dev/null
