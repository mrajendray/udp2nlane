#!/bin/bash
# auto transport fallback in the isolated netns pair (u2na client, u2nb server): the plain TCP port is dropped from the start -> lanes fall back to ws; then the ws port is dropped too -> wss;
# then both are released -> the probe brings the lanes back (to ws, then tcp). 20,000 pkt/s flow all the time; each phase prints the lanes' transports and the frames the server received
# per second during the last 5 s (the blast sink is not used for the verdict: it stops at the first silence of 1.5 s, and the switch-overs are silences). usage: fallback_test.sh BIN
. /tmp/u2nbench/keys.env
BIN=$1; W=/tmp/u2nbench
$W/ns_up.sh 0% >/dev/null
SKT="$SK"; sudo ip netns exec u2nb iptables -F
sudo ip netns exec u2nb $BIN server -listen 198.18.0.2:18360 -listen-ws 198.18.0.2:18380 -listen-wss 198.18.0.2:18383 -forward 127.0.0.1:19600 $SKT -stats 1s 2>$W/fb_srv.err & SP=$!
sleep 1
PIN=$(grep -o '[0-9a-f]\{64\}' $W/fb_srv.err | head -1)
sudo ip netns exec u2nb iptables -A INPUT -p tcp --dport 18360 -j DROP
sudo ip netns exec u2na $BIN client -listen 127.0.0.1:18460 -transport auto -connect 198.18.0.2:18360 -connect-ws 198.18.0.2:18380 -connect-wss 198.18.0.2:18383 -tls-pin $PIN -probe-s 8 -lanes 4 $CK -stats 1s 2>$W/fb_cli.err & CP=$!
sleep 1
sudo ip netns exec u2nb $W/blast sink 19600 85 > $W/fb_sink.out & KP=$!
sleep 0.3
sudo ip netns exec u2na $W/blast blast 18460 20000 85 1380 > $W/fb_blast.out & BP=$!
srvrx() { python3 - <<'P'
import re
rows=[sum(int(x) for x in re.findall(r'rx=(\d+)',l)) for l in open('/tmp/u2nbench/fb_srv.err') if ' 0{up=' in l]
print('server rx %d/s' % ((rows[-1]-rows[-6])//5) if len(rows)>6 else 'server rx ?')
P
}
trs() { grep -o ' [0-3]{up=[01][^}]* tr=[a-z]*' $W/fb_cli.err | tail -4 | sed 's/{.*tr=/ /' | tr '\n' ' '; }
sleep 20; echo "t=20 s (tcp blocked):  $(trs) $(srvrx)"
sudo ip netns exec u2nb iptables -A INPUT -p tcp --dport 18380 -j DROP
sleep 28; echo "t=48 s (tcp+ws blocked): $(trs) $(srvrx)"
sudo ip netns exec u2nb iptables -F
sleep 30; echo "t=78 s (all released):  $(trs) $(srvrx)"
wait $BP; wait $KP
sudo kill $SP $CP 2>/dev/null; sleep 0.3
echo "RESULT: $(cat $W/fb_sink.out | cut -c1-200)"
echo "transport log:"; grep '\[transport\]' $W/fb_cli.err | cut -c1-180
