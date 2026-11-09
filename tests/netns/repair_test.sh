#!/bin/bash
# Loss repair test (.agent/kb/REPAIR.md section 4, test 3): ONE iperf3 TCP stream (and 8) through WireGuard, 25 ms RTT (ns_up.sh: 10 ms each way + netem; here 12 ms each way is not needed, the ns pair has 10 ms each way = 20 ms RTT),
# over: P = plain WireGuard, N = the UDP lane of binary BIN_N (no repair), R = the UDP lane of binary BIN_R (repair). Loss list in LOSSES (per direction, netem), default "0% 1%".
# The headline: R at 1% loss keeps >= 90% of R at 0%. Prints Mbit per arm and the repair counters of the client (the sender). Takes the lab lock, pauses the soaks.
# env: RATE=200M paces each TCP stream (iperf3 -b), ARMS="P N R D" (D = the TCP lanes of BIN_R), LOSSES="0% 1%"
# usage: repair_test.sh BIN_N BIN_R [SECS=20] [STREAMS=1]      needs sudo, wg, iperf3; run under bash with timeout
ulimit -u 3000
BN=$(readlink -f "$1"); BR=$(readlink -f "$2"); SECS=${3:-20}; STREAMS=${4:-1}
W=/tmp/u2nbench; LOCK=${U2N_LOCK:-$W/lock}; HERE=$(cd "$(dirname "$0")" && pwd)
. $W/keys.env || { echo "run keys_setup.sh first"; exit 2; }
touch /tmp/soak.pause   # BEFORE the lock: the soaks hold shared locks while their load runs and starve an exclusive request unless they see the pause file first
exec 9> $LOCK; flock 9
cleanup() { for n in u2na u2nb u2nc; do sudo ip netns pids $n 2>/dev/null | xargs -r sudo kill 2>/dev/null; done; sleep 0.3; for n in u2na u2nb u2nc; do sudo ip netns del $n 2>/dev/null; done; }
trap 'cleanup; rm -f /tmp/soak.pause' EXIT
echo "soaks paused; waiting ${SOAKWAIT:-10} s"; sleep ${SOAKWAIT:-10}   # was 75 s for every call; the soak loads are 20 Mbit and run on other hosts now
run_arm() { # loss arm
  local loss=$1 arm=$2 BIN EA LB SP="" CP=""
  cleanup; $W/ns_up.sh $loss > /dev/null
  # UDPBLOCK=N: all UDP datagrams of the lanes (to the server port 18390) are dropped from the start until N seconds into the iperf run; UDPLOSS=03: that percent of the lane UDP datagrams is dropped (TCP lanes untouched)
  [ -n "$UDPBLOCK" ] && sudo ip netns exec u2na iptables -A OUTPUT -o vA -p udp --dport 18390 -j DROP
  [ -n "$UDPLOSS" ] && sudo ip netns exec u2na iptables -A OUTPUT -o vA -p udp -m statistic --mode random --probability 0.$UDPLOSS -j DROP
  local KA KB PA PB; KA=$(wg genkey); KB=$(wg genkey); PA=$(echo $KA | wg pubkey); PB=$(echo $KB | wg pubkey); sudo mkdir -p /etc/wireguard; echo $KA | sudo tee /etc/wireguard/u2nrt-ka > /dev/null; echo $KB | sudo tee /etc/wireguard/u2nrt-kb > /dev/null; sudo chmod 600 /etc/wireguard/u2nrt-ka /etc/wireguard/u2nrt-kb   # /etc/wireguard: Ubuntu 26.04's AppArmor profile lets wg read key files only there
  if [ $arm = P ]; then EA=198.18.0.2:51820; LB=51820
  else
    BIN=$BN; [ $arm = R -o $arm = D ] && BIN=$BR; LB=19600; EA=127.0.0.1:18460
    local SF="-listen-udp 198.18.0.2:18390" CF="-connect-udp 198.18.0.2:18390"
    [ $arm = D ] && { SF=""; CF="-connect 198.18.0.2:18360"; }
    sudo ip netns exec u2nb $BIN server -listen 198.18.0.2:18360 $SF $SXF -forward 127.0.0.1:19600 -metrics 127.0.0.1:19102 $SK 2>${SRVLOG:-/dev/null} & SP=$!
    sleep 0.5
    sudo ip netns exec u2na $BIN client -listen 127.0.0.1:18460 $CF -lanes ${LANES:-4} $XF -metrics 127.0.0.1:19101 $CK 2>${CLILOG:-/dev/null} & CP=$!
    sleep 1.5
  fi
  sudo ip netns exec u2nb bash -c "ip link add wg0 type wireguard; wg set wg0 private-key /etc/wireguard/u2nrt-kb listen-port $LB peer $PA allowed-ips 198.18.50.1/32; ip addr add 198.18.50.2/24 dev wg0; ip link set wg0 mtu 1380 up"
  sudo ip netns exec u2na bash -c "ip link add wg0 type wireguard; wg set wg0 private-key /etc/wireguard/u2nrt-ka peer $PB allowed-ips 198.18.50.2/32 endpoint $EA persistent-keepalive 25; ip addr add 198.18.50.1/24 dev wg0; ip link set wg0 mtu 1380 up"
  sleep 1
  up=0; for t in 1 2 3 4 5 6 7 8; do sudo ip netns exec u2na ping -c 2 -W 2 198.18.50.2 > /dev/null 2>&1 && { up=1; break; }; [ -z "$UDPBLOCK" ] && break; done
  [ $up = 1 ] || { echo "$loss $arm: tunnel did not come up"; return; }
  [ -n "$UDPBLOCK" ] && ( sleep $UDPBLOCK; sudo ip netns exec u2na iptables -D OUTPUT -o vA -p udp --dport 18390 -j DROP ) &
  # SHAPE_A / SHAPE_B (Mbit) override the rate of one direction: A = vA egress (client -> server: the upload and the acks of a download), B = vB egress (the download data); e.g. SHAPE_A=58 SHAPE_B=480 for a policed uplink
  # SHAPE=100 (Mbit): a token-bucket link of that rate in BOTH directions (20 ms RTT, ~1.5 MB buffer); STEP="50,200" changes it to 50 at 1/3 of the run and back to 200 at 2/3
  if [ -n "$SHAPE" ]; then
    for p in "u2na vA" "u2nb vB"; do set -- $p
      sudo ip netns exec $1 tc qdisc replace dev $2 root handle 1: netem delay ${DLY:-10}ms ${JITTER:+${JITTER}ms} ${SHLOSS:+loss $SHLOSS} ${REORDER:+reorder ${REORDER}% 50%} limit 100000
      sudo ip netns exec $1 tc qdisc add dev $2 parent 1:1 handle 10: tbf rate $([ $1 = u2na ] && echo ${SHAPE_A:-$SHAPE} || echo ${SHAPE_B:-$SHAPE})mbit burst 64kb limit ${SHBUF:-1500}kb
    done
    if [ -n "$STEP" ]; then
      lo=${STEP%%,*}; hi=${STEP##*,}
      ( sleep $((SECS/3)); for p in "u2na vA" "u2nb vB"; do set -- $p; sudo ip netns exec $1 tc qdisc change dev $2 parent 1:1 handle 10: tbf rate ${lo}mbit burst 64kb limit ${SHBUF:-1500}kb; done
        sleep $((SECS/3)); for p in "u2na vA" "u2nb vB"; do set -- $p; sudo ip netns exec $1 tc qdisc change dev $2 parent 1:1 handle 10: tbf rate ${hi}mbit burst 64kb limit ${SHBUF:-1500}kb; done ) &
    fi
  fi
  # DSTEP=1: the path delay (each way) alternates 10 ms / 20 ms every 10 s (a +20 ms RTT step), JITTER=8: uniform-ish +-8 ms per packet
  if [ -n "$DSTEP" ]; then
    ( d=20; while sleep 10; do for p in "u2na vA" "u2nb vB"; do set -- $p; sudo ip netns exec $1 tc qdisc change dev $2 root handle 1: netem delay ${d}ms ${JITTER:+${JITTER}ms} ${SHLOSS:+loss $SHLOSS} limit 100000; done; [ $d = 20 ] && d=10 || d=20; done ) > /dev/null 2>&1 &
    DJ="$DJ $!"
  fi
  # JWANDER=8: the path delay (each way) wanders 10..10+N ms, a new random value every 100 ms (RTT moves like a cellular path without per-packet reordering)
  if [ -n "$JWANDER" ]; then
    ( while sleep 0.1; do for p in "u2na vA" "u2nb vB"; do set -- $p; sudo ip netns exec $1 tc qdisc change dev $2 root handle 1: netem delay $((10 + RANDOM % (JWANDER+1)))ms ${SHLOSS:+loss $SHLOSS} limit 100000; done; done ) > /dev/null 2>&1 &
    DJ="$DJ $!"
  fi
  # BURST=MS:EVERY (needs SHAPE): the server->client direction (vB egress, the data of a download) drops everything for about MS ms every EVERY s (a burst loss on all lanes at once; tc change takes a few ms, so the window is MS plus about 5-10 ms)
  if [ -n "$BURST" ] && [ -n "$SHAPE" ]; then
    ( bms=${BURST%%:*}; bev=${BURST##*:}; sleep $bev
      while true; do
        sudo ip netns exec u2nb tc qdisc change dev vB root handle 1: netem delay ${DLY:-10}ms ${JITTER:+${JITTER}ms} loss 100% limit 100000
        sleep $(awk "BEGIN{print $bms/1000}")
        sudo ip netns exec u2nb tc qdisc change dev vB root handle 1: netem delay ${DLY:-10}ms ${JITTER:+${JITTER}ms} limit 100000
        sleep $bev
      done ) > /dev/null 2>&1 &
    DJ="$DJ $!"
  fi
  # LOSS_BA=10%: loss on the server->client direction only (the ack direction of an upload); LANE_LOSS=30: that percent of ONE lane's datagrams (by its source port) is dropped by the client's firewall
  [ -n "$LOSS_BA" ] && sudo ip netns exec u2nb tc qdisc change dev vB root netem delay 10ms loss $LOSS_BA limit 100000
  if [ -n "$LANE_LOSS" ] && [ $arm != P ] && [ $arm != D ]; then
    lp=$(sudo ip netns exec u2na ss -unH 2>/dev/null | awk '/198.18.0.2:18390/{for(i=1;i<=NF;i++) if($i ~ /^10\.99\.0\.1:/){n=split($i,a,":"); print a[n]}}' | sort -n | head -1)
    echo "   dropping $LANE_LOSS % of the lane with source port $lp"
    sudo ip netns exec u2na iptables -A OUTPUT -p udp --sport $lp -m statistic --mode random --probability 0.$LANE_LOSS -j DROP
  fi
  sudo ip netns exec u2nb iperf3 -s ${UPFIRST:+} $([ -z "$UPFIRST" ] && echo -1) -B 198.18.50.2 > /dev/null 2>&1 &   # one-off server (-1) unless an UPFIRST phase needs two tests in a row
  sleep 0.5
  local mb
  # ATTACK=hello|auth|data|mix, ARATE (pps, default 50000), ASECS (default 12): an attacker in its own namespace (198.18.8.2) floods the server's UDP lane port 6 s into the run; the server's CPU over the attack window is reported
  if [ -n "$ATTACK" ] && [ $arm != P ] && [ $arm != D ]; then
    sudo ip netns add u2nc; sudo ip link add vC type veth peer name vD; sudo ip link set vC netns u2nc; sudo ip link set vD netns u2nb
    sudo ip -n u2nc addr add 198.18.8.2/30 dev vC; sudo ip -n u2nb addr add 198.18.8.1/30 dev vD
    sudo ip -n u2nc link set vC up; sudo ip -n u2nb link set vD up; sudo ip -n u2nc link set lo up
    sudo ip netns exec u2nc ip route add 198.18.0.2/32 via 198.18.8.1
    sudo ip netns exec u2nb sysctl -qw net.ipv4.conf.all.rp_filter=0 net.ipv4.conf.vD.rp_filter=0 2>/dev/null
    ( sleep 6
      spid=$(pgrep -f "^$BIN server" | head -1)
      tk() { awk '{print $14+$15}' /proc/$spid/stat; }
      rss0=$(awk '/VmRSS/{print $2}' /proc/$spid/status)
      t0=$(tk)
      sudo ip netns exec u2nc python3 $HERE/attack.py $ATTACK ${ARATE:-50000} ${ASECS:-12} > /tmp/attack.out 2>&1
      t1=$(tk); rss1=$(awk '/VmRSS/{print $2}' /proc/$spid/status)
      echo "   server cpu during the attack: $((t1-t0)) ticks over ${ASECS:-12} s = $(( (t1-t0) / ${ASECS:-12} ))% of a core (ticks are 1/100 s); server RSS $rss0 -> $rss1 kB" >> /tmp/attack.out ) &
  fi
  if [ -n "$PERF" ] && [ $arm != P ] && [ $arm != D ]; then
    PERFPIDS=""
    for role in client server; do pid=$(pgrep -f "^$BIN $role" | head -1); [ -n "$pid" ] && { sudo perf record -F 999 -p $pid -o /tmp/perf_$role.data -- sleep 10 > /dev/null 2>&1 & PERFPIDS="$PERFPIDS $!"; }; done
  fi
  sudo ip netns exec u2na ping -s 1200 -i 0.2 -c $(((SECS+${UPFIRST:-0})*5)) 198.18.50.2 > /tmp/rt_ping.out 2>&1 &
  PINGPID=$!
  # XTRAFFIC=N: N cross-traffic TCP flows from u2nb to u2na across the same shaped link but NOT through the tunnel, for the whole run (an uncontrolled standing queue like the other flows and the ISP queue of the real link); XRATE=Mbit paces them (default unpaced)
  if [ -n "$XTRAFFIC" ]; then
    sudo ip netns exec u2nb iperf3 -s -B 198.18.0.2 -p 5299 -D > /dev/null 2>&1; sleep 0.5
    sudo ip netns exec u2na iperf3 -c 198.18.0.2 -p 5299 -R -t $((SECS+12)) -P $XTRAFFIC ${XRATE:+-b ${XRATE}M} > /tmp/rt_xtraffic.out 2>&1 &
    XPID=$!; sleep 5
  fi
  # UPFIRST=N: an upload of N seconds with the same streams runs first in the SAME session with no gap (the U1b cells run back to back: the upload leaves an inflated floor window behind), then the measured run; the ping stats cover the measured run only
  [ -n "$UPFIRST" ] && sudo ip netns exec u2na iperf3 -c 198.18.50.2 -t $UPFIRST -P $STREAMS -J > /tmp/rt_iperf_up.json 2>/dev/null; [ -n "$UPFIRST" ] && sleep 3   # the iperf3 server must finish the first test before it accepts the second
  sudo ip netns exec u2na iperf3 -c 198.18.50.2 -t $SECS -O 2 -P $STREAMS ${REV:+-R} ${RATE:+-b $RATE} -J > /tmp/rt_iperf.json 2>/dev/null
  wait $PINGPID 2>/dev/null
  mb=$(python3 -c "
import json,re,statistics as st
try:
    d=json.load(open('/tmp/rt_iperf.json')); iv=[round(x['sum']['bits_per_second']/1e6) for x in d['intervals']]
    import os
    p=[float(x) for x in re.findall(r'time=([0-9.]+)',open('/tmp/rt_ping.out').read())]
    p=p[int(os.environ.get('UPFIRST') or 0)*5:]
    th=' | '.join('%.1f/%.1f'%(st.median(c),sorted(c)[int(len(c)*0.95)-1]) for c in [p[i:i+300] for i in range(0,len(p),300)] if len(c)>=100)
    print('%.0f  [per second: %s]  loaded ping p50 %.1f ms p95 %.1f ms  (by 60 s p50/p95: %s)'%(d['end']['sum_received']['bits_per_second']/1e6,' '.join(map(str,iv)),st.median(p) if p else -1,sorted(p)[int(len(p)*0.95)-1] if p else -1,th))
except Exception as e: print(-1, e)")
  if [ -n "$PERF" ] && [ $arm != P ] && [ $arm != D ]; then
    sleep 1; [ -n "$PERFPIDS" ] && wait $PERFPIDS 2>/dev/null
    for role in client server; do echo "   perf $role (top symbols, self time):"; sudo perf report -i /tmp/perf_$role.data --stdio --no-children 2>/dev/null | grep -v '^#' | grep -v '^$' | head -${PERF:-12} | sed 's/^/     /'; done
  fi
  local ctr=""
  [ $arm != P -a $arm != D ] && ctr=$(sudo ip netns exec u2na curl -s 127.0.0.1:19101/metrics 2>/dev/null | grep -E '^udp2nlane_(skipped_total|late_total|udp_(sendmmsg_calls|send_messages|send_datagrams|recvmmsg_calls|recv_messages|recv_datagrams|send_eagain|send_short|send_err)_total|redials_total|redial_parked_total|lane_cap_(kbit|cuts_total|cuts_loss_total|cuts_delay_total|grows_total)|lane_udp_(spurious_total|spurious_bytes_total|retx_frames_total|retx_aged_total|retx_giveup_total_total|lost_total|slid_total|ack_rx_total|retx_hedged_total|inflight_evicted_total|pto_total|handed_over_total))[ {]' | awk '{n=$1; sub(/\{.*/,"",n); sub(/udp2nlane_lane_udp_/,"",n); sub(/udp2nlane_/,"",n); s[n]+=$2} END{for(k in s) printf "%s=%d ",k,s[k]}')
  local rx=""
  [ -n "$SP" ] && rx=$(sudo ip netns exec u2nb curl -s 127.0.0.1:19102/metrics 2>/dev/null | grep -E '^udp2nlane_(udp_(sendmmsg_calls|send_messages|send_datagrams|recvmmsg_calls|recv_messages|recv_datagrams|send_eagain|send_short|send_err)_total|udp_bad_tag_total|udp_bad_cookie_total|udp_hello_total|skip_notices_applied_total|skip_notices_sent_total|delivered_total|reordered_total|late_total|late_dropped_total|dup_dropped_total|skipped_total|hold_max_seconds|reorder_wait_seconds)[ {]' | awk '{n=$1; sub(/\{.*/,"",n); sub(/udp2nlane_/,"",n); printf "%s=%s ",n,$NF}')
  local trn=""
  [ $arm != P ] && trn=$(sudo ip netns exec u2na curl -s 127.0.0.1:19101/metrics 2>/dev/null | awk '/^udp2nlane_lane_transport\{/{ if ($NF==1) { match($0,/lane="[0-9]+"/); l=substr($0,RSTART+6,RLENGTH-7); match($0,/transport="[a-z]+"/); t=substr($0,RSTART+11,RLENGTH-12); printf "L%s=%s ",l,t } }')
  BV=$( f=$BR; [ "$arm" = N ] && f=$BN; t=$(grep -o 'exec [^ ]*' "$f" 2>/dev/null | cut -d' ' -f2); [ -n "$t" ] && f=$t; echo "$($f --version 2>/dev/null | head -1 | tr ' ' '_') sha=$(sha256sum "$f" 2>/dev/null | cut -c1-8)" )
  echo "loss $loss arm $arm streams $STREAMS: $mb Mbit  bin=$BV  lane transports at the end: $trn $ctr"
  [ -n "$rx" ] && echo "   receiver: $rx"
  [ -n "$SRVLOG" ] && [ -s "$SRVLOG" ] && echo "   server cap trace (session bucket Mbit per second): $(grep -a "^lane_cap" $SRVLOG | sed "s/.*bucket=\([0-9]*\)Mbit.*/\1/" | tr "\n" " ")"
  [ -n "$CLILOG" ] && [ -s "$CLILOG" ] && echo "   cap trace (session bucket Mbit per second): $(grep -a "^lane_cap" $CLILOG | sed "s/.*bucket=\([0-9]*\)Mbit.*/\1/" | tr "\n" " ")"
  [ -n "$ATTACK" ] && [ -f /tmp/attack.out ] && { sleep 1; sed "s/^/   /" /tmp/attack.out; rm -f /tmp/attack.out; }
  [ -n "$DJ" ] && kill $DJ 2>/dev/null; DJ=
  [ -n "$SP" ] && sudo kill $SP $CP 2>/dev/null
}
for L in ${LOSSES:-0% 1%}; do for a in ${ARMS:-P N R D}; do run_arm $L $a; done; done
echo finished
