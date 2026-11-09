#!/usr/bin/env python3
"""Loopback traffic helper for the integration tests.

  udp_pump.py sink PORT SECONDS          print "received N in_order M" after SECONDS of silence or end
  udp_pump.py send PORT COUNT [SIZE] [PPS]   send COUNT numbered datagrams to 127.0.0.1:PORT
"""
import socket, struct, sys, time

def sink(port, secs):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    s.bind(("127.0.0.1", port)); s.settimeout(0.5)
    n = in_order = 0; last = -1; end = time.time() + secs
    while time.time() < end:
        try:
            d, _ = s.recvfrom(65535)
        except socket.timeout:
            continue
        seq = struct.unpack("!I", d[:4])[0]
        n += 1
        if seq == last + 1:
            in_order += 1
        last = seq
    print(f"received {n} in_order {in_order}")

def send(port, count, size=1200, pps=20000):
    s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    pad = b"x" * max(0, size - 4); gap = 1.0 / pps; t = time.time()
    for i in range(count):
        s.sendto(struct.pack("!I", i) + pad, ("127.0.0.1", port))
        t += gap
        d = t - time.time()
        if d > 0:
            time.sleep(d)

if __name__ == "__main__":
    if len(sys.argv) < 4 or sys.argv[1] not in ("sink", "send"):
        print(__doc__); sys.exit(2)
    if sys.argv[1] == "sink":
        sink(int(sys.argv[2]), float(sys.argv[3]))
    else:
        send(int(sys.argv[2]), int(sys.argv[3]), *[int(x) for x in sys.argv[4:6]])
