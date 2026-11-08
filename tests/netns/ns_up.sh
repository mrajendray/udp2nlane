#!/bin/bash
# isolated test network: two namespaces joined by a veth pair with 10 ms delay each way and some loss (production traffic is not involved)
LOSS=${1:-0.3%}
sudo ip netns del u2na 2>/dev/null; sudo ip netns del u2nb 2>/dev/null
sudo ip netns add u2na; sudo ip netns add u2nb
sudo ip link add vA type veth peer name vB
sudo ip link set vA netns u2na; sudo ip link set vB netns u2nb
sudo ip -n u2na addr add 198.18.0.1/30 dev vA; sudo ip -n u2nb addr add 198.18.0.2/30 dev vB
sudo ip -n u2na link set vA up; sudo ip -n u2nb link set vB up
sudo ip -n u2na link set lo up; sudo ip -n u2nb link set lo up
sudo ip netns exec u2na tc qdisc add dev vA root netem delay 10ms loss $LOSS limit 100000 $NETEM_EXTRA
sudo ip netns exec u2nb tc qdisc add dev vB root netem delay 10ms loss $LOSS limit 100000 $NETEM_EXTRA
sudo ip netns exec u2na ping -c 2 -W 1 198.18.0.2 | tail -2
