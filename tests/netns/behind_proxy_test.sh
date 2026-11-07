#!/bin/bash
# -behind-proxy through a real TLS-terminating reverse proxy (caddy) on loopback. usage: behind_proxy_test.sh BIN
# A: client -connect-wss straight to the tool's wss listener (rules on). B: client and server with -behind-proxy 1, caddy terminates TLS (the lab certificate) and forwards /u2n to the tool's ws listener.
# 20,000 packets/s of 1380 bytes for 6 s; prints received, delay percentiles and the CPU of the tool processes + caddy. Run under timeout (bash, not zsh).
ulimit -u 2000
. /tmp/u2nbench/keys.env
BIN=$1; W=/tmp/u2nbench; CADDY=${CADDY:-/tmp/caddy-dl/caddy}; LK=${U2N_LABKEYS:-$W/labkeys}
cp -f $LK/srv.key.tls.crt $LK/srv.key.tls.key $W/ 2>/dev/null
SKL="-key-file $W/srv.key -peers $W/peers.txt"
PIN=$(openssl x509 -in $W/srv.key.tls.crt -outform der | sha256sum | cut -c1-64)
cpu() { awk '{print $14+$15}' /proc/$1/stat 2>/dev/null || echo 0; }
run() { # name serverflags clientflags target proxy
  local name=$1 SF=$2 CF=$3 TGT=$4 PX=$5 PP=""
  $BIN server -listen 127.0.0.1:18320 -listen-ws 127.0.0.1:18380 -listen-wss 127.0.0.1:18383 -forward 127.0.0.1:19200 $SKL $SF 2>$W/bp_srv.err & SP=$!
  if [ "$PX" = 1 ]; then
    printf '{\n admin off\n auto_https off\n}\nhttps://:18490 {\n tls %s/srv.key.tls.crt %s/srv.key.tls.key\n reverse_proxy 127.0.0.1:18380\n}\n' $W $W > $W/Caddyfile2
    $CADDY run --config $W/Caddyfile2 --adapter caddyfile 2>$W/bp_caddy.err & PP=$!
  fi
  sleep 1.5
  $BIN client -listen 127.0.0.1:18420 -connect-wss $TGT -tls-pin $PIN -lanes 4 $CK -stats 1s $CF 2>$W/bp_cli.err & CP=$!
  sleep 1
  $W/blast sink 19200 8 > $W/bp_sink.out & KP=$!
  sleep 0.3
  c0=$(cpu $CP); s0=$(cpu $SP); p0=$([ -n "$PP" ] && cpu $PP || echo 0)
  $W/blast blast 18420 20000 6 1380 > /dev/null
  c1=$(cpu $CP); s1=$(cpu $SP); p1=$([ -n "$PP" ] && cpu $PP || echo 0)
  wait $KP
  echo "$name: $(cut -c1-175 $W/bp_sink.out) | CPU ticks client $((c1-c0)) server $((s1-s0)) caddy $((p1-p0))"
  kill $SP $CP $PP 2>/dev/null; wait 2>/dev/null; sleep 1
}
run "A direct wss, rules on      " "" "" 127.0.0.1:18383 0
run "B caddy TLS, -behind-proxy  " "-behind-proxy 1" "-behind-proxy 1" 127.0.0.1:18490 1
run "C caddy TLS, rules on       " "" "" 127.0.0.1:18490 1
