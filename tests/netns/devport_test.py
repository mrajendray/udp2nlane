#!/usr/bin/env python3
"""loopback: device ports and dynamic channels (relay). Site c1 dials the relay (outbound only) with -device-forward to a fake WireGuard (an echo server);
away devices send to the relay's public UDP port. Checks: replies reach the right device, two devices = two source ports at the site (distinct channels),
a device that roams (new source port) works at once and gets a new channel, IPv6 works on the same dual-stack port, a flood of new sources is limited
(channels bounded, rate_drop counted) and a legitimate device keeps working. usage: devport_test.py BIN"""
import re, socket, subprocess, sys, threading, time, urllib.request
BIN = sys.argv[1]; W = "/tmp/u2nbench"
pub = lambda n: open(W + "/%s.pub" % n).read().strip()
open(W + "/dtable.txt", "w").write("site c1 %s rate 400\ndevice-port 15001 c1\n" % pub("cli"))
P = []; ok = True; seen_src = set()
def check(c, msg):
    global ok
    if not c: ok = False; print("FAIL", msg)
def start(args, log): P.append(subprocess.Popen([BIN] + args, stderr=open(W + "/" + log, "w")))
def metric(name, port=19104):
    t = urllib.request.urlopen("http://127.0.0.1:%d/metrics" % port, timeout=3).read().decode()
    return sum(float(v) for v in re.findall(r"^%s(?:\{[^}]*\})? ([0-9.e+-]+)$" % name, t, re.M))
echo = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); echo.bind(("127.0.0.1", 19900))
def echo_loop():
    while True:
        try: d, a = echo.recvfrom(2000)
        except OSError: return
        seen_src.add(a[1]); echo.sendto(b"echo:" + d, a)
threading.Thread(target=echo_loop, daemon=True).start()
def device(fam=socket.AF_INET):
    s = socket.socket(fam, socket.SOCK_DGRAM); s.bind(("::1" if fam == socket.AF_INET6 else "127.0.0.1", 0)); s.settimeout(1.0); return s
def talk(s, name, n=30, fam=socket.AF_INET):
    dst = ("::1", 15001) if fam == socket.AF_INET6 else ("127.0.0.1", 15001)
    got = 0
    for i in range(n): s.sendto(("%s-%d" % (name, i)).encode() + b"x" * 400, dst)
    try:
        while got < n:
            d, _ = s.recvfrom(2000)
            if d.startswith(b"echo:" + name.encode() + b"-"): got += 1
            else: check(False, "reply for another device reached " + name + ": " + d[:20].decode())
    except socket.timeout: pass
    return got
try:
    start(["server", "-listen", "127.0.0.1:18350", "-forward", "127.0.0.1:19995", "-key-file", W + "/srv.key", "-peers", W + "/dtable.txt", "-metrics", "127.0.0.1:19104"], "dp_srv.err"); time.sleep(0.6)
    start(["client", "-listen", "127.0.0.1:18451", "-connect", "127.0.0.1:18350", "-lanes", "2", "-key-file", W + "/cli.key", "-server-key", pub("srv"), "-device-forward", "127.0.0.1:19900"], "dp_cli.err"); time.sleep(1.5)
    d1, d2 = device(), device()
    g1, g2 = talk(d1, "d1"), talk(d2, "d2")
    check(g1 >= 29 and g2 >= 29, "two devices: %d %d of 30" % (g1, g2))
    check(len(seen_src) == 2, "two devices = two source ports at the site's WireGuard, got %s" % seen_src)
    d1b = device(); g = talk(d1b, "d1")   # roam: the same 'device' from a new source port
    check(g >= 29, "roamed device: %d of 30" % g)
    check(len(seen_src) == 3, "a roam = a new channel = a new local source port, got %d" % len(seen_src))
    check(metric("udp2nlane_device_port_channels_new_total") == 3, "channels_new == 3, got %s" % metric("udp2nlane_device_port_channels_new_total"))
    try:
        d6 = device(socket.AF_INET6); g6 = talk(d6, "d6", 20, socket.AF_INET6)
        check(g6 >= 19, "IPv6 device on the dual-stack port: %d of 20" % g6)
    except OSError as e: print("(no IPv6 loopback, skipped:", e, ")")
    # flood: 300 new sources at once
    flood = []
    for i in range(300):
        s = device(); s.sendto(b"flood" + b"x" * 100, ("127.0.0.1", 15001)); flood.append(s)
    time.sleep(0.5)
    new = metric("udp2nlane_device_port_channels_new_total"); drop = metric("udp2nlane_device_port_rate_drop_total")
    check(new <= 3 + 1 + 45 and drop >= 200, "flood limited: channels_new %d, rate_drop %d" % (new, drop))
    g2 = talk(d2, "d2"); check(g2 >= 29, "legitimate device after the flood: %d of 30" % g2)
    chans = metric("udp2nlane_device_channels"); check(chans <= 192, "channels in use %d" % chans)
    check(metric("udp2nlane_device_port_rx_packets_total") > 100 and metric("udp2nlane_device_port_tx_packets_total") >= 100, "port counters move")
    print("PASS" if ok else "FAIL", "| channels in use %d, new %d, rate_drop %d, source ports at the site %d" % (chans, new, drop, len(seen_src)))
finally:
    for p in P: p.terminate()
