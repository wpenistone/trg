use trg::{
    Actuator, Cap, Claim, FlightConfig, FlightRecorder, Governor, Log, Observation, Outcome,
    Router, Variant,
};

#[test]
fn non_negative_world_with_relief_cap_never_produces_negative_efforts_or_exceeds_stock() {
    let mut g = Governor::new([
        Actuator::new("A", "work", 8.0, 0.0).couples("mem", 1.0),
        Actuator::new("B", "cpu", 2.0, 0.0).couples("mem", 1.0),
        Actuator::new("R", "cpu", 4.0, 0.0).couples("mem", -1.0),
    ]);
    let obs = [
        Observation::measured("work", 0.0).capacity(16.0),
        Observation::measured("cpu", 0.0).capacity(16.0),
        Observation::measured("mem", 0.0).capacity(4.0),
    ];
    let claims = [Claim::named("due_a").deadline(10.0).on("A")];
    let caps = [Cap::new("cap_a", "A", 6.0), Cap::new("cap_r", "R", 0.0)];

    let d = g.decide(&obs, &claims, &caps);
    for (id, effort) in &d.efforts {
        assert!(effort.is_finite() && *effort >= 0.0, "{id} effort={effort}");
    }
    let a = d.effort_of("A").unwrap();
    let b = d.effort_of("B").unwrap();
    let r = d.effort_of("R").unwrap();
    assert!(
        a + b - r <= 4.0 + 1e-9,
        "mem load exceeded stock: {a}+{b}-{r}"
    );
    for (res, &scale) in &d.scales {
        assert!(scale.is_finite() && scale >= 0.0, "{res} scale={scale}");
    }
}

#[test]
fn negative_cap_is_sanitized_and_never_invents_phantom_stock() {
    let mut g = Governor::new([
        Actuator::new("A", "mem", 4.0, 0.0),
        Actuator::new("B", "mem", 10.0, 0.0),
    ]);
    let obs = [Observation::measured("mem", 0.0).capacity(5.0)];
    let caps = [
        Cap::new("neg", "A", -5.0),
        Cap {
            id: "raw_neg".into(),
            actuator: "A".into(),
            max_effort: -5.0,
        },
    ];
    let d = g.decide(&obs, &[], &caps);
    let a = d.effort_of("A").unwrap();
    let b = d.effort_of("B").unwrap();
    assert!(a >= 0.0 && b >= 0.0);
    assert!(a + b <= 5.0 + 1e-9, "phantom stock invented: a={a}, b={b}");
}

#[test]
fn shared_stock_claim_after_scales_linked_claim_and_frees_stock_for_unlinked() {
    let mut g = Governor::new([
        Actuator::new("A", "cpu", 4.0, 0.0),
        Actuator::new("B", "cpu", 4.0, 0.0),
        Actuator::new("C", "cpu", 4.0, 0.0),
    ]);
    let obs = [Observation::measured("cpu", 0.0).capacity(6.0)];
    let claims = [
        Claim::named("A").visibility(4.0).on("A"),
        Claim::named("B").visibility(4.0).on("B"),
        Claim::named("C").visibility(4.0).on("C").after("B"),
    ];
    let caps = [Cap::new("cap_b", "B", 1.0)];
    let d = g.decide(&obs, &claims, &caps);
    assert!(
        d.links.contains_key("C"),
        "Claim::after aborted: {:?}",
        d.links
    );
    assert!(d.effort_of("C").unwrap() < d.effort_of("A").unwrap());
}

#[test]
fn extreme_values_and_negative_cancelability_never_produce_nan() {
    let mut g = Governor::new([Actuator::new("w", "cpu", 4.0, 0.0).elastic(1.0)]);
    let claims = [
        Claim::named("bad_cancel")
            .freshness_risk(2.0)
            .cancelability(-1.0)
            .on("w"),
        Claim::named("huge_saving")
            .future_saving(1e200)
            .breadth(1e200)
            .cost(1.0)
            .on("w"),
    ];
    let d1 = g.decide(&[Observation::measured("cpu", 0.5)], &claims, &[]);
    for (_, e) in &d1.efforts {
        assert!(e.is_finite() && *e >= 0.0);
    }
    for c in &d1.contributions {
        assert!(c.amount.is_finite(), "non-finite contribution: {c:?}");
    }

    // Extreme pressure overflow drops elastic baseline to 0 instead of jumping up.
    let mut g2 = Governor::new([Actuator::new("w", "cpu", 4.0, 0.0).elastic(1.0)]);
    let d2 = g2.decide(&[Observation::measured("cpu", 1e200)], &[], &[]);
    assert_eq!(d2.effort_of("w").unwrap(), 0.0);

    // Extreme opposite-sign unit costs keep belief finite instead of turning NaN.
    let mut g3 = Governor::new([Actuator::new("w", "cpu", 2.0, 0.0)]);
    g3.report(Outcome::measured("w", -1e308));
    g3.report(Outcome::measured("w", 1e308));
    g3.report(Outcome::measured("w", 0.0));
    let d3 = g3.decide(&[Observation::measured("cpu", 0.5)], &[], &[]);
    assert!(d3.effort_of("w").unwrap().is_finite());
}

#[test]
fn flight_recorder_preserves_keyframe_and_escapes_control_chars_and_blocks_oom_bombs() {
    let mut rec = FlightRecorder::new(FlightConfig {
        max_frames: 4,
        keyframe_interval: 100,
        max_incidents: 4,
        pressure_deadband: 0.0,
        effort_swing_trigger: 0.35,
    });
    let mut g = Governor::new([Actuator::new("w", "cpu", 2.0, 0.0)]);
    let obs = [Observation::measured("cpu", 0.1)];
    let d = g.decide(&obs, &[], &[]);
    rec.record_decide(&obs, &[], &[], None, &d);
    for i in 0..8 {
        rec.record_report("w", 0.1 * i as f64, None);
    }
    assert!(!rec.to_log().is_empty(), "keyframe evicted silently");

    rec.record_route_switch("r\t\x01", "v\x08\x1f");
    let json = rec.summary_json();
    assert!(!json.contains('\t') && !json.contains('\x01') && !json.contains('\x1f'));

    // Crafted repeat bomb must be rejected.
    let mut bomb = b"TRGL\x01".to_vec();
    bomb.push(0x01); // Keyframe with empty obs/claims/caps/focus
    bomb.extend_from_slice(&[0, 0, 0, 0]);
    for _ in 0..10 {
        bomb.push(0x03); // Repeat 100_000 (varint: 0xA0 0x8D 0x06)
        bomb.extend_from_slice(&[0xA0, 0x8D, 0x06]);
    }
    assert!(Log::decode_compact(&bomb).is_none(), "repeat bomb accepted");
}

#[test]
fn router_reexplore_does_not_trap_incumbent_and_cycles_unobserved_and_gates_absent_stock() {
    let mut g = Governor::new([Actuator::new("w", "cpu", 1.0, 0.0)]);
    let obs = [Observation::measured("cpu", 0.0).capacity(8.0)];
    let d = g.decide(&obs, &[], &[]);

    let mut router = Router::new([
        Variant::new("fast").switch_cost(5.0).seed_wall(1.0),
        Variant::new("slow").switch_cost(5.0).seed_wall(2.0),
    ])
    .reexplore_after(3);

    let mut picks = Vec::new();
    for _ in 0..8 {
        picks.push(router.choose(&d, &obs, 1.0).unwrap().chosen);
    }
    // Probe fires once at tick 3 and 6, immediately returning to "fast" on ticks 4 and 7.
    assert_eq!(picks[0], "fast");
    assert_eq!(picks[1], "fast");
    assert_eq!(picks[2], "slow");
    assert_eq!(picks[3], "fast");

    // Unobserved variants cycle rather than sticking on the first.
    let mut cold = Router::new([Variant::new("v1"), Variant::new("v2")]);
    let p1 = cold.choose(&d, &obs, 1.0).unwrap().chosen;
    let p2 = cold.choose(&d, &obs, 1.0).unwrap().chosen;
    assert_ne!(p1, p2);

    // Absent memory stock disqualifies variant requiring memory stock.
    let mut gated = Router::new([
        Variant::new("big")
            .seed_wall(1.0)
            .require_stock("memory", 100.0),
        Variant::new("safe").seed_wall(2.0),
    ]);
    assert_eq!(gated.choose(&d, &obs, 1.0).unwrap().chosen, "safe");
}

#[test]
fn governor_deduplicates_actuators_and_log_parse_deduplicates_on() {
    let mut g = Governor::new([
        Actuator::new("dup", "cpu", 2.0, 0.0),
        Actuator::new("dup", "cpu", 9.0, 0.0),
    ]);
    assert_eq!(g.actuators().len(), 1);
    let d = g.decide(&[Observation::measured("cpu", 0.0)], &[], &[]);
    assert_eq!(d.efforts.len(), 1);

    let mut log = Log::new();
    let obs = [Observation::measured("cpu", 0.0)];
    let claims = [Claim::named("c").visibility(2.0).on("dup")];
    log.decide(&obs, &claims, &[]);
    let dup_encoded = log.encode().replace("on=dup", "on=dup on=dup");
    let parsed = Log::parse(&dup_encoded).unwrap();
    let mut g_single = Governor::new([Actuator::new("dup", "cpu", 2.0, 0.0)]);
    let mut g_dup = Governor::new([Actuator::new("dup", "cpu", 2.0, 0.0)]);
    let d_single = log.replay(&mut g_single);
    let d_dup = parsed.replay(&mut g_dup);
    assert_eq!(d_single[0].effort_of("dup"), d_dup[0].effort_of("dup"));
}
