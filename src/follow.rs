//! `-rate-follow 1` (0.1.3 item B4, default off): a session send rate that follows the measured line instead of the sum of the
//! lane caps. The cap loop calls [`Follow::step`] once per 10 ms tick with what it already computes; the session bucket becomes
//! `min(ceiling, cap sum, follow rate)`, so the follower can only lower the rate, never lift a lane above its cap.
//!
//! - Line estimate B: the max of the delivered rate (the sum over live lanes of each lane's LATEST cap-window rate) over the last
//!   10 x srtt_max, >= 1 s. Not the lanes' 8-window bests: under a queue the cap windows stretch to the srtt, so a stale best
//!   would hold B above a line that dropped for seconds. When a drain starts, B is reset to the current delivered rate (a queue
//!   means we send above the line, so the line is what is delivered now).
//! - Queue estimate Q: the median over live lanes of srtt - floor (the cap's own floor, so both agree on "empty").
//! - Rate = g x B. Cruise g = 0.97; one probe at g = 1.15 (finds more line) of max(srtt_max, 50 ms) every 8 probe lengths: the
//!   probe must fill at least one cap window (50 ms) or it cannot lift B, and B would ratchet down on a short-rtt path;
//!   Q above the target (4 ms) for 2 x srtt_max: drain at g = 0.90 until Q < target / 2, at most 8 x srtt_max: a drain that has not
//!   brought Q down by then is not draining our queue (a floor read too low, someone else's queue), so the follower cruises and
//!   holds its drains for 8 x srtt_max, which also frees the cap's delay cuts it suppressed.
//! - Loss-only mode of the cap (the queue is someone else's): g = 1.0, no drain, no probe.
//! - One cut per sample: a cap delay cut holds the follower's drain decisions for 2 x srtt_max (it sees the effect first);
//!   while the follower drains, the cap's delay cuts are suppressed by the caller (`draining()`). Loss cuts are never suppressed.
//!
//! The controller is a pure type, so its rules are unit-tested without a network.

/// the controller's phase (exported as udp2nlane_rate_follow_phase)
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Cruise = 0,
    Probe = 1,
    Drain = 2,
}

pub const G_CRUISE: f64 = 0.97;
pub const G_PROBE: f64 = 1.15;
pub const G_DRAIN: f64 = 0.90;
pub const Q_TARGET_MS: f64 = 4.0;
/// below this line estimate (kbit/s) the session counts as idle: no limit
pub const B_MIN_KBIT: f64 = 1000.0;
/// the smallest srtt the timings use (a loopback or LAN srtt of 0.1 ms would make every period one tick)
pub const SRTT_MIN_MS: f64 = 10.0;
/// the shortest probe: the cap's shortest window (lane_cap_loop judges every max(srtt, 50 ms)), so a probe shows in B
pub const PROBE_MIN_MS: f64 = 50.0;

/// one tick's input
#[derive(Clone, Copy, Debug)]
pub struct Input {
    pub now_ms: f64,
    /// the delivered rate of the live lanes, kbit/s: the sum of each lane's latest cap-window rate
    pub delivered_kbit: f64,
    /// the session queue estimate, ms (median over live lanes of srtt - floor)
    pub q_ms: f64,
    /// the largest srtt of the live lanes, ms
    pub srtt_max_ms: f64,
    /// the cap is in loss-only mode
    pub loss_only: bool,
    /// a cap DELAY cut fired in this tick
    pub cap_delay_cut: bool,
}

/// one tick's result
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Output {
    /// the rate limit, kbit/s; None = no limit (idle, nothing measured yet)
    pub rate_kbit: Option<f64>,
    pub phase: Phase,
    /// the line estimate in use, kbit/s
    pub line_kbit: f64,
    /// a drain began in this tick
    pub drain_started: bool,
    /// a probe began in this tick
    pub probe_started: bool,
}

pub struct Follow {
    phase: Phase,
    phase_t0: f64,
    last_probe: f64,
    q_above_since: Option<f64>,
    hold_until: f64,
    // max filter over two time slots of `slot_ms` each: B = max(cur, prev)
    slot_t0: f64,
    slot_cur: f64,
    slot_prev: f64,
}

impl Default for Follow {
    fn default() -> Self {
        Self::new()
    }
}

impl Follow {
    pub fn new() -> Follow {
        Follow {
            phase: Phase::Cruise,
            phase_t0: f64::NEG_INFINITY,
            last_probe: f64::NEG_INFINITY,
            q_above_since: None,
            hold_until: f64::NEG_INFINITY,
            slot_t0: f64::NEG_INFINITY,
            slot_cur: 0.0,
            slot_prev: 0.0,
        }
    }

    /// true while draining: the caller suppresses the cap's delay cuts in the next tick
    pub fn draining(&self) -> bool {
        self.phase == Phase::Drain
    }

    pub fn step(&mut self, i: Input) -> Output {
        let srtt = i.srtt_max_ms.max(SRTT_MIN_MS);
        // max filter: 10 x srtt (>= 1 s) in two slots of half that each, so B covers between one and two halves
        let slot = (10.0 * srtt).max(1000.0) / 2.0;
        if i.now_ms - self.slot_t0 >= slot {
            self.slot_prev = if i.now_ms - self.slot_t0 >= 2.0 * slot {
                0.0 // a gap of more than one slot: the old slot is stale
            } else {
                self.slot_cur
            };
            self.slot_cur = 0.0;
            self.slot_t0 = i.now_ms;
        }
        self.slot_cur = self.slot_cur.max(i.delivered_kbit);
        let mut b = self.slot_cur.max(self.slot_prev);
        let probe_len = srtt.max(PROBE_MIN_MS);
        let mut out = Output {
            rate_kbit: None,
            phase: self.phase,
            line_kbit: b,
            drain_started: false,
            probe_started: false,
        };
        if b < B_MIN_KBIT {
            self.enter(Phase::Cruise, i.now_ms);
            self.q_above_since = None;
            out.phase = self.phase;
            return out;
        }
        if i.loss_only {
            // the queue is not ours: follow the line at 1.0, no drain and no probe until the cap leaves loss-only mode
            self.enter(Phase::Cruise, i.now_ms);
            self.q_above_since = None;
            out.phase = self.phase;
            out.rate_kbit = Some(b);
            return out;
        }
        if i.cap_delay_cut {
            self.hold_until = i.now_ms + 2.0 * srtt;
            self.q_above_since = None;
            if self.phase == Phase::Drain {
                self.enter(Phase::Cruise, i.now_ms); // unreachable while the caller suppresses cap delay cuts during a drain; kept safe
            }
        }
        // queue above target for 2 x srtt: drain
        if i.q_ms > Q_TARGET_MS {
            if self.q_above_since.is_none() {
                self.q_above_since = Some(i.now_ms);
            }
        } else {
            self.q_above_since = None;
        }
        match self.phase {
            Phase::Drain => {
                if i.q_ms < Q_TARGET_MS / 2.0 {
                    self.enter(Phase::Cruise, i.now_ms);
                } else if i.now_ms - self.phase_t0 >= 8.0 * srtt {
                    // ineffective: give up, and let the cap judge the queue for a while
                    self.enter(Phase::Cruise, i.now_ms);
                    self.hold_until = i.now_ms + 8.0 * srtt;
                    self.q_above_since = None;
                }
            }
            Phase::Probe => {
                if i.now_ms - self.phase_t0 >= probe_len {
                    self.enter(Phase::Cruise, i.now_ms);
                }
            }
            Phase::Cruise => {}
        }
        if self.phase != Phase::Drain
            && i.now_ms >= self.hold_until
            && self
                .q_above_since
                .is_some_and(|t| i.now_ms - t >= 2.0 * srtt)
        {
            self.enter(Phase::Drain, i.now_ms);
            out.drain_started = true;
            // a queue: we send above the line, and the line is what is delivered now; drop the filter's older, higher samples
            self.slot_cur = i.delivered_kbit;
            self.slot_prev = 0.0;
            b = i.delivered_kbit;
            out.line_kbit = b;
        } else if self.phase == Phase::Cruise
            && i.q_ms <= Q_TARGET_MS
            && i.now_ms - self.last_probe >= 8.0 * probe_len
        {
            self.enter(Phase::Probe, i.now_ms);
            self.last_probe = i.now_ms;
            out.probe_started = true;
        }
        let g = match self.phase {
            Phase::Cruise => G_CRUISE,
            Phase::Probe => G_PROBE,
            Phase::Drain => G_DRAIN,
        };
        out.phase = self.phase;
        out.rate_kbit = Some(g * b);
        out
    }

    fn enter(&mut self, p: Phase, now: f64) {
        if self.phase != p {
            self.phase = p;
            self.phase_t0 = now;
        }
    }
}

/// the median of a non-empty slice (the session queue estimate); 0 for an empty one
pub fn median(v: &mut [f64]) -> f64 {
    if v.is_empty() {
        return 0.0;
    }
    v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let n = v.len();
    if n % 2 == 1 {
        v[n / 2]
    } else {
        (v[n / 2 - 1] + v[n / 2]) / 2.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inp(t: f64, b: f64, q: f64) -> Input {
        Input {
            now_ms: t,
            delivered_kbit: b,
            q_ms: q,
            srtt_max_ms: 20.0,
            loss_only: false,
            cap_delay_cut: false,
        }
    }

    /// run ticks of 10 ms from t0 for `ms`, return the outputs
    fn run(f: &mut Follow, t0: f64, ms: f64, b: f64, q: f64) -> Vec<Output> {
        let mut v = Vec::new();
        let mut t = t0;
        while t < t0 + ms {
            v.push(f.step(inp(t, b, q)));
            t += 10.0;
        }
        v
    }

    #[test]
    fn idle_means_no_limit_and_no_movement() {
        let mut f = Follow::new();
        for o in run(&mut f, 0.0, 2000.0, 0.0, 0.0) {
            assert_eq!(o.rate_kbit, None);
            assert_eq!(o.phase, Phase::Cruise);
            assert!(!o.probe_started && !o.drain_started);
        }
    }

    #[test]
    fn steady_line_cruises_at_097_with_short_probes() {
        let mut f = Follow::new();
        let v = run(&mut f, 0.0, 4000.0, 400_000.0, 1.0);
        let probes = v.iter().filter(|o| o.probe_started).count();
        // srtt 20 ms: probes last max(srtt, 50 ms) = 50 ms, one every 8 x 50 = 400 ms: about 10-11 in 4 s
        assert!((9..=11).contains(&probes), "{probes}");
        let in_probe = v.iter().filter(|o| o.phase == Phase::Probe).count();
        assert!(
            in_probe <= 5 * probes + 1,
            "probes last 50 ms: {in_probe} ticks"
        );
        for o in &v {
            let r = o.rate_kbit.unwrap();
            match o.phase {
                Phase::Cruise => assert!((r - 0.97 * 400_000.0).abs() < 1.0),
                Phase::Probe => assert!((r - 1.15 * 400_000.0).abs() < 1.0),
                Phase::Drain => panic!("no drain on a queue under target"),
            }
        }
    }

    #[test]
    fn standing_queue_drains_then_cruises() {
        let mut f = Follow::new();
        run(&mut f, 0.0, 1000.0, 400_000.0, 1.0);
        // a standing queue of 8 ms: after 2 x srtt (40 ms) a drain at 0.90
        let v = run(&mut f, 1000.0, 60.0, 400_000.0, 8.0);
        let first = v.iter().position(|o| o.drain_started).expect("drain");
        assert!(
            (4..=5).contains(&first),
            "drain after 2 x srtt: tick {first}"
        );
        assert!(v[first..].iter().all(|o| o.phase == Phase::Drain));
        assert!((v.last().unwrap().rate_kbit.unwrap() - 0.90 * 400_000.0).abs() < 1.0);
        // no probe while the queue is above target
        assert!(v.iter().all(|o| !o.probe_started));
        // queue between target/2 and target: stays in drain (within its 8 x srtt); below target/2: back to cruise
        assert!(run(&mut f, 1060.0, 80.0, 400_000.0, 3.0)
            .iter()
            .all(|o| o.phase == Phase::Drain));
        let v = run(&mut f, 1140.0, 20.0, 400_000.0, 1.0);
        assert_ne!(v[0].phase, Phase::Drain);
    }

    #[test]
    fn a_step_down_is_followed_within_the_filter_window_and_a_step_up_at_once() {
        let mut f = Follow::new();
        run(&mut f, 0.0, 2000.0, 400_000.0, 1.0);
        // the line halves: B keeps the old max for at most two slots (2 x 500 ms), then follows
        let v = run(&mut f, 2000.0, 1100.0, 200_000.0, 1.0);
        assert!(v[0].line_kbit > 399_000.0);
        assert!(
            (v.last().unwrap().line_kbit - 200_000.0).abs() < 1.0,
            "{:?}",
            v.last()
        );
        // more line: the max filter takes it in the same tick
        let o = f.step(inp(3100.0, 300_000.0, 1.0));
        assert!((o.line_kbit - 300_000.0).abs() < 1.0);
    }

    #[test]
    fn loss_only_follows_the_line_at_one_without_drain_or_probe() {
        let mut f = Follow::new();
        run(&mut f, 0.0, 1000.0, 400_000.0, 1.0);
        let mut t = 1000.0;
        for _ in 0..100 {
            let o = f.step(Input {
                loss_only: true,
                ..inp(t, 400_000.0, 30.0)
            });
            assert_eq!(o.rate_kbit, Some(400_000.0));
            assert_eq!(o.phase, Phase::Cruise);
            assert!(!o.drain_started && !o.probe_started);
            t += 10.0;
        }
    }

    #[test]
    fn at_most_one_cut_per_sample_with_the_cap() {
        // a model of the cap as lane_cap_loop judges it: one window per 50 ms (5 ticks), a delay cut when q > its threshold (5 ms)
        // in 3 consecutive windows, suppressed while the follower drains; one shared queue series with a standing queue and spikes
        let mut f = Follow::new();
        let thr = 5.0;
        let mut run_above = 0;
        let mut drain_prev = false;
        let (mut cap_cuts, mut drains) = (0, 0);
        for k in 0..3000 {
            let t = k as f64 * 10.0;
            let q = 1.0 + 6.0 * ((k / 37) % 3) as f64 + if k % 11 == 0 { 10.0 } else { 0.0 };
            let window = k % 5 == 0;
            if window {
                run_above = if q > thr { run_above + 1 } else { 0 };
            }
            let cap_cut = window && run_above >= 3 && !drain_prev;
            if cap_cut {
                run_above = 0;
                cap_cuts += 1;
            }
            let o = f.step(Input {
                cap_delay_cut: cap_cut,
                ..inp(t, 400_000.0, q)
            });
            if o.drain_started {
                drains += 1;
            }
            assert!(!(cap_cut && o.drain_started), "both cut on sample {k}");
            if cap_cut {
                assert!(
                    !drain_prev,
                    "the cap cut while the follower drained (sample {k})"
                );
            }
            drain_prev = f.draining();
        }
        assert!(
            cap_cuts > 0 && drains > 0,
            "both paths exercised: {cap_cuts} {drains}"
        );
    }

    #[test]
    fn a_cap_cut_holds_the_drain_for_two_srtt() {
        let mut f = Follow::new();
        run(&mut f, 0.0, 1000.0, 400_000.0, 1.0);
        f.step(Input {
            cap_delay_cut: true,
            ..inp(1000.0, 400_000.0, 8.0)
        });
        // queue above target from now on: no drain within 2 x srtt (40 ms) of the cut
        let v = run(&mut f, 1010.0, 30.0, 400_000.0, 8.0);
        assert!(v.iter().all(|o| !o.drain_started));
        let v = run(&mut f, 1040.0, 60.0, 400_000.0, 8.0);
        assert!(v.iter().any(|o| o.drain_started));
    }

    #[test]
    fn a_drain_that_does_not_lower_q_ends_after_8_srtt_and_holds() {
        let mut f = Follow::new();
        run(&mut f, 0.0, 1000.0, 400_000.0, 1.0);
        // a queue the drain cannot touch (6 ms, above target) for 2 s
        let v = run(&mut f, 1000.0, 2000.0, 400_000.0, 6.0);
        let starts: Vec<usize> = v
            .iter()
            .enumerate()
            .filter(|(_, o)| o.drain_started)
            .map(|(k, _)| k)
            .collect();
        assert!(!starts.is_empty());
        // each drain lasts at most 8 x srtt (16 ticks), then 8 x srtt of hold: the next starts no sooner than 32 ticks later
        for w in starts.windows(2) {
            assert!(w[1] - w[0] >= 32, "{starts:?}");
        }
        let drain_ticks = v.iter().filter(|o| o.phase == Phase::Drain).count();
        assert!(
            drain_ticks * 2 <= v.len(),
            "drain at most about half the time: {drain_ticks} of {}",
            v.len()
        );
    }

    /// the closed loop (thinker's review of B4): a line of L, demand without end, the rate through `step`, the delivered rate per
    /// tick min(rate, L) unless a queue stands (then L); the lane's cap window averages what was delivered over max(50 ms, srtt + q),
    /// as lane_cap_loop does, and the follower reads the latest window. Returns (t, B, q) per tick.
    const L0: f64 = 100_000.0; // kbit/s: well above B_MIN_KBIT, so B never reads as idle

    fn closed_loop(srtt: f64, b0: f64, drop_at: Option<f64>, secs: f64) -> Vec<(f64, f64, f64)> {
        let l0 = L0;
        let mut f = Follow::new();
        let (mut q, mut last_win, mut acc, mut n, mut wt0) = (0.0f64, b0 * l0, 0.0, 0.0, 0.0);
        let mut out = Vec::new();
        let mut t = 0.0;
        while t < secs * 1000.0 {
            let l = if drop_at.is_some_and(|d| t >= d) {
                l0 / 2.0
            } else {
                l0
            };
            let o = f.step(Input {
                now_ms: t,
                delivered_kbit: last_win,
                q_ms: q,
                srtt_max_ms: srtt,
                loss_only: false,
                cap_delay_cut: false,
            });
            let rate = o.rate_kbit.unwrap_or(2.0 * l0);
            let dl = if q > 0.0 || rate > l {
                q = (q + (rate - l) / l * 10.0).max(0.0);
                l
            } else {
                rate
            };
            acc += dl;
            n += 1.0;
            if t - wt0 >= 50.0f64.max(srtt + q) - 1e-9 {
                last_win = acc / n;
                acc = 0.0;
                n = 0.0;
                wt0 = t + 10.0;
            }
            out.push((t, o.line_kbit, q));
            t += 10.0;
        }
        out
    }

    #[test]
    fn closed_loop_b_finds_the_line_and_stays_there() {
        for srtt in [10.0, 20.0, 50.0] {
            for b0 in [0.5, 1.5] {
                let v = closed_loop(srtt, b0, None, 10.0);
                for &(t, b, _) in v.iter().filter(|x| x.0 >= 3000.0) {
                    assert!(
                        (0.95 * L0..=1.05 * L0).contains(&b),
                        "srtt {srtt} start {b0} L: B = {b} at {t} ms"
                    );
                }
                if b0 < 1.0 {
                    // starting below the line no queue builds beyond a probe's
                    let qmax = v.iter().map(|x| x.2).fold(0.0, f64::max);
                    assert!(qmax < 10.0, "srtt {srtt}: queue {qmax} ms");
                }
            }
            // the line halves at 4 s: B follows (the queue that builds meanwhile is the cap's to cut; see the design note)
            let v = closed_loop(srtt, 1.0, Some(4000.0), 10.0);
            for &(t, b, _) in v.iter().filter(|x| x.0 >= 7000.0) {
                assert!(
                    (0.475 * L0..=0.525 * L0).contains(&b),
                    "srtt {srtt} after the drop: B = {b} at {t} ms"
                );
            }
        }
    }

    #[test]
    fn median_of_lanes() {
        assert_eq!(median(&mut []), 0.0);
        assert_eq!(median(&mut [3.0]), 3.0);
        assert_eq!(median(&mut [9.0, 1.0, 5.0]), 5.0);
        assert_eq!(median(&mut [9.0, 1.0, 5.0, 3.0]), 4.0);
    }
}
