#!/bin/bash
# Makes a test script that speaks plain "-listen / -connect" run its lanes over WSS (TLS in the tool) without a source hook.
# usage (used by faults.sh when FAULT_TRANSPORT=wss):  wss-wrap.sh REALBIN server|client ARGS...
#   server: "-listen H:P" stays (idle raw listener) and "-listen-wss H:P+1000" + a fixed lab certificate (-tls-cert/-tls-key) are added
#   client: "-connect H:P" becomes "-connect-wss H:P+1000 -tls-pin <pin of the same certificate>"
# The certificate is generated once in /tmp/u2nbench (self-signed, lab only, key file never leaves /tmp).
REAL=$1; shift; MODE=$1; shift
W=/tmp/u2nbench; C=$W/wss-lab.crt; K=$W/wss-lab.key
if [ ! -s $C ]; then ( umask 077; flock 9; [ -s $C ] || { openssl req -x509 -newkey ec -pkeyopt ec_paramgen_curve:prime256v1 -nodes -keyout $K.tmp -out $C.tmp -subj /CN=localhost -days 90 2>/dev/null && mv $K.tmp $K && mv $C.tmp $C; } ) 9>$W/wss-lab.lock; fi
PIN=$(openssl x509 -in $C -outform der | sha256sum | cut -d' ' -f1)
bump() { local h=${1%:*} p=${1##*:}; echo "$h:$((p+1000))"; }
out=(); extra=()
while [ $# -gt 0 ]; do
  case "$1" in
    -listen) if [ "$MODE" = server ]; then out+=("$1" "$2"); extra+=(-listen-wss "$(bump "$2")" -tls-cert $C -tls-key $K); else out+=("$1" "$2"); fi; shift 2;;
    -connect) if [ "$MODE" = client ]; then extra+=(-connect-wss "$(bump "$2")" -tls-pin $PIN); else out+=("$1" "$2"); fi; shift 2;;
    *) out+=("$1"); shift;;
  esac
done
exec $REAL $MODE "${out[@]}" "${extra[@]}"
