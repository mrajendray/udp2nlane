#!/bin/bash
# 30 s of saturating traffic through a 480 Mbit, 20 ms RTT link: do BBR's low-window episodes (ProbeRTT) line up with the >=200 ms reorder holds?
. /tmp/u2nbench/keys.env
BIN=$1; SECS=40; RATE=${2:-44000}
sudo ip netns del u2na 2>/dev/null; sudo ip netns del u2nb 2>/dev/null
sudo ip netns add u2na; sudo ip netns add u2nb; sudo ip link add vA type veth peer name vB
sudo ip link set vA netns u2na; sudo ip link set vB netns u2nb
sudo ip -n u2na addr add 198.18.0.1/30 dev vA; sudo ip -n u2nb addr add 198.18.0.2/30 dev vB
sudo ip -n u2na link set vA up; sudo ip -n u2nb link set vB up; sudo ip -n u2na link set lo up; sudo ip -n u2nb link set lo up
sudo ip netns exec u2na tc qdisc add dev vA root handle 1: netem delay 10ms
sudo ip netns exec u2na tc qdisc add dev vA parent 1:1 handle 10: tbf rate 480mbit burst 48kb limit 60kb
sudo ip netns exec u2nb tc qdisc add dev vB root netem delay 10ms loss 0.05% rate 480mbit limit 300
sudo ip netns exec u2nb $BIN server -listen 198.18.0.2:18360 -forward 127.0.0.1:19600 $SK -stats 1s -lowat 65536 -fast 150 $XF 2>/tmp/u2nbench/srv.err &
sleep 0.4
sudo ip netns exec u2na $BIN client -listen 127.0.0.1:18460 -connect 198.18.0.2:18360 -lanes 4 $CK $CF -stats 1s -lowat 65536 -fast 150 $XF 2>/tmp/u2nbench/cli.err &
sleep 1.2
sudo ip netns exec u2nb /tmp/u2nbench/blast sink 19600 $SECS > /tmp/u2nbench/sink.out &
KP=$!
sleep 0.3
(sleep 12; sudo ip netns exec u2na tc qdisc change dev vA parent 1:1 handle 10: tbf rate 300mbit burst 48kb limit 60kb; sleep 12; sudo ip netns exec u2na tc qdisc change dev vA parent 1:1 handle 10: tbf rate 480mbit burst 48kb limit 60kb) &
sudo ip netns exec u2na /tmp/u2nbench/blast blast 18460 $RATE $SECS 1380 > /tmp/u2nbench/blast.out
wait $KP
sudo pkill -f "[u]dp2ntcp-rs-0.0.1[0-9] (server|client) -listen 10.99" 2>/dev/null; sudo pkill -f "[u]dp2ntcp-rs-0.0.1[0-9] client -listen 127.0.0.1:18460" 2>/dev/null; sleep 0.5
sudo ip netns del u2na 2>/dev/null; sudo ip netns del u2nb 2>/dev/null
