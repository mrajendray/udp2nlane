#!/bin/bash
# creates the test identities in /tmp/u2nbench (relay/server key, two site keys, a stranger) and keys.env with the flag sets the test scripts use:
# $SK = server flags (own key + the peers file listing site c1 and c2), $CK = client flags of site c1 (own key + the server's public key)
BIN=$(readlink -f "$1"); W=/tmp/u2nbench; mkdir -p $W
for n in srv cli cli2 cli3 other; do
  [ -s $W/$n.key ] || { ( umask 077; $BIN genkey > $W/$n.key ); }
  $BIN pubkey < $W/$n.key > $W/$n.pub
done
printf 'site c1 %s\nsite c2 %s\n' "$(cat $W/cli.pub)" "$(cat $W/cli2.pub)" > $W/peers.txt
cat > $W/keys.env <<ENV
SK="-key-file $W/srv.key -peers $W/peers.txt"
CK="-key-file $W/cli.key -server-key $(cat $W/srv.pub)"
ENV
