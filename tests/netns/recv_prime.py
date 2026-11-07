#!/usr/bin/env python3
"""the 'far WireGuard' for relay tests: binds a UDP port, primes the client's channel port every 0.5 s (so the client knows where to deliver) and prints
the datagrams received per second. usage: recv_prime.py CHAN_PORT SECS"""
import socket, sys, time
chan, secs = int(sys.argv[1]), float(sys.argv[2])
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); s.bind(("127.0.0.1", 0)); s.settimeout(0.05)
t0 = time.time(); last_prime = 0; counts = {}
while time.time() - t0 < secs:
    if time.time() - last_prime > 0.5:
        s.sendto(b"prime", ("127.0.0.1", chan)); last_prime = time.time()
    try:
        d, _ = s.recvfrom(4000)
        if d != b"prime": counts[int(time.time() - t0)] = counts.get(int(time.time() - t0), 0) + 1
    except socket.timeout: pass
print(" ".join(str(counts.get(i, 0)) for i in range(int(secs))))
