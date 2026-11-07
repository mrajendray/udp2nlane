#!/bin/bash
# loopback: per-client keys (v0.0.26). Server with a key file (ids 1 and 2); client 1 and client 2 with their own keys must pass 3,000 datagrams each,
# a client with the wrong key for its id and a client with an unknown id must pass none. usage: keys_test.sh BIN
BIN=$1; W=/tmp/u2nbench
printf '# id key name\n1 keyAAAA site-a\n2 keyBBBB site-b laptop\n' > $W/keys.txt
$BIN server -listen 127.0.0.1:18320 -forward 127.0.0.1:19200 -keys $W/keys.txt -stats 1s 2>$W/ky_srv.err & SP=$!
sleep 0.4
run() { # name keyid key port
  $BIN client -listen 127.0.0.1:$4 -connect 127.0.0.1:18320 -lanes 2 -psk "$3" -key-id $2 -stats 1s 2>$W/ky_$1.err & CP=$!
  sleep 0.8
  $W/blast sink 19200 3 > $W/ky_sink_$1.out & KP=$!
  sleep 0.2
  $W/blast blast $4 1000 2 1380 > /dev/null
  wait $KP; kill $CP 2>/dev/null; wait $CP 2>/dev/null
  grep -o 'received [0-9]*' $W/ky_sink_$1.out | grep -o '[0-9]*$'
}
a=$(run a 1 keyAAAA 18421); b=$(run b 2 keyBBBB 18422); w=$(run w 2 keyAAAA 18423); u=$(run u 9 keyAAAA 18424)
kill $SP 2>/dev/null; wait $SP 2>/dev/null
echo "client1=${a:-0} client2=${b:-0} wrongkey=${w:-0} unknownid=${u:-0}"
