#!/usr/bin/env python3
"""Latency bar: the tier of one measured cell. Spec: docs/handbook/limits.md, section "The latency bar".

  import: tier(B, loss_pct, p50, p95, kind="loaded", W=None, drift=None, W95=None) -> (verdict, text)
  CLI:    latency_bar.py B LOSS_PCT P50 P95 [loaded|idle|standing] [W] [DRIFT_MS] [W95]     ("-" for a missing value)
          latency_bar.py --selftest

Inputs: B = idle full-size ping of the raw line, no tunnel (median of 20 right before the run); LOSS_PCT = raw line loss
during the run in the loaded direction; P50 / P95 = the tunnel's full-size ping under the load; W / W95 = plain WireGuard's
loaded p50 / p95 under the same load (control arm), when one exists; DRIFT_MS = last minute minus first (standing tier).
Verdicts: T1 (line-level), T2 (transparent), T3 (tolerable), DEGRADED, or VOID when the line lost more than 2 %."""
import sys

NAMES = (("T1", "line-level"), ("T2", "transparent"), ("T3", "tolerable"))


def allowance(loss_pct):
    """loss allowance A in ms: 0 up to 0.1 %, 5 up to 1 %, 10 up to 2 %; None above 2 % (the run is void)"""
    if loss_pct is None or loss_pct <= 0.1:
        return 0.0
    if loss_pct <= 1.0:
        return 5.0
    if loss_pct <= 2.0:
        return 10.0
    return None


def tier(B, loss_pct, p50, p95, kind="loaded", W=None, drift=None, W95=None):
    A = allowance(loss_pct)
    if A is None:
        return "VOID", "B %.1f L %.2f %% > 2 %%: the run is void (line loss), repeat it" % (B, loss_pct)
    if kind == "idle":
        bars = [B + 1, B + 2, B + 3]
    else:
        bars = [B + 5 + A, B + 10 + A, B + 15 + A]
    got = "DEGRADED"
    for (name, _), bar in zip(NAMES, bars):
        tail_ok = p95 is None or p95 <= bar + 10              # the tail: p95 within 10 ms of the p50 bar reached
        direct = p50 <= bar and tail_ok
        # line-limited: plain WireGuard itself is above the bar; the lane passes if within 5 ms of it, and its p95 within
        # 10 ms of plain WireGuard's own p95 of the same round (no W95: the tail is not judged)
        escape = W is not None and W > bar and p50 <= W + 5 and (p95 is None or W95 is None or p95 <= W95 + 10)
        if direct or escape:
            got = name
            break
    if kind == "standing" and got != "DEGRADED" and drift is not None and drift > 2.0:
        got = "DEGRADED"                                       # standing queue: the last minute within 2 ms of the first
    label = dict(NAMES).get(got, got.lower())
    txt = "%s | B %.1f L %.2f %% A %g | p50 %.1f p95 %s | bars %s%s" % (
        label, B, loss_pct or 0.0, A, p50, "%.1f" % p95 if p95 is not None else "-",
        " ".join("%s<=%.1f" % (n, b) for (n, _), b in zip(NAMES, bars)), (" | W %.1f" % W) if W is not None else "")
    return got, txt


medal = tier   # the lab scripts call it medal()


def selftest():
    cases = [  # (args, expected)
        ((20, 0.0, 24.0, 30.0), "T1"), ((20, 0.0, 29.0, 35.0), "T2"), ((20, 0.0, 34.0, 44.0), "T3"),
        ((20, 0.0, 36.0, 40.0), "DEGRADED"), ((20, 0.5, 29.0, 35.0), "T1"), ((20, 3.0, 22.0, 25.0), "VOID"),
        ((20, 0.0, 26.0, 44.0), "T3"),                          # p50 fits T1 but the tail only holds at T3
        ((20, 0.0, 26.0, 50.0), "DEGRADED"),                    # the tail misses every bar
        ((20, 0.0, 21.5, None, "idle"), "T2"),
        ((20, 0.0, 26.0, 30.0, "standing", None, 3.0), "DEGRADED"),
        ((20, 0.0, 44.0, 60.0, "loaded", 40.0, None, 55.0), "T1"),   # line-limited: plain WireGuard at 40 ms
        ((20, 0.0, 44.0, 70.0, "loaded", 40.0, None, 55.0), "DEGRADED"),  # same, lane tail too far above plain's own p95
    ]
    bad = 0
    for args, want in cases:
        got, txt = tier(*args)
        if got != want:
            bad += 1
            print("FAIL", args, "->", got, "want", want, "|", txt)
    print("selftest: %d/%d ok" % (len(cases) - bad, len(cases)))
    return bad == 0


if __name__ == "__main__":
    a = sys.argv[1:]
    if a == ["--selftest"]:
        sys.exit(0 if selftest() else 1)
    if len(a) < 4:
        print(__doc__)
        sys.exit(2)
    f = lambda i: float(a[i]) if len(a) > i and a[i] != "-" else None
    v, t = tier(f(0), f(1), f(2), f(3), a[4] if len(a) > 4 else "loaded", f(5), f(6), f(7))
    print(v, "|", t)
