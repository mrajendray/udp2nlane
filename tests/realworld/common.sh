# shared helpers of the real-world scripts (sourced)
BIN=${BIN:-udp2nlane}
KEY_DIR=${KEY_DIR:-/etc/udp2nlane}
TRANSPORT=${TRANSPORT:-tcp}          # tcp | udp | ws | wss | auto
LANES=${LANES:-4}
LANE_PORT=${LANE_PORT:-8300}         # TCP lane port; udp = +1, ws = +2, wss = +143 (8443 by convention)
WG_PORT=${WG_PORT:-51820}            # the local WireGuard listen port (server side forward target)
LOCAL_PORT=${LOCAL_PORT:-3400}       # client: the local UDP port WireGuard uses as its endpoint
RATE_MBIT=${RATE_MBIT:-0}            # -rate-total; 0 = no bucket. Set it to the line's usable rate.
METRICS=${METRICS:-}                 # e.g. 127.0.0.1:9100
DRY_RUN=${DRY_RUN:-1}                # 1 = print the command only; DRY_RUN=0 runs it
run() { echo "+ $*"; [ "$DRY_RUN" = 0 ] && exec "$@"; return 0; }
need() { for v in "$@"; do [ -n "${!v:-}" ] || { echo "missing env $v (see --help)"; exit 2; }; done; }
lane_flags() { # $1 = server|client, $2 = host (client)
  local h=${2:-0.0.0.0}
  case "$TRANSPORT" in
    tcp)  [ $1 = server ] && echo "-listen $h:$LANE_PORT" || echo "-connect $h:$LANE_PORT";;
    udp)  [ $1 = server ] && echo "-listen $h:$LANE_PORT -listen-udp $h:$((LANE_PORT+1))" || echo "-connect-udp $h:$((LANE_PORT+1))";;
    ws)   [ $1 = server ] && echo "-listen $h:$LANE_PORT -listen-ws $h:$((LANE_PORT+2))" || echo "-connect-ws $h:$((LANE_PORT+2))";;
    wss)  [ $1 = server ] && echo "-listen $h:$LANE_PORT -listen-wss $h:$((LANE_PORT+143))" || echo "-connect-wss $h:$((LANE_PORT+143)) ${TLS_PIN:+-tls-pin $TLS_PIN}";;
    auto) [ $1 = server ] && echo "-listen $h:$LANE_PORT -listen-udp $h:$((LANE_PORT+1)) -listen-ws $h:$((LANE_PORT+2))" \
                          || echo "-transport auto -connect-udp $h:$((LANE_PORT+1)) -connect $h:$LANE_PORT -connect-ws $h:$((LANE_PORT+2))";;
    *) echo "unknown TRANSPORT $TRANSPORT" >&2; exit 2;;
  esac; }
common_flags() { echo "-stats 10s ${METRICS:+-metrics $METRICS} $( [ "$RATE_MBIT" != 0 ] && echo "-rate-total $RATE_MBIT")"; }
