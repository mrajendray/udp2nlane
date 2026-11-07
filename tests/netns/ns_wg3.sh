#!/bin/bash
# WireGuard over udp2ntcp inside two namespaces, inner TCP via iperf3 (upload = u2na -> u2nb). usage: ns_wg.sh BIN "CLIENT FLAGS" [LOSS] [P] [SECS]
. /tmp/u2nbench/keys.env
BIN=$1; FL="$2"; LOSS=${3:-1%}; P=${4:-1}; SECS=${5:-15}
for n in u2na u2nb; do sudo ip netns pids $n 2>/dev/null | xargs -r sudo kill 2>/dev/null; done; sleep 0.3
for n in u2na u2nb; do sudo ip netns del $n 2>/dev/null; done
tail -1 /tmp/u2nbench/srv.err | grep -o "reordered=[0-9]*\|late=[0-9]*\|skipped=[0-9]*\|hold_hist=[0-9,]*\|hold_max_ms=[0-9.]*" | tr "
" " "; echo
sudo ip netns add u2na; sudo ip netns add u2nb; sudo ip link add vA type veth peer name vB
sudo ip link set vA netns u2na; sudo ip link set vB netns u2nb
sudo ip -n u2na addr add 198.18.0.1/30 dev vA; sudo ip -n u2nb addr add 198.18.0.2/30 dev vB
for x in "u2na vA" "u2nb vB"; do set -- $x; sudo ip -n $1 link set $2 up; sudo ip -n $1 link set lo up; done
sudo ip netns exec u2na tc qdisc add dev vA root handle 1: netem delay 10ms loss $LOSS
sudo ip netns exec u2na tc qdisc add dev vA parent 1:1 handle 10: tbf rate ${RATE:-480}mbit burst ${BURST:-48}kb limit ${LIM:-60}kb
sudo ip netns exec u2nb tc qdisc add dev vB root netem delay 10ms loss 0.05% rate ${RATE:-480}mbit limit 1000
KA=$(wg genkey); KB=$(wg genkey); PA=$(echo $KA | wg pubkey); PB=$(echo $KB | wg pubkey)
sudo ip netns exec u2nb $BIN server -listen 198.18.0.2:18360 -forward 127.0.0.1:19600 $SK -stats 1s $FL 2>/tmp/u2nbench/srv.err & SP=$!
sleep 0.4
sudo ip netns exec u2na $BIN client -listen 127.0.0.1:18460 -connect 198.18.0.2:18360 $CK -stats 1s $FL 2>/tmp/u2nbench/cli.err & CP=$!
sleep 1
echo $KA > /tmp/u2nbench/ka; echo $KB > /tmp/u2nbench/kb
sudo ip netns exec u2nb bash -c "ip link add wg0 type wireguard; wg set wg0 private-key /tmp/u2nbench/kb listen-port 19600 peer $PA allowed-ips 198.18.50.1/32; ip addr add 198.18.50.2/24 dev wg0; ip link set wg0 mtu 1380 up"
sudo ip netns exec u2na bash -c "ip link add wg0 type wireguard; wg set wg0 private-key /tmp/u2nbench/ka peer $PB allowed-ips 198.18.50.2/32 endpoint 127.0.0.1:18460; ip addr add 198.18.50.1/24 dev wg0; ip link set wg0 mtu 1380 up"
sudo ip netns exec u2nb iperf3 -s -1 -B 198.18.50.2 >/dev/null 2>&1 &
sleep 0.5
sudo ip netns exec u2na ping -c 2 -W 2 198.18.50.2 | tail -1
sudo ip netns exec u2na ping -s 1200 -i 0.2 -c 75 198.18.50.2 > /tmp/u2nbench/ping.out 2>&1 &
sudo ip netns exec u2na iperf3 -c 198.18.50.2 -t $SECS -O 3 -P $P -J 2>&1 | python3 -c "import json,sys;d=json.load(sys.stdin);print('upload Mbit: %.0f  inner retransmits %s'%(d['end']['sum_received']['bits_per_second']/1e6, d['end']['sum_sent'].get('retransmits')))"
python3 - <<P
import re,statistics as st
v=sorted(float(x) for x in re.findall(r"time=([0-9.]+)",open("/tmp/u2nbench/ping.out").read())[5:60])
print("full-size ping p50 %.0f p95 %.0f ms (n=%d)"%(st.median(v),v[int(len(v)*0.95)-1],len(v)) if v else "no ping")
P
echo "udp errors u2na:"; sudo ip netns exec u2na awk "/^Udp:/{n++} n==2{print \$4,\$5,\$6}" /proc/net/snmp && sudo ip netns exec u2nb ip -s link show wg0 | tail -4 | head -2
sudo kill $SP $CP 2>/dev/null; sleep 0.5
tail -1 /tmp/u2nbench/cli.err | grep -o "delivered=[0-9]*\|overflow=[0-9]*\|rate_blocked_ms=[0-9]*\|retx_bytes=[0-9]*" | tr '\n' ' '; echo
tail -1 /tmp/u2nbench/cli.err | grep -o "[0-9]{up=1[^}]*}" | cut -c1-150
for n in u2na u2nb; do sudo ip netns pids $n 2>/dev/null | xargs -r sudo kill 2>/dev/null; done; sleep 0.3
for n in u2na u2nb; do sudo ip netns del $n 2>/dev/null; done
tail -1 /tmp/u2nbench/srv.err | grep -o "reordered=[0-9]*\|late=[0-9]*\|skipped=[0-9]*\|hold_hist=[0-9,]*\|hold_max_ms=[0-9.]*" | tr "
" " "; echo
