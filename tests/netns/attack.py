#!/usr/bin/env python3
"""UDP lane attacker (security tests of 0.0.52). usage: attack.py MODE RATE_PPS SECS   (run inside a namespace with its own address, server at 198.18.0.2:18390)
MODE hello: HELLO datagrams (random, >= 40 bytes) | auth: AUTH-sized datagrams with a random cookie | data: DATA-sized datagrams with a random token and a random (wrong) tag | mix: all three.
Prints what was sent and how many replies (CHAL / RESET) came back."""
import os, random, select, socket, struct, sys, time
mode, rate, secs = sys.argv[1], int(sys.argv[2]), float(sys.argv[3])
if mode == "none":     # the baseline: no attack, the same window
    time.sleep(secs); print("attack none: nothing sent"); sys.exit(0)
dst = ("198.18.0.2", 18390)
s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
s.bind(("198.18.8.2", 0)); s.setblocking(False)
def pkt(m):
    if m == "hello": return b"\x01" + (1).to_bytes(2, "little") + os.urandom(37)  # type, wire version 1 (ulane.rs WIRE_VERSION), padding: a HELLO that gets the cookie path, not the refusal
    if m == "auth": return b"\x03" + os.urandom(16 + 32 + 122)
    return b"\x05" + os.urandom(8) + struct.pack("<I", random.getrandbits(32)) + b"\x00" + os.urandom(8) + os.urandom(60)   # type, random token, pn, flags, tag, payload
modes = ["hello", "auth", "data"] if mode == "mix" else [mode]
t0 = time.perf_counter(); sent = 0; got = 0; tick = 0.01
per = max(1, int(rate * tick))
while True:
    now = time.perf_counter()
    if now - t0 >= secs: break
    target = int((now - t0) * rate)
    n = min(target - sent, per * 4)
    for _ in range(max(n, 0)):
        try: s.sendto(pkt(random.choice(modes)), dst)
        except (BlockingIOError, OSError): break
        sent += 1
    r, _, _ = select.select([s], [], [], 0)
    while r:
        try: s.recv(2048); got += 1
        except (BlockingIOError, OSError): break
        r, _, _ = select.select([s], [], [], 0)
    time.sleep(0.0005)
print("attack %s: sent %d datagrams in %.1f s (%.0f pps), replies received %d" % (mode, sent, secs, sent / secs, got))
