#!/bin/bash
# Relay test: two sites, both behind NAT, each dials the relay; the relay joins their channels (static routes in the peers file).
#   ROLE=relay   on the relay host (RELAY):   lanes in, routes between sites, no local WireGuard needed
#   ROLE=site    on each site:                 the site's WireGuard talks to 127.0.0.1:$LOCAL_PORT, channel $CHAN
# env: ROLE (relay|site), RELAY (relay address, for sites), CHAN (channel number of the route, default 10), LOCAL_PORT (3410),
#      WG_ADDR (site: 127.0.0.1:PORT where the site's WireGuard listens, so frames reach a WireGuard that never sends first),
#      plus TRANSPORT, LANES, LANE_PORT, KEY_DIR (relay: server.key, peers; site: client.key, server.pub), RATE_MBIT, METRICS, BIN, DRY_RUN.
# peers file of the relay, for example:
#     site site-a <SITE_A_PUBLIC_KEY> rate 400
#     site site-b <SITE_B_PUBLIC_KEY> rate 300
#     route site-a:10 site-b:10
set -euo pipefail
. "$(dirname "$0")/common.sh"
case "${1:-}" in -h|--help) sed -n '2,12p' "$0"; exit 0;; esac
need ROLE; CHAN=${CHAN:-10}; LOCAL_PORT=${LOCAL_PORT:-3410}
case "$ROLE" in
  relay) run $BIN server $(lane_flags server) -key-file "$KEY_DIR/server.key" -peers "$KEY_DIR/peers" $(common_flags);;
  site)  need RELAY
         run $BIN client -listen-chan $CHAN:$LOCAL_PORT${WG_ADDR:+:$WG_ADDR} $(lane_flags client "$RELAY") -lanes $LANES \
             -key-file "$KEY_DIR/client.key" -server-key "$(cat "$KEY_DIR/server.pub")" $(common_flags);;
  *) echo "ROLE must be relay or site"; exit 2;;
esac
