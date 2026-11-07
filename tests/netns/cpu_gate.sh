#!/bin/bash
# CPU gate rehearsal (.agent/kb/UDPLANE.md section 14 f): WHOLE-HOST busy time (/proc/stat, all cores, user+nice+system+irq+softirq+steal) of a fixed-rate UDP load
# through WireGuard over: Z = nothing (the load alone), A = plain WireGuard (the control), B = the UDP lane, C = the UDP lane with -lane-gso 1, D = the TCP lanes.
# Two namespaces joined by a veth pair with 10 ms delay each way and no loss; iperf3 -u at RATE Mbit for SECS seconds; busy time is sampled over the middle of the run.
# Order Z A B C D Z A B C D (ABAB style). Default tool buffers, nothing tuned per arm. Prints millicores (busy cores x 1000), the tunnel cost (arm minus Z), the ratio to plain
# WireGuard ((arm - Z) / (A - Z), gate: <= 1.3 for the UDP lane) and the full-size ping p50 under load.
# This is a REHEARSAL on x86 (both ends on one host): it catches gross problems before the router. The decision is made on the router (aarch64 musl) against a server on vps-a.
# usage: cpu_gate.sh BIN [RATE_MBIT=200] [SECS=60] [LANES=4]      needs sudo (netns), wg, iperf3; takes the lab lock and pauses the soaks while it runs; run under bash with timeout
ulimit -u 3000
BIN=$(readlink -f "$1"); RATE=${2:-200}; SECS=${3:-60}; LANES=${4:-4}
W=/tmp/u2nbench; LOCK=${U2N_LOCK:-$W/lock}
[ -x "$BIN" ] || { echo "usage: cpu_gate.sh BIN [RATE] [SECS] [LANES]"; exit 2; }
. $W/keys.env || { echo "run keys_setup.sh first"; exit 2; }
exec 9> $LOCK; flock 9           # other lab jobs sharing U2N_LOCK wait; a soak that watches /tmp/soak.pause skips its load
touch /tmp/soak.pause
cleanup() {
  for n in u2na u2nb; do sudo ip netns pids $n 2>/dev/null | xargs -r sudo kill 2>/dev/null; done; sleep 0.3
  for n in u2na u2nb; do sudo ip netns del $n 2>/dev/null; done
}
trap 'cleanup; rm -f /tmp/soak.pause' EXIT
echo "soaks paused; waiting 75 s for their last load to end"; sleep 75
busy() { awk '/^cpu /{print $2+$3+$4+$7+$8+$9}' /proc/stat; }      # busy jiffies, all cores
TCK=$(getconf CLK_TCK)
OUT=$W/gate_rows.txt; : > $OUT
pdump() { python3 -I -c "
import os
for p in os.listdir('/proc'):
    if p.isdigit():
        try:
            f=open('/proc/%s/stat'%p).read(); c=f[f.index('(')+1:f.rindex(')')]; r=f[f.rindex(')')+2:].split(); print(p,c.replace(' ','_'),int(r[11])+int(r[12]))
        except Exception: pass
" > $1; }
pdelta() { python3 -I - $1 $2 <<'PY'
import sys
a={l.split()[0]:l.split() for l in open(sys.argv[1])}
d=[]
for l in open(sys.argv[2]):
    p=l.split()
    if p[0] in a: d.append((int(p[2])-int(a[p[0]][2]),p[0],p[1]))
    else: d.append((int(p[2]),p[0],p[1]+'(new)'))
d.sort(reverse=True)
print("  CPU ticks over the window (top 8, 100 ticks = 1 core-second):", " | ".join("%s %s %d"%(c,p,t) for t,p,c in d[:8]))
PY
}
run_arm() { # name
  local arm=$1 SP="" CP=""
  cleanup
  $W/ns_up.sh 0% > /dev/null
  local KA KB PA PB
  KA=$(wg genkey); KB=$(wg genkey); PA=$(echo $KA | wg pubkey); PB=$(echo $KB | wg pubkey)
  echo $KA > $W/ka; echo $KB > $W/kb
  local EA EB LB
  case $arm in
    Z) ;;
    A) EA=198.18.0.2:51820; LB=51820 ;;
    B|C|D)
      LB=19600; EA=127.0.0.1:18460
      local SF="" CF="" GF=""
      [ $arm = B ] && { SF="-listen-udp 198.18.0.2:18390"; CF="-connect-udp 198.18.0.2:18390"; }
      [ $arm = C ] && { SF="-listen-udp 198.18.0.2:18390 -lane-gso 1"; CF="-connect-udp 198.18.0.2:18390 -lane-gso 1"; }
      [ $arm = D ] && { SF=""; CF="-connect 198.18.0.2:18360"; }
      sudo ip netns exec u2nb $BIN server -listen 198.18.0.2:18360 $SF -forward 127.0.0.1:19600 $SK 2>/dev/null & SP=$!
      sleep 0.5
      sudo ip netns exec u2na $BIN client -listen 127.0.0.1:18460 $CF -lanes $LANES $XF -metrics 127.0.0.1:19101 $CK 2>/dev/null & CP=$!
      sleep 1.5 ;;
  esac
  local TGT=198.18.0.2
  if [ $arm != Z ]; then
    TGT=198.18.50.2
    sudo ip netns exec u2nb bash -c "ip link add wg0 type wireguard; wg set wg0 private-key $W/kb listen-port $LB peer $PA allowed-ips 198.18.50.1/32; ip addr add 198.18.50.2/24 dev wg0; ip link set wg0 mtu 1380 up"
    sudo ip netns exec u2na bash -c "ip link add wg0 type wireguard; wg set wg0 private-key $W/ka peer $PB allowed-ips 198.18.50.2/32 endpoint $EA persistent-keepalive 25; ip addr add 198.18.50.1/24 dev wg0; ip link set wg0 mtu 1380 up"
    sleep 1
    sudo ip netns exec u2na ping -c 3 -W 2 $TGT > /dev/null 2>&1 || { echo "$arm: tunnel did not come up"; return; }
  fi
  sudo ip netns exec u2nb iperf3 -s -1 -B $TGT > /dev/null 2>&1 &
  sleep 0.5
  sudo ip netns exec u2na iperf3 -u -b ${RATE}M -l 1300 -c $TGT -t $SECS -O 3 -J > $W/gate_iperf.json 2>&1 &
  local IP=$!
  sleep 5
  sudo ip netns exec u2na ping -s 1200 -i 0.2 -c $(( (SECS - 12) * 5 )) $TGT > $W/gate_ping.out 2>&1 &
  sleep 3
  local b0 b1; local f0; f0=$(awk '/^cpu /{print $2,$3,$4,$7,$8,$9}' /proc/stat); sirq0=$(grep -E "NET_RX|NET_TX" /proc/softirqs | awk '{s=0;for(i=2;i<=NF;i++)s+=$i;printf "%s ",s}'); b0=$(busy); local t0=$(date +%s.%N); pdump $W/pd0.txt
  sleep $((SECS - 16))
  local f1; f1=$(awk '/^cpu /{print $2,$3,$4,$7,$8,$9}' /proc/stat); sirq1=$(grep -E "NET_RX|NET_TX" /proc/softirqs | awk '{s=0;for(i=2;i<=NF;i++)s+=$i;printf "%s ",s}'); echo "  jiffies user nice sys irq softirq steal: $f0 -> $f1; NET_RX NET_TX count: $sirq0 -> $sirq1"; b1=$(busy); local t1=$(date +%s.%N); pdump $W/pd1.txt
  wait $IP
  local mc loss p50
  mc=$(awk -v a=$b0 -v b=$b1 -v t0=$t0 -v t1=$t1 -v h=$TCK 'BEGIN{printf "%.0f", 1000*((b-a)/h)/(t1-t0)}')
  read mbit loss < <(python3 -c "
import json
try:
    d=json.load(open('$W/gate_iperf.json'))['end']['sum']; print('%.0f %.2f'%(d['bits_per_second']/1e6, d.get('lost_percent',0)))
except Exception: print('0 -1')")
  p50=$(python3 -c "
import re,statistics as st
v=[float(x) for x in re.findall(r'time=([0-9.]+)',open('$W/gate_ping.out').read())[3:]]
print('%.1f'%st.median(v) if v else 'NA')")
  echo "$arm $mc $mbit $loss $p50" | tee -a $OUT
  pdelta $W/pd0.txt $W/pd1.txt
  echo "  tool own cpu seconds (utime+stime, server/client):"; [ -n "$SP" ] && for q in $SP $CP; do for c in $(pgrep -P $q) $q; do awk '{printf "    %s %.1f s\n",$2,($14+$15)/'$TCK'}' /proc/$c/stat 2>/dev/null; done; done
  [ -n "$SP" ] && { echo "  process ticks (utime stime) server/client:"; for q in $(pgrep -P $SP; echo $SP) $(pgrep -P $CP; echo $CP); do awk '{print "   ",$2,$14,$15}' /proc/$q/stat 2>/dev/null; done; }
  [ -n "$SP" ] && { echo -n "  client tx counters (calls msgs datagrams): "; sudo ip netns exec u2na curl -s 127.0.0.1:19101/metrics 2>/dev/null | grep -E '^udp2nlane_(udp_send(mmsg_calls|_messages|_datagrams)_total|lane_udp_inflight)' | awk '{printf "%s ",$2}'; echo; }
  [ -n "$SP" ] && sudo kill $SP $CP 2>/dev/null
}
echo "arm millicores delivered_Mbit loss% ping_p50_ms   (rate $RATE Mbit, $SECS s, $LANES lanes)"
echo "idle host:"; i0=$(busy); sleep 10; i1=$(busy); awk -v a=$i0 -v b=$i1 -v h=$TCK 'BEGIN{printf "  %.0f millicores\n", 1000*((b-a)/h)/10}'
for arm in ${ARMS:-Z A B C D Z A B C D}; do run_arm $arm; done
SECS_WIN=$((SECS - 16))
python3 - <<P
import statistics as st
rows=[l.split() for l in open("$OUT") if l.strip()]
m={}
for r in rows:
    m.setdefault(r[0],[]).append((float(r[1]),float(r[2]),float(r[4]) if r[4]!='NA' else None))
med=lambda a,i: st.median([x[i] for x in a if x[i] is not None]) if any(x[i] is not None for x in a) else None
z=med(m.get('Z',[]),0) or 0; a=med(m.get('A',[]),0) or 0
WIN=$SECS_WIN
print("\nmedians over the two rounds (millicores of the whole host; core-seconds over the %d s window in brackets):" % WIN)
quiet = (a - z) * WIN / 1000.0 < 10.0
for k in 'ZABCD':
    if k not in m: continue
    c=med(m[k],0); tun=c-z
    ratio=(tun/(a-z)) if k not in 'ZA' and a>z else None
    names={'Z':'load alone','A':'plain WireGuard (control)','B':'WG over the UDP lane','C':'WG over the UDP lane + GSO','D':'WG over the TCP lanes'}
    rs = "-" if ratio is None else ("too quiet to read" if quiet else "%.2f" % ratio)
    print("  %s %-28s %5.0f mc (%5.1f core-s)   tunnel cost %5.0f mc (%5.1f core-s)   ratio to plain WG %s   delivered %.0f Mbit   ping p50 %s ms" % (k,names[k],c,c*WIN/1000.0,tun,tun*WIN/1000.0,rs,med(m[k],1),med(m[k],2)))
if quiet: print("plain WG minus load alone is under 10 core-seconds over the window: no ratio is stated (too quiet to read on this host); on the router the ratio is the number")
print("gate: ratio <= 1.30 for B (UDP lane). Rehearsal only: the decision is on the router.")
P
