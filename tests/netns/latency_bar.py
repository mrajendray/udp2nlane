#!/usr/bin/env python3
"""Latency bar: the tier of one measured cell. Spec: docs/handbook/limits.md, section "The latency bar".

  import: tier(B, loss_pct, p50, p95, kind="loaded", W=None, drift=None, W95=None) -> (verdict, text)
  CLI:    latency_bar.py B LOSS_PCT P50 P95 [loaded|idle|standing] [W] [DRIFT_MS] [W95] [LOST] [MBIT] [PLAIN_MBIT]   ("-" for a missing value)
          latency_bar.py --selftest

Inputs: B = idle full-size ping of the raw line, no tunnel (median of 50 probes at 10 per second right before the run);
LOSS_PCT = raw line loss during the run in the loaded direction, from a full-size ping stream at 10 per second (150 or more
probes per 15 s cell); LOST = the number of probes lost (the loss allowance needs at least 3; missing = percentage alone); P50 / P95 = the tunnel's full-size ping under the load; W / W95 = plain WireGuard's
loaded p50 / p95 under the same load (control arm), when one exists; DRIFT_MS = last minute minus first (standing tier).
Verdicts: T1 (line-level), T2 (transparent), T3 (tolerable), DEGRADED, or VOID when the line lost more than 2 %."""
import sys

NAMES = (("T1", "line-level"), ("T2", "transparent"), ("T3", "tolerable"))


def allowance(loss_pct, lost=None):
    """loss allowance A in ms: 0 up to 0.1 %, 5 up to 1 %, 10 up to 2 %; None above 2 % (the run is void).
    Fewer than 3 lost probes is noise (one lost probe of 96 reads 1.04 %): no allowance."""
    if loss_pct is not None and loss_pct <= 2.0 and lost is not None and lost < 3:
        return 0.0
    if loss_pct is None or loss_pct <= 0.1:
        return 0.0
    if loss_pct <= 1.0:
        return 5.0
    if loss_pct <= 2.0:
        return 10.0
    return None


def tier(B, loss_pct, p50, p95, kind="loaded", W=None, drift=None, W95=None, lost=None, mbit=None, plain_mbit=None):
    """v2.1: the reference R is plain WireGuard's loaded p50 of the same run (W) when there is a plain arm, else the raw idle B.
    With a plain arm the loss allowance is not added (plain already paid the line's loss); without one it is (v2 rule).
    Tail: p95 <= R95 + offset + 10 (R95 = W95; without it the tier's p50 bar + 10). Above 2 % raw loss the run is void."""
    A = allowance(loss_pct, lost)
    if A is None:
        return "VOID", "B %.1f L %.2f %% > 2 %%: the run is void (line loss), repeat it" % (B, loss_pct)
    plain = kind != "idle" and W is not None
    note = ""
    if plain and mbit is not None and plain_mbit is not None and plain_mbit < 0.5 * mbit:
        # a plain arm with less than half the lane's goodput is no latency reference (at 1 % loss plain crawls at a few
        # Mbit with a low ping): fall back to the raw baseline with the loss allowance
        plain = False
        note = " | plain arm not comparable (goodput %.0f vs %.0f Mbit)" % (plain_mbit, mbit)
    if kind == "idle":
        offs, R, src, A = (1, 2, 3), B, "raw", 0.0
    elif plain:
        offs, R, src, A = (5, 10, 15), W, "plain", 0.0
    else:
        offs, R, src = (5, 10, 15), B, "raw"
    bars = [R + o + A for o in offs]
    got = "DEGRADED"
    for (name, _), bar, o in zip(NAMES, bars, offs):
        tail_bar = (W95 + o + 10) if (plain and W95 is not None) else bar + 10
        if p50 <= bar and (p95 is None or p95 <= tail_bar):
            got = name
            break
    if kind == "standing" and got != "DEGRADED" and drift is not None and drift > 2.0:
        got = "DEGRADED"                                       # standing queue: the last minute within 2 ms of the first
    label = dict(NAMES).get(got, got.lower())
    txt = "%s | R %.1f (%s) B %.1f L %.2f %% A %g | p50 %.1f p95 %s | bars %s | distance to raw %+.1f" % (
        label, R, src, B, loss_pct or 0.0, A, p50, "%.1f" % p95 if p95 is not None else "-",
        " ".join("%s<=%.1f" % (n, x) for (n, _), x in zip(NAMES, bars)), p50 - B) + note
    return got, txt


medal = tier   # the lab scripts call it medal()


def selftest():
    cases = [  # (args, expected)
        ((20, 0.0, 24.0, 30.0), "T1"), ((20, 0.0, 29.0, 35.0), "T2"), ((20, 0.0, 34.0, 44.0), "T3"),
        ((20, 0.0, 36.0, 40.0), "DEGRADED"), ((20, 0.5, 29.0, 35.0), "T1"), ((20, 3.0, 22.0, 25.0), "VOID"),
        ((20, 0.0, 26.0, 44.0), "T3"),                          # p50 fits T1 but the tail only holds at T3
        ((20, 0.0, 26.0, 50.0), "DEGRADED"),                    # the tail misses every bar
        ((20, 0.0, 21.5, None, "idle"), "T2"),
        ((20, 0.0, 21.5, 40.0, "idle"), "DEGRADED"),            # the idle tier judges the tail too (bar + 10)
        ((28, 1.0, 40.0, 50.0, "loaded", 20.0, None, 25.0, 4, 400, 100), "T2"),  # plain 100 of 400 Mbit: not comparable, R = B, A 5
        ((28, 0.0, 40.0, 50.0, "loaded", 36.0, None, 44.0, None, 400, 300), "T1"),  # plain 300 of 400: comparable, R = 36
        ((20, 0.0, 26.0, 30.0, "standing", None, 3.0), "DEGRADED"),
        ((20, 0.0, 44.0, 60.0, "loaded", 40.0, None, 55.0), "T1"),   # plain at 40: R=40, T1 bar 45, tail 55+5+10
        ((20, 0.0, 44.0, 71.0, "loaded", 40.0, None, 55.0), "T2"),   # tail misses T1 (70) but holds T2 (75)
        ((20, 0.0, 56.0, 60.0, "loaded", 40.0, None, 55.0), "DEGRADED"),  # p50 above plain+15
        ((20, 1.5, 24.0, 30.0, "loaded", 20.0), "T1"),               # plain arm: allowance not added
        ((20, 1.5, 38.0, 44.0, "loaded"), "T2"),                     # no plain arm: allowance added, bars 35/40/45
    ]
    bad = 0
    # the loss allowance counts lost probes: one lost probe of 96 (1.04 %) is noise, three are not
    for loss, lost, want_a in ((1.04, 1, 0.0), (1.04, 3, 10.0), (1.04, None, 10.0), (0.5, 2, 0.0), (2.5, 1, None)):
        if allowance(loss, lost) != want_a:
            bad += 1
            print("FAIL allowance", loss, lost, "->", allowance(loss, lost), "want", want_a)
    for args, want in cases:
        got, txt = tier(*args)
        if got != want:
            bad += 1
            print("FAIL", args, "->", got, "want", want, "|", txt)
    total = len(cases) + 5
    print("selftest: %d/%d ok" % (total - bad, total))
    return bad == 0


if __name__ == "__main__":
    a = sys.argv[1:]
    if a == ["--selftest"]:
        sys.exit(0 if selftest() else 1)
    if len(a) < 4:
        print(__doc__)
        sys.exit(2)
    f = lambda i: float(a[i]) if len(a) > i and a[i] != "-" else None
    lost = int(float(a[8])) if len(a) > 8 and a[8] != "-" else None
    v, t = tier(f(0), f(1), f(2), f(3), a[4] if len(a) > 4 else "loaded", f(5), f(6), f(7), lost, f(9), f(10))
    print(v, "|", t)
