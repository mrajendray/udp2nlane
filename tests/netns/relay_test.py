#!/usr/bin/env python3
"""loopback relay test: sites site_a and site_b each dial the relay (outbound only), route site_a:10 <-> site_b:10.
A datagram sent by the site_a 'WireGuard' to its local channel port arrives at the site_b 'WireGuard' in order, and back. usage: relay_test.py BIN"""
import os, socket, subprocess, sys, time, struct
BIN = sys.argv[1]; W = "/tmp/u2nbench"
pub = lambda n: open(W + "/%s.pub" % n).read().strip()
open(W + "/rtable.txt", "w").write("site site_a %s rate 400 intake 5\nsite site_b %s rate 300\nroute site_a:10 site_b:10\nroute site_a:11 site_b:12\n" % (pub("cli"), pub("cli2")))
SP = pub("srv")
P = []
def start(args, log):
    P.append(subprocess.Popen([BIN] + args, stderr=open(W + "/" + log, "w")))
try:
    start(["server", "-listen", "127.0.0.1:18330", "-forward", "127.0.0.1:19998", "-key-file", W + "/srv.key", "-peers", W + "/rtable.txt", "-stats", "1s"], "rl_srv.err"); time.sleep(0.5)
    start(["client", "-listen", "127.0.0.1:18431", "-listen-chan", "10:19311", "-listen-chan", "11:19313", "-connect", "127.0.0.1:18330", "-lanes", "2", "-key-file", W + "/cli.key", "-server-key", SP, "-stats", "1s"], "rl_a.err")
    start(["client", "-listen", "127.0.0.1:18432", "-listen-chan", "10:19312", "-listen-chan", "12:19314", "-connect", "127.0.0.1:18330", "-lanes", "2", "-key-file", W + "/cli2.key", "-server-key", SP, "-stats", "1s"], "rl_b.err")
    time.sleep(1.5)
    wa, wb = socket.socket(socket.AF_INET, socket.SOCK_DGRAM), socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    for s in (wa, wb): s.bind(("127.0.0.1", 0)); s.settimeout(1.0)
    # prime: each side's 'WireGuard' says hello on its channel port so the client knows where to deliver
    wb.sendto(b"prime-b", ("127.0.0.1", 19312)); wa.sendto(b"prime-a", ("127.0.0.1", 19311)); time.sleep(1.0)
    def drain(s):
        n = 0
        s.settimeout(0.3)
        try:
            while True: s.recv(2000); n += 1
        except socket.timeout: pass
        return n
    drain(wa); drain(wb)
    N = 3000
    for i in range(N):
        wa.sendto(struct.pack(">I", i) + b"x" * (1376 if i % 3 else 300), ("127.0.0.1", 19311))
        if i % 50 == 0: time.sleep(0.002)
    got = []; wb.settimeout(1.5)
    try:
        while len(got) < N: got.append(struct.unpack(">I", wb.recv(2000)[:4])[0])
    except socket.timeout: pass
    ooo = sum(1 for a, b in zip(got, got[1:]) if b < a)
    back = 0
    for i in range(200): wb.sendto(struct.pack(">I", i) + b"y" * 500, ("127.0.0.1", 19312))
    wa.settimeout(1.0)
    try:
        while True: wa.recv(2000); back += 1
    except socket.timeout: pass
    # a second route and an unrouted channel (11 <-> 12 is routed; 11 prime from the other side first)
    wc, wd = socket.socket(socket.AF_INET, socket.SOCK_DGRAM), socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    for s in (wc, wd): s.bind(("127.0.0.1", 0)); s.settimeout(1.0)
    wd.sendto(b"prime", ("127.0.0.1", 19314)); time.sleep(0.5)
    for i in range(100): wc.sendto(b"z" * 300, ("127.0.0.1", 19313))
    r2 = drain(wd)
    st = [l for l in open(W + "/rl_srv.err") if "relay_fwd=" in l][-1:]
    fwd = st[0].split("relay_fwd=")[1].split()[0] if st else "?"
    print("site_a->site_b %d/%d (out of order %d), site_b->site_a %d/200, route 11<->12 %d/100, relay_fwd %s" % (len(got), N, ooo, back, r2, fwd))
    ok = len(got) >= N * 0.995 and ooo == 0 and back >= 195 and r2 >= 95
    print("PASS" if ok else "FAIL")
finally:
    for p in P: p.terminate()
