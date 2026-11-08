#!/bin/bash
# The five fault tests, one PASS/FAIL line each; exit status 0 only if all pass. Run on every tag:  tests/netns/faults.sh /path/to/udp2ntcp-rs-X.Y.Z
# needs sudo (netns), gcc (the traffic generator tests/netns/blast.c) and the scripts of this directory (copied to /tmp/u2nbench).
BIN=$(readlink -f "$1"); [ -x "$BIN" ] || { echo "usage: faults.sh BIN"; exit 2; }
HERE=$(cd "$(dirname "$0")" && pwd); W=/tmp/u2nbench; mkdir -p $W
if [ "$FAULT_TRANSPORT" = udp ]; then
  # UDP lanes (step 2: no repair, so tests that expect lossless recovery are NOT expected to pass): the plain -listen / -connect flags speak UDP when U2N_TEST_UDP is set
  printf '#!/bin/sh\nU2N_TEST_UDP=1 exec %s "$@"\n' "$BIN" > $W/ws-wrap.sh; chmod +x $W/ws-wrap.sh; WRAP=$W/ws-wrap.sh
fi
if [ "$FAULT_TRANSPORT" = ws ]; then
  # all nine tests over WebSocket lanes: the plain -listen / -connect flags of the scripts speak ws when U2N_TEST_WS is set (sudo drops env, so a wrapper sets it)
  printf '#!/bin/sh\nU2N_TEST_WS=1 exec %s "$@"\n' "$BIN" > $W/ws-wrap.sh; chmod +x $W/ws-wrap.sh; WRAP=$W/ws-wrap.sh
fi
if [ "$FAULT_TRANSPORT" = wss ]; then
  # all nine tests over wss lanes (TLS in the tool): wss-wrap.sh turns -listen / -connect into -listen-wss / -connect-wss (port + 1000) with a lab certificate and its pin
  export PORT_OFF=1000
  printf '#!/bin/sh\nexec /tmp/u2nbench/wss-wrap.sh %s "$@"\n' "$BIN" > $W/ws-wrap.sh; chmod +x $W/ws-wrap.sh; WRAP=$W/ws-wrap.sh
fi
cp -f $HERE/*.sh $HERE/*.py $W/ 2>/dev/null; chmod +x $W/*.sh
$HERE/keys_setup.sh $BIN || { echo "FAIL key setup"; exit 2; }
[ -x $W/blast ] || gcc -O2 -o $W/blast $HERE/blast.c || { echo "FAIL build blast"; exit 2; }
[ -x $W/ns_up.sh ] || { echo "FAIL missing ns_up.sh (netns bring-up) in $W"; exit 2; }
[ -n "$WRAP" ] && BIN=$WRAP && echo "(all tests over $FAULT_TRANSPORT lanes)"
fail=0
chk() { # name ok detail
  if [ "$2" = 1 ]; then echo "PASS $1: $3"; else echo "FAIL $1: $3"; fail=1; fi; }
n() { grep -o "$1[ =]*[0-9]*" | head -1 | grep -o '[0-9]*$'; }

o=$($W/kill_test.sh $BIN "" 2>&1); r=$(echo "$o" | grep -o 'received [0-9]*' | head -1 | grep -o '[0-9]*'); s=$(echo "$o" | grep -o 'skipped=[0-9]*' | head -1 | grep -o '[0-9]*')
chk "1 hard lane kill" $([ "${r:-0}" = 120000 ] && [ "${s:-1}" = 0 ] && echo 1 || echo 0) "received ${r:-?}/120000 skipped ${s:-?}"

timeout 150 $W/ns_blackhole.sh $BIN > $W/bh.out 2>&1; r=$(grep -o 'RESULT: received [0-9]*' $W/bh.out | grep -o '[0-9]*$')
chk "2 black hole of one lane" $([ "${r:-0}" -ge 517400 ] && echo 1 || echo 0) "received ${r:-?}/520000 (>= 99.5%)"

o=$(XF="" timeout 90 $W/restart_only.sh $BIN 2>&1); r=$(echo "$o" | grep -o 'sink: received [0-9]*' | grep -o '[0-9]*$')
if [ "$FAULT_TRANSPORT" = udp ]; then
  chk "3 server restart under load" $([ "${r:-0}" -ge 66500 ] && echo 1 || echo 0) "received ${r:-?}/70016 (>= 95%: UDP lanes have no repair, the restart downtime is lost)"
else
  chk "3 server restart under load" $([ "${r:-0}" -ge 68900 ] && echo 1 || echo 0) "received ${r:-?}/70016 (>= 98%)"
fi

o=$(timeout 90 $W/client_restart.sh $BIN 2>&1); r=$(echo "$o" | grep -o 'sink: received [0-9]*' | grep -o '[0-9]*$')
chk "4 client restart under load" $([ "${r:-0}" -ge 66500 ] && echo 1 || echo 0) "received ${r:-?}/70013 (>= 95%: 0.5 s of downtime is lost by design)"

o=$(timeout 90 $W/epoch_test.sh $BIN 2>&1 | sed -n 2,3p); r=$(echo "$o" | grep -o 'received [0-9]*' | head -1 | grep -o '[0-9]*'); s=$(echo "$o" | grep -o 'skipped=[0-9]*' | head -1 | grep -o '[0-9]*')
chk "5 sequence wrap" $([ "${r:-0}" = 30016 ] && [ "${s:-1}" = 0 ] && echo 1 || echo 0) "received ${r:-?}/30016 skipped ${s:-?}"
o=$(timeout 60 $W/keys_test.sh $BIN 2>&1 | tail -1); a=$(echo "$o" | grep -o 'site1=[0-9]*' | grep -o '[0-9]*$'); b=$(echo "$o" | grep -o 'site2=[0-9]*' | grep -o '[0-9]*$'); w=$(echo "$o" | grep -o 'unknownkey=[0-9]*' | grep -o '[0-9]*$'); u=$(echo "$o" | grep -o 'wrongserverkey=[0-9]*' | grep -o '[0-9]*$')
chk "6 identities" $([ "${a:-0}" -ge 1900 ] && [ "${b:-0}" -ge 1900 ] && [ "${w:-1}" = 0 ] && [ "${u:-1}" = 0 ] && echo 1 || echo 0) "site1 ${a:-?}, site2 ${b:-?}, unknown public key ${w:-?}, wrong server key ${u:-?} (of ~2000 each; the last two must be 0)"
o=$(timeout 60 python3 $W/relay_test.py $BIN 2>&1 | tail -2 | tr '\n' ' ')
chk "7 relay static routes" $(echo "$o" | grep -q PASS && echo 1 || echo 0) "$(echo "$o" | cut -c1-110)"
o=$(timeout 60 python3 $W/metrics_test.py $BIN 2>&1 | tail -2 | tr '\n' ' ')
chk "8 metrics endpoint" $(echo "$o" | grep -q PASS && echo 1 || echo 0) "$(echo "$o" | cut -c1-110)"
o=$(timeout 90 python3 $W/devport_test.py $BIN 2>&1 | tail -3 | tr '\n' ' ')
chk "9 device ports and roaming" $(echo "$o" | grep -q '^PASS\|PASS |' && echo 1 || echo 0) "$(echo "$o" | cut -c1-120)"
exit $fail
