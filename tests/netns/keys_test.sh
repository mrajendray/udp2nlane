#!/bin/bash
# loopback: identities (v0.0.27). Server with a peers file (sites c1 and c2): both sites with their own keys pass 2,000 datagrams; a client whose public key is not
# listed passes none; a client given the wrong server public key refuses to connect (passes none). usage: keys_test.sh BIN
BIN=$1; W=/tmp/u2nbench; . $W/keys.env
$BIN server -listen 127.0.0.1:18320 -forward 127.0.0.1:19200 $SK -stats 1s 2>$W/ky_srv.err & SP=$!
sleep 0.4
run() { # name keyfile serverpub port
  $BIN client -listen 127.0.0.1:$4 -connect 127.0.0.1:18320 -lanes 2 -key-file $W/$2.key -server-key "$3" -stats 1s 2>$W/ky_$1.err & CP=$!
  sleep 0.8
  $W/blast sink 19200 3 > $W/ky_sink_$1.out & KP=$!
  sleep 0.2
  $W/blast blast $4 1000 2 1380 > /dev/null
  wait $KP; kill $CP 2>/dev/null; wait $CP 2>/dev/null
  grep -o 'received [0-9]*' $W/ky_sink_$1.out | grep -o '[0-9]*$'
}
SP1=$(cat $W/srv.pub)
a=$(run a cli "$SP1" 18421); b=$(run b cli2 "$SP1" 18422); w=$(run w cli3 "$SP1" 18423); u=$(run u cli "$(cat $W/other.pub)" 18424)
kill $SP 2>/dev/null; wait $SP 2>/dev/null
echo "site1=${a:-0} site2=${b:-0} unknownkey=${w:-0} wrongserverkey=${u:-0}"
