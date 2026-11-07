#!/usr/bin/env python3
"""loopback: the -metrics endpoint. A client and a relay server with metrics on loopback, 2,000 datagrams through; scrape both and check the format
(each family has one HELP/TYPE, every sample line parses, histogram buckets are cumulative and end in +Inf == _count), the counters moved, the per-lane
labels carry lane index and local port, and the relay exposes the site's public address. usage: metrics_test.py BIN"""
import os, re, socket, subprocess, sys, time, urllib.request
BIN = sys.argv[1]; W = "/tmp/u2nbench"
pub = lambda n: open(W + "/%s.pub" % n).read().strip()
open(W + "/mtable.txt", "w").write("site c1 %s rate 400\nsite c2 %s\n" % (pub("cli"), pub("cli2")))
P = []
def start(args, log):
    P.append(subprocess.Popen([BIN] + args, stderr=open(W + "/" + log, "w")))
def scrape(port):
    return urllib.request.urlopen("http://127.0.0.1:%d/metrics" % port, timeout=3).read().decode()
def parse(txt):
    fam, samples, helps, types = {}, [], {}, {}
    for l in txt.splitlines():
        if l.startswith("# HELP "): n = l.split()[2]; helps[n] = helps.get(n, 0) + 1
        elif l.startswith("# TYPE "): n = l.split()[2]; types[n] = types.get(n, 0) + 1
        elif l and not l.startswith("#"):
            m = re.match(r'^([a-zA-Z_:][a-zA-Z0-9_:]*)(\{[^}]*\})? (-?[0-9.eE+-]+|NaN|\+Inf)$', l)
            assert m, "bad sample line: " + l
            samples.append((m.group(1), m.group(2) or "", float(m.group(3))))
    return helps, types, samples
ok = True
def check(c, msg):
    global ok
    if not c: ok = False; print("FAIL", msg)
try:
    start(["server", "-listen", "127.0.0.1:18340", "-forward", "127.0.0.1:19997", "-key-file", W + "/srv.key", "-peers", W + "/mtable.txt", "-metrics", "127.0.0.1:19101"], "mt_srv.err"); time.sleep(0.5)
    start(["client", "-listen", "127.0.0.1:18441", "-listen-chan", "10:19321", "-connect", "127.0.0.1:18340", "-lanes", "2", "-key-file", W + "/cli.key", "-server-key", pub("srv"), "-metrics", "127.0.0.1:19102"], "mt_cli.err")
    time.sleep(1.2)
    sink = socket.socket(socket.AF_INET, socket.SOCK_DGRAM); sink.bind(("127.0.0.1", 19997)); sink.settimeout(1)
    src = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
    for i in range(2000): src.sendto(b"x" * 1000, ("127.0.0.1", 18441)); time.sleep(0.0005)
    time.sleep(0.8)
    for port, name in ((19101, "server"), (19102, "client")):
        txt = scrape(port); helps, types, samples = parse(txt)
        check(all(v == 1 for v in helps.values()) and all(v == 1 for v in types.values()), name + ": one HELP/TYPE per family")
        names = {s[0] for s in samples}
        for fam in ("udp2nlane_delivered_total", "udp2nlane_lane_rtt_seconds", "udp2nlane_lane_retransmitted_bytes_total", "udp2nlane_hold_seconds_bucket", "udp2nlane_intake_sojourn_seconds_count", "udp2nlane_build_info"):
            check(fam in names, name + ": missing " + fam)
        lanes = [s for s in samples if s[0] == "udp2nlane_lane_up"]
        check(len(lanes) == 2 and all('lane="' in s[1] and re.search(r'port="[1-9][0-9]*"', s[1]) for s in lanes), name + ": lane labels with local port: %s" % [s[1] for s in lanes])
        # histogram: cumulative, +Inf == count
        for h in ("udp2nlane_hold_seconds", "udp2nlane_intake_sojourn_seconds"):
            b = [s for s in samples if s[0] == h + "_bucket"]; cnt = [s for s in samples if s[0] == h + "_count"]
            vals = [s[2] for s in b]
            check(vals == sorted(vals) and b and 'le="+Inf"' in b[-1][1] and b[-1][2] == cnt[0][2], name + ": histogram " + h)
    s_txt = scrape(19101); c_txt = scrape(19102)
    d = lambda t: sum(float(m) for m in re.findall(r'^udp2nlane_delivered_total\{[^}]*\} ([0-9.]+)', t, re.M))
    check(d(s_txt) >= 1900, "server delivered_total %s" % d(s_txt))
    check('udp2nlane_site_info{site="c1"' in s_txt and re.search(r'site="c1",addr="127\.0\.0\.1:[0-9]+"', s_txt), "relay site_info with the public address of c1")
    check('udp2nlane_site_info{site="c2",addr=""' in s_txt, "site c2 never connected -> empty addr")
    try: urllib.request.urlopen("http://127.0.0.1:19101/other", timeout=2); check(False, "404 expected")
    except urllib.error.HTTPError as e: check(e.code == 404, "404 for other paths")
    print("PASS" if ok else "FAIL"); print("server delivered %d, families %d, samples %d" % (d(s_txt), len(parse(s_txt)[0]), len(parse(s_txt)[2])))
finally:
    for p in P: p.terminate()
