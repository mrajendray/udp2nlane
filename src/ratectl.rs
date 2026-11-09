//! `-rate-law 4`: the adaptive total rate as a controller with states (CRUISE, PROBE, EMERGENCY), driven every 100 ms by four signals:
//! G goodput (sum of bytes_acked), L retransmitted share, D queueing delay (lane RTT minus its minimum), B bucket binding share.
//! Loss and delay are always judged against the line's own floor (L_base = the lowest 1 s loss share of the last 30 s, D_base likewise),
//! never against an absolute target alone: a line with a constant 0.3-0.5% floor is not read as "bad".
//!
//! CRUISE   R slews (<= 1.5% per tick) towards 0.95 x C, C = the estimated usable rate. No multiplicative cuts below the ceiling.
//! PROBE    every 3-5 s (jittered, only if the bucket binds): R x amp for 300 ms, then x 0.93 for 100 ms. Pass (loss below max(3 x target,
//!          2 x L_base + 0.6 x target) and delay rise < 0.6 x delay-target): C = G_probe (cruise at 0.95 x C) and the next probe comes after 0.5 s with a larger amp
//!          (the climb after a capacity increase takes seconds, not minutes). Fail: C = the goodput before the probe; the interval doubles up to 16 s.
//! CEILING  two consecutive 300 ms windows with L > L_base + 3 x target and goodputs within 10%: C = 0.95 x their mean goodput (probe after 5 s).
//! EMERGENCY L > L_base + 10 x target for ~500 ms, or delay rise > delay-target for 200 ms: R = 0.85 x measured goodput, C = goodput; probing frozen 1 s.
use std::collections::VecDeque;

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum RState {
    Cruise,
    Probe1,
    Probe2,
    Emergency,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Sig {
    pub sent: f64,    // bytes sent in the tick (all lanes, incl. retransmissions)
    pub retx: f64,    // bytes retransmitted in the tick
    pub g_kbit: f64,  // goodput of the tick, kbit/s
    pub d_ms: f64,    // mean over lanes of (rtt - the lane's minimum rtt), ms
    pub binding: f64, // share of the tick the bucket held senders back (0..1)
}

pub struct RateCtl {
    min: f64,
    max: f64,
    pub r: f64, // kbit/s, the bucket rate
    pub c: f64, // kbit/s, the usable-rate estimate
    pub state: RState,
    target: f64,  // -loss-target (%)
    dtarget: f64, // -delay-target (ms)
    t_ms: u64,
    next_probe: u64,
    interval: u64,
    amp: f64,
    streak: u32,
    frozen_until: u64,
    ticks: VecDeque<Sig>,
    d: f64,
    sec_sent: f64,
    sec_retx: f64,
    sec_d: f64,
    sec_n: u32,
    hist: VecDeque<f64>,
    dhist: VecDeque<f64>,
    above: u32,
    dhigh: u32,
    win_hi: u32,
    p_r0: f64,
    p_t0: u64,
    p_base_g: f64,
    p_pass: bool,
    last_ok: f64, // goodput of the last probe that passed in the current climb (0 = no climb)
    p_g: f64,
    seed: u64,
    pub l_base: f64,
    pub d_base: f64,
    pub events: u64,
}

fn mean(it: impl Iterator<Item = f64>) -> f64 {
    let (mut s, mut n) = (0.0, 0.0);
    for x in it {
        s += x;
        n += 1.0;
    }
    if n == 0.0 {
        0.0
    } else {
        s / n
    }
}

impl RateCtl {
    /// min / max / start in Mbit/s
    pub fn new(min: u64, max: u64, start: u64, loss_target: f64, delay_target: f64) -> RateCtl {
        let s = (start.clamp(min, max) * 1000) as f64;
        RateCtl {
            min: (min * 1000) as f64,
            max: (max * 1000) as f64,
            r: s,
            c: if s >= (max * 1000) as f64 {
                s
            } else {
                s / 0.95
            },
            state: RState::Cruise,
            target: loss_target,
            dtarget: delay_target,
            t_ms: 0,
            next_probe: 3000,
            interval: 4000,
            amp: 1.07,
            streak: 0,
            frozen_until: 0,
            ticks: VecDeque::new(),
            d: 0.0,
            sec_sent: 0.0,
            sec_retx: 0.0,
            sec_d: 0.0,
            sec_n: 0,
            hist: VecDeque::new(),
            dhist: VecDeque::new(),
            above: 0,
            dhigh: 0,
            win_hi: 0,
            p_r0: s,
            p_t0: 0,
            p_base_g: 0.0,
            p_pass: false,
            last_ok: 0.0,
            p_g: 0.0,
            seed: 0x9E3779B97F4A7C15,
            l_base: 0.0,
            d_base: 0.0,
            events: 0,
        }
    }

    fn jitter(&mut self, base: u64) -> u64 {
        self.seed ^= self.seed << 13;
        self.seed ^= self.seed >> 7;
        self.seed ^= self.seed << 17;
        base * 3 / 4 + self.seed % (base / 2 + 1) // base +- 25%
    }

    fn win_share(&self, n: usize) -> f64 {
        let (mut s, mut r) = (0.0, 0.0);
        for t in self.ticks.iter().rev().take(n) {
            s += t.sent;
            r += t.retx;
        }
        if s > 0.0 {
            r / s * 100.0
        } else {
            0.0
        }
    }

    fn g_mean(&self, n: usize) -> f64 {
        mean(self.ticks.iter().rev().take(n).map(|t| t.g_kbit))
    }

    /// one 100 ms tick; returns the bucket rate in kbit/s
    pub fn step(&mut self, now_ms: u64, s: Sig) -> f64 {
        self.ticks.push_back(s);
        if self.ticks.len() > 40 {
            self.ticks.pop_front();
        }
        self.d = 0.7 * self.d + 0.3 * s.d_ms;
        self.sec_sent += s.sent;
        self.sec_retx += s.retx;
        self.sec_d += s.d_ms;
        self.sec_n += 1;
        if self.sec_n >= 10 {
            if self.sec_sent > 0.0 {
                self.hist.push_back(self.sec_retx / self.sec_sent * 100.0);
                if self.hist.len() > 30 {
                    self.hist.pop_front();
                }
            }
            self.dhist.push_back(self.sec_d / 10.0);
            if self.dhist.len() > 30 {
                self.dhist.pop_front();
            }
            self.sec_sent = 0.0;
            self.sec_retx = 0.0;
            self.sec_d = 0.0;
            self.sec_n = 0;
        }
        self.l_base = self.hist.iter().cloned().fold(f64::INFINITY, f64::min);
        if !self.l_base.is_finite() {
            self.l_base = 0.0;
        }
        self.d_base = self.dhist.iter().cloned().fold(f64::INFINITY, f64::min);
        if !self.d_base.is_finite() {
            self.d_base = self.d;
        }
        let _g3 = self.g_mean(3);
        let w3 = self.win_share(3);
        let w10 = self.win_share(10);
        let g5 = self.g_mean(5);
        let d_rise = (self.d - self.d_base).max(0.0);

        // emergency: a real overload (hard loss or a standing queue), judged against the floor
        if self.state != RState::Emergency && now_ms > 3000 {
            // lumpy retransmissions (one loss event = a burst of resent bytes) make 100-300 ms shares meaningless: judge an overload on a 1 s window
            self.above = if w10 > self.l_base + 10.0 * self.target {
                self.above + 1
            } else {
                0
            };
            self.dhigh = if d_rise > self.dtarget {
                self.dhigh + 1
            } else {
                0
            };
            if (self.above >= 2 || self.dhigh >= 2) && g5 > 0.0 {
                self.r = (0.85 * g5).clamp(self.min, self.max);
                self.c = g5.clamp(self.min, self.max);
                self.state = RState::Emergency;
                self.t_ms = now_ms;
                self.frozen_until = now_ms + 1000;
                self.above = 0;
                self.dhigh = 0;
                self.win_hi = 0;
                self.streak = 0;
                self.last_ok = 0.0;
                self.amp = 1.07;
                self.events += 1;
                return self.r;
            }
        }
        match self.state {
            RState::Emergency => {
                if now_ms >= self.frozen_until {
                    self.state = RState::Cruise;
                    self.next_probe = now_ms + 500;
                }
            }
            RState::Cruise => {
                // ceiling: two consecutive 300 ms windows with loss above the floor and similar goodput
                if w3 > self.l_base + 3.0 * self.target {
                    self.win_hi += 1;
                } else {
                    self.win_hi = 0;
                }
                if self.win_hi >= 6 {
                    let g_new = self.g_mean(3);
                    let g_old = mean(self.ticks.iter().rev().skip(3).take(3).map(|t| t.g_kbit));
                    if g_old > 0.0 && (g_new - g_old).abs() / g_old <= 0.10 {
                        self.c = (0.95 * (g_new + g_old) / 2.0).clamp(self.min, self.max);
                        self.next_probe = now_ms + 5000;
                        self.events += 1;
                    }
                    self.win_hi = 0;
                }
                let target = if self.c >= self.max {
                    self.max
                } else {
                    (0.95 * self.c).clamp(self.min, self.max)
                };
                let step = self.r * 0.015;
                if self.r < target {
                    self.r = (self.r + step).min(target);
                } else if self.r > target {
                    self.r = (self.r - step).max(target);
                }
                let bind = mean(self.ticks.iter().rev().take(10).map(|t| t.binding));
                if now_ms >= self.next_probe
                    && now_ms >= self.frozen_until
                    && bind > 0.5
                    && (self.streak > 0 || self.r >= 0.97 * target)
                {
                    // a climb continues from the last proven level (not from the slewed R); a first probe from R
                    let base = if self.streak > 0 && self.last_ok > 0.0 {
                        self.last_ok
                    } else {
                        self.r
                    };
                    let amp = self.amp.min(self.max / base); // never probe above MAX
                    if amp >= 1.02 {
                        self.p_r0 = base;
                        self.p_t0 = now_ms;
                        self.p_base_g = self.g_mean(10);
                        self.r = base * amp;
                        self.state = RState::Probe1;
                    } else {
                        self.amp = 1.07;
                        self.streak = 0;
                        let iv = self.interval;
                        self.next_probe = now_ms + self.jitter(iv);
                    }
                }
            }
            RState::Probe1 => {
                // a standing queue shows at once: end the probe early instead of letting it fill the queue for 300 ms
                if s.d_ms - self.d_base > 0.6 * self.dtarget && now_ms > self.p_t0 {
                    self.p_g = self.g_mean(1);
                    self.p_pass = false;
                    self.r = (self.p_r0 * 0.93).max(self.min);
                    self.state = RState::Probe2;
                } else if now_ms >= self.p_t0 + 300 {
                    let l = self.win_share(3);
                    self.p_g = self.g_mean(3);
                    self.p_pass = l
                        < (3.0 * self.target).max(2.0 * self.l_base + 0.6 * self.target)
                        && d_rise < 0.6 * self.dtarget;
                    self.r = (self.p_r0 * 0.93).max(self.min);
                    self.state = RState::Probe2;
                }
            }
            RState::Probe2 => {
                if now_ms >= self.p_t0 + 400 {
                    if self.p_pass {
                        self.c = self.c.max(self.p_g.min(self.max)).max(self.min);
                        self.last_ok = self.p_g;
                        self.streak += 1;
                        self.amp = (self.amp * 1.35).min(1.25);
                        self.interval = 4000;
                        self.next_probe = now_ms + 500;
                    } else {
                        // the probe was not proven; what was proven stays: the last passing level of a climb, else the cruise it started from (c unchanged)
                        if self.streak > 0 && self.last_ok > 0.0 {
                            self.c = self.last_ok.clamp(self.min, self.c.max(self.min));
                        }
                        self.last_ok = 0.0;
                        self.streak = 0;
                        self.amp = 1.07;
                        self.interval = (self.interval * 2).min(6000);
                        let iv = self.interval;
                        self.next_probe = now_ms + self.jitter(iv);
                    }
                    self.state = RState::Cruise;
                }
            }
        }
        self.r = self.r.clamp(self.min, self.max);
        self.r
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A line model: capacity K(t) kbit/s, a constant loss floor (%), optional bursty loss, and either a policer (excess is dropped) or a
    /// queue (excess builds a standing queue of up to `qcap_ms`, then drops).
    struct Line {
        cap: Box<dyn Fn(u64) -> f64>,
        floor: f64,
        burst: bool,
        queue: bool,
        q_kbit: f64,
        qcap_ms: f64,
    }

    impl Line {
        fn tick(&mut self, now: u64, r: f64) -> Sig {
            let k = (self.cap)(now);
            let mut loss = self.floor;
            let mut d_ms = 0.0;
            if self.queue {
                self.q_kbit = (self.q_kbit + (r - k) * 0.1).max(0.0);
                let qcap = k * self.qcap_ms / 1000.0;
                if self.q_kbit > qcap {
                    loss += (self.q_kbit - qcap) / (r * 0.1) * 100.0;
                    self.q_kbit = qcap;
                }
                d_ms = self.q_kbit / k * 1000.0;
            } else if r > k {
                loss += (r - k) / r * 100.0;
            }
            if self.burst && (now % 2000) < 200 {
                loss += 2.0;
            }
            let loss = loss.min(100.0);
            let sent = r * 100.0 / 8.0; // bytes in 100 ms (kbit/s * 0.1 s * 1000 / 8)
            Sig {
                sent,
                retx: sent * loss / 100.0,
                g_kbit: r.min(k) * (1.0 - loss / 100.0),
                d_ms,
                binding: 1.0,
            }
        }
    }

    fn run(
        mut line: Line,
        secs: u64,
        start: u64,
        max: u64,
        target: f64,
    ) -> Vec<(u64, f64, f64, f64)> {
        let mut c = RateCtl::new(250, max, start, target, 5.0);
        let mut out = Vec::new();
        let mut r = c.r;
        for i in 0..secs * 10 {
            let now = i * 100;
            let sig = line.tick(now, r);
            let d = sig.d_ms;
            r = c.step(now + 100, sig);
            out.push((now, r / 1000.0, (line.cap)(now) / 1000.0, d));
        }
        out
    }

    #[allow(dead_code)]
    fn dump(v: &[(u64, f64, f64, f64)], from_s: u64, to_s: u64, every: usize) {
        let l: Vec<String> = v
            .iter()
            .filter(|x| x.0 >= from_s * 1000 && x.0 < to_s * 1000)
            .step_by(every)
            .map(|x| format!("{}:{:.0}", x.0 / 100, x.1))
            .collect();
        eprintln!("{}", l.join(" "));
    }

    fn avg(v: &[(u64, f64, f64, f64)], from_s: u64, to_s: u64) -> f64 {
        let w: Vec<f64> = v
            .iter()
            .filter(|x| x.0 >= from_s * 1000 && x.0 < to_s * 1000)
            .map(|x| x.1)
            .collect();
        w.iter().sum::<f64>() / w.len() as f64
    }

    /// the 10th and 90th percentile of R: the 300 ms probe bursts (+7%) and drains (-7%) are by design and not part of the oscillation
    fn spread(v: &[(u64, f64, f64, f64)], from_s: u64, to_s: u64) -> (f64, f64) {
        let mut w: Vec<f64> = v
            .iter()
            .filter(|x| x.0 >= from_s * 1000 && x.0 < to_s * 1000)
            .map(|x| x.1)
            .collect();
        w.sort_by(|a, b| a.partial_cmp(b).unwrap());
        (w[w.len() / 10], w[w.len() * 9 / 10])
    }

    #[test]
    fn constant_loss_floor_holds_the_rate() {
        // 480 Mbit policer with a 0.3% loss floor on every lane; MAX 520: the old law read the floor as "bad" and kept cutting
        for floor in [0.0, 0.3, 0.5] {
            let line = Line {
                cap: Box::new(|_| 480_000.0),
                floor,
                burst: false,
                queue: false,
                q_kbit: 0.0,
                qcap_ms: 60.0,
            };
            let v = run(line, 90, 520, 520, 0.5);
            if floor == 0.0 {
                dump(&v, 0, 40, 5);
            }
            let a = avg(&v, 30, 90);
            let (lo, hi) = spread(&v, 30, 90);
            eprintln!("floor {floor}%: avg {a:.0} lo {lo:.0} hi {hi:.0}");
            assert!(
                (0.90 * 480.0..=0.97 * 480.0 + 5.0).contains(&a),
                "floor {floor}: average {a}"
            );
            assert!(
                lo >= a * 0.93 && hi <= a * 1.07,
                "floor {floor}: oscillation {lo}..{hi} around {a}"
            );
        }
    }

    #[test]
    fn a_drop_is_tracked_and_the_recovery_is_fast() {
        let line = Line {
            cap: Box::new(|t| {
                if (12_000..24_000).contains(&t) {
                    300_000.0
                } else {
                    480_000.0
                }
            }),
            floor: 0.2,
            burst: false,
            queue: false,
            q_kbit: 0.0,
            qcap_ms: 60.0,
        };
        let v = run(line, 60, 520, 520, 0.5);
        dump(&v, 20, 60, 5);
        let t_drop = v
            .iter()
            .find(|x| x.0 >= 12_000 && x.1 <= 300.0 * 1.0)
            .map(|x| x.0)
            .unwrap();
        let t_rec = v
            .iter()
            .find(|x| x.0 >= 24_000 && x.1 >= 0.9 * 480.0)
            .map(|x| x.0)
            .unwrap();
        eprintln!(
            "drop tracked after {} ms, 90% recovery after {} ms; avg 36..60 s {:.0}",
            t_drop - 12_000,
            t_rec - 24_000,
            avg(&v, 36, 60)
        );
        assert!(
            t_drop - 12_000 < 2_000,
            "drop tracked in {} ms",
            t_drop - 12_000
        );
        assert!(t_rec - 24_000 < 10_000, "recovery in {} ms", t_rec - 24_000);
        let a = avg(&v, 12, 24);
        assert!(
            (0.85 * 300.0..=300.0 * 1.02).contains(&a),
            "low phase average {a}"
        );
    }

    #[test]
    fn a_queue_type_bottleneck_keeps_the_delay_excess_small() {
        let line = Line {
            cap: Box::new(|t| {
                if (12_000..24_000).contains(&t) {
                    300_000.0
                } else {
                    480_000.0
                }
            }),
            floor: 0.1,
            burst: false,
            queue: true,
            q_kbit: 0.0,
            qcap_ms: 60.0,
        };
        let v = run(line, 60, 520, 520, 0.5);
        dump(&v, 10, 60, 5);
        let worst = v
            .iter()
            .filter(|x| x.0 >= 30_000)
            .map(|x| x.3)
            .fold(0.0, f64::max);
        let a = avg(&v, 36, 60);
        eprintln!("queue case: worst delay after t=30 s {worst:.1} ms, avg 36..60 s {a:.0}");
        assert!(worst < 10.0, "delay excess {worst}");
        assert!(a >= 0.85 * 480.0, "average {a}");
    }

    #[test]
    fn bursty_loss_does_not_collapse_the_rate() {
        let line = Line {
            cap: Box::new(|_| 480_000.0),
            floor: 0.1,
            burst: true,
            queue: false,
            q_kbit: 0.0,
            qcap_ms: 60.0,
        };
        let v = run(line, 90, 520, 520, 0.5);
        let a = avg(&v, 30, 90);
        let (lo, _) = spread(&v, 30, 90);
        eprintln!("bursty loss: avg {a:.0}, lowest {lo:.0}");
        assert!(a >= 0.88 * 480.0, "average {a}");
        assert!(lo >= 0.7 * 480.0, "lowest {lo}");
    }
}
