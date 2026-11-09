#!/bin/bash
# Two-host test: one site (client) and one server, WireGuard on top. Run it once on each host with ROLE set.
#   ROLE=server  on the host with the public address (SITE_B):   tests/realworld/two_host.sh
#   ROLE=client  on the site behind NAT (SITE_A):                 tests/realworld/two_host.sh
# env: ROLE (server|client), SITE_B (server address, for the client), TRANSPORT (tcp|udp|ws|wss|auto, default tcp), LANES (4),
#      LANE_PORT (8300), WG_PORT (51820, server: where the local WireGuard listens), LOCAL_PORT (3400, client: WireGuard's Endpoint),
#      KEY_DIR (/etc/udp2nlane: server.key, client.key, server.pub, peers), RATE_MBIT (0), METRICS (unset), TLS_PIN (wss),
#      BIN (udp2nlane), DRY_RUN (1 = print only; 0 = run).
# The WireGuard interfaces are yours to configure: the client's peer Endpoint is 127.0.0.1:$LOCAL_PORT, the server's WireGuard
# listens on 127.0.0.1:$WG_PORT (or any address the server can forward to). Then run measure.sh on the client.
set -euo pipefail
. "$(dirname "$0")/common.sh"
case "${1:-}" in -h|--help) sed -n '2,10p' "$0"; exit 0;; esac
need ROLE
case "$ROLE" in
  server) [ -s "$KEY_DIR/peers" ] || { echo "need $KEY_DIR/peers with a line: site NAME CLIENT_PUBLIC_KEY"; exit 2; }
          run $BIN server $(lane_flags server) -forward 127.0.0.1:$WG_PORT -key-file "$KEY_DIR/server.key" -peers "$KEY_DIR/peers" $(common_flags);;
  client) need SITE_B
          run $BIN client -listen 127.0.0.1:$LOCAL_PORT $(lane_flags client "$SITE_B") -lanes $LANES -key-file "$KEY_DIR/client.key" \
              -server-key "$(cat "$KEY_DIR/server.pub")" $(common_flags);;
  *) echo "ROLE must be server or client"; exit 2;;
esac
