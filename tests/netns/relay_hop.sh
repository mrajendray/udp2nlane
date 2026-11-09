#!/bin/bash
# the cost of the second hop: three namespaces (relay, a, b), 10 ms one-way delay on each veth, WireGuard + iperf3 + full-size ping.
# control = site a talking to the relay's own WireGuard (channel 0, ONE hop); relay path = a -> relay -> b over a static route (TWO hops).
# CT=udp: both sites attach with UDP lanes (-connect-udp, relay -listen-udp 8301). CT=wss: both over wss (relay -listen-wss 8383, client -connect-wss with the pin the relay printed).
# CHAN_ADDR=1: -listen-chan K:PORT:127.0.0.1:WGPORT, the site client knows its WireGuard from the start (a fully passive site works: use with KA_A=0 KA_B=0).
# CT_A / CT_B (tcp|udp|wss) set one site each (default: CT, else tcp): mixed run = CT_A=udp CT_B=wss. KA_A / KA_B = WireGuard PersistentKeepalive of the a<->b pair (default: 0 on a, 5 on b; one side only, because both ends at 5 s start both initiators and delay the cold start by seconds).
# usage: [RELAY_FLAGS='-threads 2'] relay_hop.sh BIN [RATE_MBIT=300] [SECS=15]   (prints the relay process CPU seconds over the whole run)
BIN=$(readlink -f "$1"); RATE=${2:-300}; SECS=${3:-15}; W=/tmp/u2nbench; mkdir -p $W; . $W/keys.env 2>/dev/null
[ -s $W/srv.key ] || $(dirname $0)/keys_setup.sh $BIN; . $W/keys.env
X() { local ns=$1; shift; sudo ip netns exec $ns "$@"; }
cleanup() { for n in relay a b; do sudo ip netns pids $n 2>/dev/null | xargs -r sudo kill 2>/dev/null; done; sleep 0.5; for n in relay a b; do sudo ip netns del $n 2>/dev/null; done; }
cleanup
for n in relay a b; do sudo ip netns add $n; X $n ip link set lo up; done
for s in a b; do
  i=$([ $s = a ] && echo 1 || echo 2)
  sudo ip link add v${s}r type veth peer name vr${s}
  sudo ip link set v${s}r netns $s; sudo ip link set vr${s} netns relay
  X $s ip addr add 198.18.$i.2/30 dev v${s}r; X relay ip addr add 198.18.$i.1/30 dev vr${s}
  X $s ip link set v${s}r up; X relay ip link set vr${s} up
  X $s tc qdisc add dev v${s}r root netem delay 10ms limit 20000; X relay tc qdisc add dev vr${s} root netem delay 10ms limit 20000
done
# identities: relay = srv, site a = cli, site b = cli2
printf 'site a %s rate %s intake 5\nsite b %s rate %s intake 5\nroute a:10 b:10\n' "$(cat $W/cli.pub)" $RATE "$(cat $W/cli2.pub)" $RATE > $W/hop_peers.txt
SPUB=$(cat $W/srv.pub)
X relay $BIN server -listen 0.0.0.0:8300 -forward 127.0.0.1:51900 -key-file $W/srv.key -peers $W/hop_peers.txt -rate-total $RATE -stats 5s -listen-udp 0.0.0.0:8301 -listen-wss 0.0.0.0:8383 $RELAY_FLAGS 2>$W/hop_relay.err &
sleep 0.8
PIN=$(grep -o '[0-9a-f]\{64\}' $W/hop_relay.err | head -1)
CTA=${CT_A:-${CT:-tcp}}; CTB=${CT_B:-${CT:-tcp}}
conn() { case $1 in udp) echo "-connect-udp $2:8301";; wss) echo "-connect-wss $2:8383 -tls-pin $PIN";; *) echo "-connect $2:8300";; esac; }
X a $BIN client -listen 127.0.0.1:3400 -listen-chan 10:3410${CHAN_ADDR:+:127.0.0.1:51901} $(conn $CTA 198.18.1.1) -lanes 4 -key-file $W/cli.key -server-key $SPUB -rate-total $RATE -stats 5s $SITE_FLAGS 2>$W/hop_a.err &
X b $BIN client -listen 127.0.0.1:3400 -listen-chan 10:3410${CHAN_ADDR:+:127.0.0.1:51902} $(conn $CTB 198.18.2.1) -lanes 4 -key-file $W/cli2.key -server-key $SPUB -rate-total $RATE -stats 5s $SITE_FLAGS 2>$W/hop_b.err &
sleep 1.5
# WireGuard: wgR0 (relay) <-> wgA0 (a) through channel 0; wgA1 (a) <-> wgB1 (b) through channel 10
K() { wg genkey; }
kr=$(K); ka0=$(K); ka1=$(K); kb1=$(K)
pk() { echo "$1" | wg pubkey; }
X relay bash -c "ip link add wgR0 type wireguard; echo $kr > /tmp/u2nbench/hk_r; wg set wgR0 private-key /tmp/u2nbench/hk_r listen-port 51900 peer $(pk $ka0) allowed-ips 198.18.60.2/32; ip addr add 198.18.60.1/24 dev wgR0; ip link set wgR0 mtu 1380 up"
X a bash -c "ip link add wgA0 type wireguard; echo $ka0 > /tmp/u2nbench/hk_a0; wg set wgA0 private-key /tmp/u2nbench/hk_a0 peer $(pk $kr) allowed-ips 198.18.60.1/32 endpoint 127.0.0.1:3400 persistent-keepalive 5; ip addr add 198.18.60.2/24 dev wgA0; ip link set wgA0 mtu 1380 up
ip link add wgA1 type wireguard; echo $ka1 > /tmp/u2nbench/hk_a1; wg set wgA1 private-key /tmp/u2nbench/hk_a1 listen-port 51901 peer $(pk $kb1) allowed-ips 198.18.61.2/32 endpoint 127.0.0.1:3410 persistent-keepalive ${KA_A:-0}; ip addr add 198.18.61.1/24 dev wgA1; ip link set wgA1 mtu 1380 up"
X b bash -c "ip link add wgB1 type wireguard; echo $kb1 > /tmp/u2nbench/hk_b1; wg set wgB1 private-key /tmp/u2nbench/hk_b1 listen-port 51902 peer $(pk $ka1) allowed-ips 198.18.61.1/32 endpoint 127.0.0.1:3410 persistent-keepalive ${KA_B:-5}; ip addr add 198.18.61.2/24 dev wgB1; ip link set wgB1 mtu 1380 up"
sleep 1
X relay iperf3 -s -B 198.18.60.1 -D >/dev/null 2>&1; X b iperf3 -s -B 198.18.61.2 -D >/dev/null 2>&1
sleep 0.5
echo "ping check: control $(X a ping -c2 -W2 198.18.60.1 | tail -1 | cut -d/ -f5) ms"
# the relay path needs the WireGuard handshake a<->b through the relay: on a cold start the first initiation can be lost and WireGuard retries after 5 s; wait for it (up to 20 s) and print how long it took, so a measurement never includes the handshake
t0=$(date +%s.%N); rp=""
for k in $(seq 1 20); do rp=$(X a ping -c1 -W1 198.18.61.2 2>/dev/null | grep -o 'time=[0-9.]*' | cut -d= -f2)
  [ -n "$PROBE" ] && echo "probe t=$(python3 -c "print('%.1f'%($(date +%s.%N)-$t0))") a: $(X a wg show wgA1 transfer | tr '\t' ' ') hs=$(X a wg show wgA1 latest-handshakes | awk '{print $2}') | b: $(X b wg show wgB1 transfer | tr '\t' ' ') hs=$(X b wg show wgB1 latest-handshakes | awk '{print $2}') | relay: $(grep -a 'delivered=' $W/hop_relay.err | tail -1 | grep -o 'relay_fwd=[0-9]* relay_no_route=[0-9]* relay_down=[0-9]*' | head -1)"
  [ -n "$rp" ] && break; sleep 0.5; done
echo "relay path up after $(python3 -c "print('%.1f'%($(date +%s.%N)-$t0))") s (first reply ${rp:-none} ms)"
run() { # name target P dir
  local name=$1 tgt=$2 P=$3 dir=$4 R=""; [ $dir = down ] && R="-R"
  X a ping -s 1200 -i 0.2 -c $((SECS*5-10)) $tgt > $W/hop_ping.out 2>&1 &
  local pp=$!
  sleep 0.5
  X a iperf3 -c $tgt -t $SECS -O 3 -P $P $R -J 2>&1 | python3 -c "
import json,sys,re,statistics as st
j=json.load(sys.stdin); mb=j['end']['sum_received']['bits_per_second']/1e6
import time; time.sleep(1)
v=sorted(float(x) for x in re.findall(r'time=([0-9.]+)',open('$W/hop_ping.out').read())[4:])
print('%-10s P=%d %-4s %6.0f Mbit | full-size ping p50 %5.1f p95 %5.1f ms (n=%d)'%('$name',$P,'$dir',mb,st.median(v) if v else -1,v[int(len(v)*0.95)-1] if v else -1,len(v)))"
  wait $pp
}
if [ -n "$ONLY2" ]; then for i in $(seq $ONLY2); do [ -n "$PAIR" ] && run "1 hop  #$i" 198.18.60.1 1 up; run "2 hops #$i" 198.18.61.2 1 up; done; else
for P in 1 8; do for d in up down; do run "1 hop" 198.18.60.1 $P $d; run "2 hops" 198.18.61.2 $P $d; done; done
fi
rp=$(pgrep -f "server -listen 0.0.0.0:8300" | while read p; do case "$(basename $BIN)" in "$(cat /proc/$p/comm)"*) echo $p;; esac; done | tail -1)
[ -n "$rp" ] && awk -v t=$(getconf CLK_TCK) '{printf "relay CPU: %.1f s user+sys, threads %d (flags: '"$RELAY_FLAGS"')\n", ($14+$15)/t, $20}' /proc/$rp/stat
sk() { grep -a "delivered=" $1 | tail -1 | grep -o "skipped=[0-9]*" | head -1; }
echo "skipped (last stats line): relay $(sk $W/hop_relay.err) site a $(sk $W/hop_a.err) site b $(sk $W/hop_b.err)"
echo "relay: $(grep -a 'delivered=' $W/hop_relay.err | tail -1 | grep -o 'relay_fwd=[0-9]* relay_no_route=[0-9]* relay_down=[0-9]*' | head -1)"
cleanup
