#!/bin/bash
# relay fault tests in the three-namespace topology (10 ms per hop): flow of 5,000 pkt/s from site a to site b through the relay's static route while
#   1) the relay is killed at t=8 s and restarted 1 s later   2) client b is killed at t=8 s and restarted at t=11 s   3) one lane of site a is black-holed t=8..20 s
# prints per-second deliveries at b and a verdict per test. usage: relay_faults.sh BIN
BIN=$(readlink -f "$1"); W=/tmp/u2nbench; HERE=$(cd "$(dirname "$0")" && pwd); mkdir -p $W; cp -f $HERE/recv_prime.py $W/
[ -s $W/srv.key ] || $HERE/keys_setup.sh $BIN; . $W/keys.env
[ -x $W/blast ] || gcc -O2 -o $W/blast $HERE/blast.c
X() { local ns=$1; shift; sudo ip netns exec $ns "$@"; }
cleanup() { for n in relay a b; do sudo ip netns pids $n 2>/dev/null | xargs -r sudo kill 2>/dev/null; done; sleep 0.5; for n in relay a b; do sudo ip netns del $n 2>/dev/null; done; }
setup() {
  cleanup
  for n in relay a b; do sudo ip netns add $n; X $n ip link set lo up; done
  for s in a b; do i=$([ $s = a ] && echo 1 || echo 2)
    sudo ip link add v${s}r type veth peer name vr${s}; sudo ip link set v${s}r netns $s; sudo ip link set vr${s} netns relay
    X $s ip addr add 198.18.$i.2/30 dev v${s}r; X relay ip addr add 198.18.$i.1/30 dev vr${s}; X $s ip link set v${s}r up; X relay ip link set vr${s} up
    X $s tc qdisc add dev v${s}r root netem delay 10ms limit 20000; X relay tc qdisc add dev vr${s} root netem delay 10ms limit 20000
  done
  printf 'site a %s rate 300 intake 5\nsite b %s rate 300 intake 5\nroute a:10 b:10\n' "$(cat $W/cli.pub)" "$(cat $W/cli2.pub)" > $W/hop_peers.txt
  start_relay; start_a; start_b; sleep 1.5
}
SPUB=$(cat $W/srv.pub)
start_relay() { X relay $BIN server -listen 0.0.0.0:8300 -forward 127.0.0.1:51999 -key-file $W/srv.key -peers $W/hop_peers.txt -stats 1s 2>>$W/rf_relay.err & }
start_a() { X a $BIN client -listen 127.0.0.1:3400 -listen-chan 10:3410 -connect 198.18.1.1:8300 -lanes 4 -key-file $W/cli.key -server-key $SPUB -rate-total 300 -stats 1s 2>>$W/rf_a.err & }
start_b() { X b $BIN client -listen 127.0.0.1:3400 -listen-chan 10:3410 -connect 198.18.2.1:8300 -lanes 4 -key-file $W/cli2.key -server-key $SPUB -rate-total 300 -stats 1s 2>>$W/rf_b.err & }
kill_proc() { # ns pattern
  local pid; for pid in $(sudo ip netns pids $1); do if tr '\0' ' ' < /proc/$pid/cmdline 2>/dev/null | grep -q "$2"; then sudo kill $pid 2>/dev/null; fi; done; }
verdict() { # name "series" sent
  python3 - "$1" "$2" "$3" <<'P'
import sys
name, ser, sent = sys.argv[1], [int(x) for x in sys.argv[2].split()], int(sys.argv[3])
tot = sum(ser); zeros = [i for i, v in enumerate(ser) if v < 0.2 * sent / len(ser)]
gap = 0; best = 0
for i in range(len(ser)):
    gap = gap + 1 if ser[i] < 0.2 * sent / len(ser) else 0; best = max(best, gap)
print("%-30s delivered %d/%d (%.1f%%) | longest outage %d s | per second: %s" % (name, tot, sent, 100.0 * tot / sent, best, " ".join(map(str, ser))))
P
}
SECS=26; PPS=5000; SENT=$((SECS*PPS))
run_flow() { X b python3 $W/recv_prime.py 3410 $((SECS+1)) > $W/rf_recv.out & RP=$!; sleep 0.5; X a $W/blast blast 3410 $PPS $SECS 1000 > /dev/null & BP=$!; }
setup; : > $W/rf_relay.err
echo "== 1) relay restart under flow"
run_flow; sleep 8; kill_proc relay "$BIN server"; sleep 1; start_relay; wait $BP; wait $RP; verdict "relay killed at 8 s, back 1 s" "$(cat $W/rf_recv.out)" $SENT
echo "== 2) site client b killed at 8 s, restarted at 11 s"
setup; run_flow; sleep 8; kill_proc b "$BIN client"; sleep 3; start_b; wait $BP; wait $RP; verdict "client b down 3 s" "$(cat $W/rf_recv.out)" $SENT
echo "relay saw: $(grep -a 'delivered=' $W/rf_relay.err | tail -1 | grep -o 'relay_fwd=[0-9]* relay_no_route=[0-9]* relay_down=[0-9]*' | head -1)"
echo "== 3) one lane of site a black-holed t=8..20 s, routes up"
setup; run_flow; sleep 8
PORT=$(X a ss -tnH dst 198.18.1.1:8300 | awk '{print $4}' | sed -n 2p | sed 's/.*://')
X relay iptables -A INPUT -p tcp --sport $PORT -j DROP; X relay iptables -A OUTPUT -p tcp --dport $PORT -j DROP
sleep 12; X relay iptables -F; wait $BP; wait $RP; verdict "lane (port $PORT) black-holed 12 s" "$(cat $W/rf_recv.out)" $SENT
cleanup
