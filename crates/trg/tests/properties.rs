use trg::{
    Actuator, Cap, Claim, Focus, Governor, Join, Log, Meter, Observation, Outcome, Quantity,
    retention_for_elapsed,
};

struct Rng(u64);

impl Rng {
    fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn f64_range(&mut self, lo: f64, hi: f64) -> f64 {
        let frac = (self.next_u64() >> 11) as f64 / ((1u64 << 53) as f64);
        lo + (hi - lo) * frac
    }

    fn usize_range(&mut self, hi: usize) -> usize {
        if hi == 0 {
            0
        } else {
            (self.next_u64() as usize) % hi
        }
    }

    fn weird_f64(&mut self) -> f64 {
        match self.usize_range(12) {
            0 => f64::NAN,
            1 => f64::INFINITY,
            2 => f64::NEG_INFINITY,
            3 => 0.0,
            4 => -1.0,
            5 => -5.0,
            6 => 1e12,
            _ => self.f64_range(-2.0, 20.0),
        }
    }
}

#[test]
fn randomized_worlds_stay_finite_non_negative_and_respect_caps() {
    let mut rng = Rng::new(0x5EED_CAFE_1234_5678);
    let resources = ["cpu", "memory", "io", "power"];

    for _trial in 0..300 {
        let n_act = 1 + rng.usize_range(4);
        let mut actuators = Vec::with_capacity(n_act);
        for i in 0..n_act {
            let mut a = Actuator::new(
                format!("a{i}"),
                resources[rng.usize_range(resources.len())],
                rng.f64_range(0.0, 8.0),
                rng.f64_range(0.0, 4.0),
            );
            if rng.usize_range(2) == 0 {
                a = a.stores(
                    rng.f64_range(0.0, 2.0),
                    rng.f64_range(0.0, 1.0),
                    rng.f64_range(0.0, 3.0),
                );
            }
            if rng.usize_range(2) == 0 {
                a = a.overhead(rng.f64_range(0.0, 2.0), rng.f64_range(0.0, 2.0));
            }
            if rng.usize_range(3) == 0 {
                a = a.quantum(rng.f64_range(0.0, 2.0));
            }
            if rng.usize_range(2) == 0 {
                a = a.elastic(rng.f64_range(0.0, 2.0));
            }
            if rng.usize_range(2) == 0 {
                let target_res = resources[rng.usize_range(resources.len())];
                a = a.couples(target_res, rng.f64_range(-0.6, 1.5));
            }
            actuators.push(a);
        }

        let mut gov = Governor::new(actuators);
        for _step in 0..5 {
            let obs: Vec<Observation> = resources
                .iter()
                .filter_map(|&res| {
                    if rng.usize_range(4) == 0 {
                        return None;
                    }
                    let mut o = Observation::of(res, Quantity::measured(rng.weird_f64()));
                    if rng.usize_range(2) == 0 {
                        o = o.capacity(rng.f64_range(0.0, 24.0));
                    }
                    if rng.usize_range(4) == 0 {
                        o = o.weight(rng.weird_f64());
                    }
                    Some(o)
                })
                .collect();

            let n_claims = rng.usize_range(5);
            let mut claims = Vec::with_capacity(n_claims);
            for c_idx in 0..n_claims {
                let mut c = Claim::named(format!("c{c_idx}"))
                    .on(format!("a{}", rng.usize_range(n_act)))
                    .join(if rng.usize_range(2) == 0 {
                        Join::Any
                    } else {
                        Join::All
                    });
                if rng.usize_range(2) == 0 {
                    c = c.visibility(rng.weird_f64());
                }
                if rng.usize_range(3) == 0 {
                    c = c.deadline(rng.weird_f64());
                }
                if rng.usize_range(2) == 0 {
                    c = c.future_saving(rng.weird_f64());
                }
                if rng.usize_range(3) == 0 {
                    c = c.cost(rng.weird_f64());
                }
                if rng.usize_range(4) == 0 && n_claims > 1 {
                    c = c.after(format!("c{}", rng.usize_range(n_claims)));
                }
                claims.push(c);
            }

            let mut caps = Vec::new();
            if rng.usize_range(2) == 0 {
                caps.push(Cap::new(
                    "cap0",
                    format!("a{}", rng.usize_range(n_act)),
                    rng.f64_range(0.0, 10.0),
                ));
            }
            let focus = (rng.usize_range(3) == 0).then(|| {
                if rng.usize_range(2) == 0 {
                    Focus::outside(rng.weird_f64())
                } else {
                    Focus::on(format!("a{}", rng.usize_range(n_act)), rng.weird_f64())
                }
            });

            let d = gov.decide_focus(&obs, &claims, &caps, focus.as_ref());
            for (id, effort) in &d.efforts {
                assert!(effort.is_finite(), "non-finite effort on {id}");
                assert!(*effort >= 0.0, "negative effort {effort} on {id}");
                for cap in &caps {
                    if cap.actuator == *id && cap.max_effort.is_finite() && cap.max_effort >= 0.0 {
                        assert!(
                            *effort <= cap.max_effort + 1e-12,
                            "{id} effort {effort} exceeded cap {}",
                            cap.max_effort
                        );
                    }
                }
            }
            for (res, q) in &d.prices {
                if let Some(p) = q.get() {
                    assert!(p.is_finite(), "non-finite price on {res}");
                }
            }
            if rng.usize_range(3) == 0 {
                gov.report(Outcome::measured(
                    format!("a{}", rng.usize_range(n_act)),
                    rng.weird_f64(),
                ));
            }
        }
    }
}

#[test]
fn effort_is_monotonic_in_pull_and_anti_monotonic_in_pressure() {
    let mut rng = Rng::new(0x1337_BEEF_9001);
    for _ in 0..100 {
        let base = rng.f64_range(0.5, 4.0);
        let cap = base + rng.f64_range(2.0, 16.0);
        let p_lo = rng.f64_range(0.0, 3.0);
        let p_hi = p_lo + rng.f64_range(0.1, 5.0);
        let pull_lo = rng.f64_range(0.1, 4.0);
        let pull_hi = pull_lo + rng.f64_range(0.1, 8.0);

        let act = Actuator::new("w", "cpu", base, rng.f64_range(0.0, 3.0));
        let mut g1 = Governor::new([act.clone()]);
        let mut g2 = Governor::new([act.clone()]);
        let d_lo_pull = g1.decide(
            &[Observation::measured("cpu", p_lo).capacity(cap)],
            &[Claim::named("c").visibility(pull_lo).on("w")],
            &[],
        );
        let d_hi_pull = g2.decide(
            &[Observation::measured("cpu", p_lo).capacity(cap)],
            &[Claim::named("c").visibility(pull_hi).on("w")],
            &[],
        );
        assert!(d_hi_pull.effort_of("w").unwrap() + 1e-12 >= d_lo_pull.effort_of("w").unwrap());

        let mut g3 = Governor::new([act]);
        let d_hi_press = g3.decide(
            &[Observation::measured("cpu", p_hi).capacity(cap)],
            &[Claim::named("c").visibility(pull_lo).on("w")],
            &[],
        );
        assert!(d_hi_press.effort_of("w").unwrap() <= d_lo_pull.effort_of("w").unwrap() + 1e-12);
    }
}

#[test]
fn continuous_time_dynamics_satisfy_semigroup_rate_invariance() {
    let act = Actuator::new("cache", "memory", 1.0, 2.0).stores(0.0, 0.0, 1.0);
    let obs = [Observation::measured("memory", 0.0).capacity(10.0)];
    let claim = [Claim::named("warm").visibility(4.0).on("cache")];

    // One 1.0s step vs two 0.5s steps must land on the exact same effort.
    let mut single = Governor::new([act.clone()]);
    let d1 = single.decide_dt(1.0, 1.0, &obs, &claim, &[], None);

    let mut split = Governor::new([act]);
    let _ = split.decide_dt(0.5, 1.0, &obs, &claim, &[], None);
    let d2 = split.decide_dt(0.5, 1.0, &obs, &claim, &[], None);

    let e1 = d1.effort_of("cache").unwrap();
    let e2 = d2.effort_of("cache").unwrap();
    assert!((e1 - e2).abs() < 1e-12, "single={e1} split={e2}");

    // Half-life decay semigroup: 2^(-0.3/hl) * 2^(-0.7/hl) == 2^(-1.0/hl).
    let r_full = retention_for_elapsed(1.0, 2.0).unwrap();
    let r_a = retention_for_elapsed(0.3, 2.0).unwrap();
    let r_b = retention_for_elapsed(0.7, 2.0).unwrap();
    assert!((r_full - r_a * r_b).abs() < 1e-12);

    // decide_efforts writes identical values in registration order.
    let mut buf = Vec::new();
    let idx = single.actuator_index("cache").unwrap();
    let full = single.clone().decide(&obs, &claim, &[]);
    single.decide_efforts(&obs, &claim, &[], None, &mut buf);
    assert_eq!(buf[idx], full.effort_of("cache").unwrap());
}

#[test]
fn anticipatory_imminence_ramps_before_expected_arrival() {
    let mut meter = Meter::new();
    meter.observe_run("cold", 20_000_000.0, Some(1_000_000_000.0));
    meter.observe_run("warm", 1_000_000.0, Some(1_000_000_000.0));
    meter.observe_run("prep", 5_000_000.0, Some(5_000_000_000.0));

    let early = meter.claim_anticipatory("pre", "bg", "cold", "warm", "prep", 100_000_000.0, 0.8);
    let imminent =
        meter.claim_anticipatory("pre", "bg", "cold", "warm", "prep", 980_000_000.0, 0.8);
    assert!(
        imminent.freshness_risk.get().unwrap() > early.freshness_risk.get().unwrap() * 10.0,
        "early={:?} imminent={:?}",
        early.freshness_risk,
        imminent.freshness_risk
    );
}

#[test]
fn log_encode_parse_replay_and_timeline_report_are_consistent() {
    let actuators = [
        Actuator::new("search", "cpu", 1.0, 0.5),
        Actuator::new("index", "cpu", 0.5, 1.0),
    ];
    let mut live = Governor::new(actuators.clone());
    let mut log = Log::new();

    let obs1 = [Observation::measured("cpu", 0.1).capacity(8.0)];
    let obs2 = [Observation::measured("cpu", 1.5).capacity(8.0)];
    let claims = [
        Claim::named("q").visibility(3.0).on("search"),
        Claim::named("idx").future_saving(2.0).on("index"),
    ];
    let focus = Focus::on("search", 2.0);

    let d1 = live.decide(&obs1, &claims, &[]);
    log.decide(&obs1, &claims, &[]);
    live.report(Outcome::measured("search", 0.4));
    log.report("search", 0.4);
    let d2 = live.decide_focus(&obs2, &claims, &[], Some(&focus));
    log.decide_focus(&obs2, &claims, &[], Some(&focus));

    let encoded = log.encode();
    let parsed = Log::parse(&encoded).expect("parse log");
    let mut replayed = Governor::new(actuators.clone());
    let decisions = parsed.replay(&mut replayed);
    assert_eq!(decisions, vec![d1, d2]);

    let table = parsed.timeline_report(actuators);
    assert!(table.contains("search="));
    assert!(table.contains("focus_debt"));
}
