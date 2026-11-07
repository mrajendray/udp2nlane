#!/bin/bash
# UDP_GRO round on x86 (.agent/kb/UDPLANE.md section 18): the UDP lane at a fixed rate through WireGuard, arms alternate -lane-gro 0 / 1 (and the veth with/without NAPI-GRO), per arm:
# tool CPU per datagram (client+server process ticks / (datagrams in + out)), datagrams per recvmmsg call, messages per call, whole-host busy.
# usage: gro_test.sh BIN [RATE_MBIT=200] [SECS=40]     needs sudo (netns), wg, iperf3; takes the lab lock and pauses the soaks; run under bash with timeout
ulimit -u 3000
BIN=$(readlink -f "$1"); RATE=${2:-200}; SECS=${3:-40}
W=/tmp/u2nbench; LOCK=${U2N_LOCK:-$W/lock}
. $W/keys.env || exit 2
exec 9> $LOCK; touch /tmp/soak.pause; flock 9
cleanup() { for n in u2na u2nb; do sudo ip netns pids $n 2>/dev/null | xargs -r sudo kill 2>/dev/null; done; sleep 0.3; for n in u2na u2nb; do sudo ip netns del $n 2>/dev/null; done; }
trap 'cleanup; rm -f /tmp/soak.pause' EXIT
echo "waiting 75 s for the soaks"; sleep 75
TCK=$(getconf CLK_TCK)
busy() { awk '/^cpu /{print $2+$3+$4+$7+$8+$9}' /proc/stat; }
ticks() { awk '{print $14+$15}' /proc/$1/stat 2>/dev/null || echo 0; }
met() { sudo ip netns exec $1 curl -s http://127.0.0.1:$2/metrics | awk -v k=$3 '$1==k{print $2}'; }
run_arm() { # gro veth_gro
  local gro=$1 vg=$2
  cleanup; $W/ns_up.sh 0% > /dev/null
  if [ "${NONETEM:-0}" = 1 ]; then sudo ip netns exec u2na tc qdisc del dev vA root 2>/dev/null; sudo ip netns exec u2nb tc qdisc del dev vB root 2>/dev/null; fi   # NONETEM=1: no delay qdisc, so the veth can coalesce (netem releases packets one by one)
  if [ $vg = 1 ]; then sudo ip netns exec u2na ethtool -K vA gro off >/dev/null 2>&1; sudo ip netns exec u2na ethtool -K vA gro on >/dev/null 2>&1; sudo ip netns exec u2nb ethtool -K vB gro off >/dev/null 2>&1; sudo ip netns exec u2nb ethtool -K vB gro on >/dev/null 2>&1; fi   # off then on: the veth only starts its NAPI (and with it GRO) when the flag is switched on
  local KA KB PA PB; KA=$(wg genkey); KB=$(wg genkey); PA=$(echo $KA | wg pubkey); PB=$(echo $KB | wg pubkey); echo $KA > $W/ka; echo $KB > $W/kb
  sudo ip netns exec u2nb $BIN server -listen 198.18.0.2:18360 -listen-udp 198.18.0.2:18390 -lane-gro $gro -forward 127.0.0.1:19600 $SK -metrics 127.0.0.1:19911 2>/dev/null & SP=$!
  sleep 0.5
  sudo ip netns exec u2na $BIN client -listen 127.0.0.1:18460 -connect-udp 198.18.0.2:18390 -lane-gro $gro -lanes 4 $CK -metrics 127.0.0.1:19912 2>/dev/null & CP=$!
  sleep 1.5
  sudo ip netns exec u2nb bash -c "ip link add wg0 type wireguard; wg set wg0 private-key $W/kb listen-port 19600 peer $PA allowed-ips 198.18.50.1/32; ip addr add 198.18.50.2/24 dev wg0; ip link set wg0 mtu 1380 up"
  sudo ip netns exec u2na bash -c "ip link add wg0 type wireguard; wg set wg0 private-key $W/ka peer $PB allowed-ips 198.18.50.2/32 endpoint 127.0.0.1:18460 persistent-keepalive 25; ip addr add 198.18.50.1/24 dev wg0; ip link set wg0 mtu 1380 up"
  sleep 1; sudo ip netns exec u2na ping -c 3 -W 2 198.18.50.2 >/dev/null 2>&1 || { echo "gro=$gro vgro=$vg: tunnel did not come up"; return; }
  sudo ip netns exec u2nb iperf3 -s -1 -B 198.18.50.2 >/dev/null 2>&1 &
  sleep 0.5
  sudo ip netns exec u2na iperf3 -u -b ${RATE}M -l 1300 -c 198.18.50.2 -t $SECS -O 3 -J > $W/gro_iperf.json 2>&1 &
  local IP=$!; sleep 6
  local cp=$(pgrep -P $CP | head -1); cp=${cp:-$CP}; local sp=$(pgrep -P $SP | head -1); sp=${sp:-$SP}
  local b0 t0 c0 s0; b0=$(busy); t0=$(date +%s.%N); c0=$(ticks $cp); s0=$(ticks $sp)
  local rc0 rm0 rs0 rc1 rm1 rs1 sc0 sc1 sg0 sg1
  for side in c s; do :; done
  rc0=$(met u2na 19912 udp2nlane_udp_recvmmsg_calls_total); rm0=$(met u2na 19912 udp2nlane_udp_recv_messages_total); rs0=$(met u2na 19912 udp2nlane_udp_recv_datagrams_total)
  local Rc0 Rm0 Rs0; Rc0=$(met u2nb 19911 udp2nlane_udp_recvmmsg_calls_total); Rm0=$(met u2nb 19911 udp2nlane_udp_recv_messages_total); Rs0=$(met u2nb 19911 udp2nlane_udp_recv_datagrams_total)
  sleep $((SECS - 14))
  local b1 t1 c1 s1; b1=$(busy); t1=$(date +%s.%N); c1=$(ticks $cp); s1=$(ticks $sp)
  rc1=$(met u2na 19912 udp2nlane_udp_recvmmsg_calls_total); rm1=$(met u2na 19912 udp2nlane_udp_recv_messages_total); rs1=$(met u2na 19912 udp2nlane_udp_recv_datagrams_total)
  local Rc1 Rm1 Rs1; Rc1=$(met u2nb 19911 udp2nlane_udp_recvmmsg_calls_total); Rm1=$(met u2nb 19911 udp2nlane_udp_recv_messages_total); Rs1=$(met u2nb 19911 udp2nlane_udp_recv_datagrams_total)
  wait $IP
  python3 - <<PY
import json
try:
    d=json.load(open('$W/gro_iperf.json'))['end']['sum']; mb=d['bits_per_second']/1e6; lo=d.get('lost_percent',0)
except Exception: mb=0; lo=-1
T=$t1-$t0; H=$TCK
host=1000*(($b1-$b0)/H)/T
cc=($c1-$c0)/H; ss=($s1-$s0)/H
# datagrams through each process: client receives (server -> client acks) and sends; per-datagram cost uses the server's received datagrams (the heavy direction) plus the client's sent ones, both ~ pps*T
srv_rx=($Rs1-$Rs0); cli_rx=($rs1-$rs0)
pk=srv_rx+cli_rx
print("lane-gro=$gro veth-gro=$vg: %.0f Mbit loss %.2f%% | host busy %.0f mc | tool CPU client %.2f s server %.2f s (%.1f us per datagram received, both ends) | server recvmmsg: %d calls %d msgs %d datagrams (%.1f msgs/call, %.1f datagrams/msg) | client: %d calls %d msgs %d datagrams" % (mb,lo,host,cc,ss,1e6*(cc+ss)/max(pk,1),$Rc1-$Rc0,$Rm1-$Rm0,srv_rx,($Rm1-$Rm0)/max($Rc1-$Rc0,1),srv_rx/max($Rm1-$Rm0,1),$rc1-$rc0,$rm1-$rm0,cli_rx))
PY
  sudo kill $SP $CP 2>/dev/null
}
ARMLIST=${ARMLIST:-"0 0,1 0,0 1,1 1,0 0,1 0,0 1,1 1"}   # "gro vgro,gro vgro,..."
IFS=, read -ra ARMS_ <<< "$ARMLIST"
for a in "${ARMS_[@]}"; do run_arm $a; done
