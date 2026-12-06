#!/usr/bin/env python3
"""Scrape a running udp2nlane -metrics endpoint and check the 0.1.2-obs families (A1 cap, A2 health, A3 intake, D11, D12).
usage: metrics_check.py client|server HOST:PORT   exit 0 = all checks pass; prints the failures, else one summary line"""
import re, sys, urllib.request

role, addr = sys.argv[1], sys.argv[2]
text = urllib.request.urlopen(f"http://{addr}/metrics", timeout=5).read().decode()
types = dict(re.findall(r"^# TYPE (\S+) (\S+)$", text, re.M))
samples = {}
for m in re.finditer(r"^([a-z_0-9]+)(\{[^}]*\})? (\S+)$", text, re.M):
    samples.setdefault(m.group(1), []).append((m.group(2) or "", float(m.group(3))))

NEW = {  # family: type (both sides)
    "udp2nlane_lane_cap_lane_cuts_total": "counter", "udp2nlane_lane_cap_lane_restores_total": "counter",
    "udp2nlane_lane_cap_delay_muted": "gauge", "udp2nlane_cap_loss_only": "gauge",
    "udp2nlane_lane_cap_floor_hits_total": "counter", "udp2nlane_lane_cap_at_floor": "gauge",
    "udp2nlane_lane_cap_wander_seconds": "gauge",
    "udp2nlane_lane_remote_info": "gauge", "udp2nlane_lane_remote_port": "gauge",
    "udp2nlane_lane_state": "gauge", "udp2nlane_socket_drops_total": "counter",
    "udp2nlane_worker_busy_seconds_total": "counter", "udp2nlane_workers": "gauge", "udp2nlane_workers_auto": "gauge",
    "udp2nlane_process_cpu_seconds_total": "counter", "udp2nlane_intake_queue_peak_bytes": "gauge",
    "udp2nlane_intake_queue_peak_bytes_total_max": "gauge", "udp2nlane_intake_sojourn_max_seconds": "gauge",
    "udp2nlane_vdso_clock_fast": "gauge",
}
CLIENT_ONLY = {"udp2nlane_transport_level": "gauge", "udp2nlane_transport_best_level": "gauge",
               "udp2nlane_transport_fallbacks_total": "counter", "udp2nlane_transport_probes_total": "counter",
               "udp2nlane_transport_next_probe_seconds": "gauge"}
fails = []
want = dict(NEW, **CLIENT_ONLY) if role == "client" else NEW
for f, t in want.items():
    if types.get(f) != t:
        fails.append(f"{f}: TYPE {types.get(f)} (want {t})")
    elif f not in samples and f not in CLIENT_ONLY:
        fails.append(f"{f}: no sample")
states = [v for _, v in samples.get("udp2nlane_lane_state", [])]
if role == "client" and (len(states) != 4 or any(v != 2 for v in states)):
    fails.append(f"lane_state {states} (want four lanes at 2)")
drops = samples.get("udp2nlane_socket_drops_total", [])
if any(v != 0 for _, v in drops):
    fails.append(f"socket_drops {drops}")
if role == "client" and not any('socket="lane"' in l for l, _ in drops):
    fails.append("socket_drops: no lane socket found")
if role == "server" and not any('socket="listen"' in l for l, _ in drops):
    fails.append("socket_drops: no listen socket found")
busy = sum(v for _, v in samples.get("udp2nlane_worker_busy_seconds_total", []))
if busy <= 0:
    fails.append("worker busy did not rise")
if len(samples.get("udp2nlane_lane_remote_info", [])) != (4 if role == "client" else 4):
    fails.append(f"remote_info samples {samples.get('udp2nlane_lane_remote_info')}")
n_series = sum(len(v) for v in samples.values())
for f in fails:
    print("  " + f)
print(f"{len(want)} new families present, lane_state={states}, drops={[v for _, v in drops]}, busy={busy:.3f}s, {n_series} series in all")
sys.exit(1 if fails else 0)
