use trg::{
    Actuator, Cap, Claim, Governor, Log, Observation, Outcome, Router, Trajectory, Variant,
    edk_exponent, min_stable_churn, pigouvian_congestion,
};

#[test]
fn kkt_complementary_slackness_and_pareto_priority_on_shared_stock() {
    let mut gov = Governor::new([
        Actuator::new("interactive", "cpu", 1.0, 0.0),
        Actuator::new("background", "cpu", 1.0, 0.0),
    ]);
    let obs = [Observation::measured("cpu", 0.5).capacity(2.5)];
    let claims = [
        Claim::named("ui").visibility(12.0).on("interactive"),
        Claim::named("batch").visibility(0.5).on("background"),
    ];
    let d = gov.decide(&obs, &claims, &[]);
    let ui = d.effort_of("interactive").unwrap();
    let bg = d.effort_of("background").unwrap();

    // Primal feasibility: total demand never exceeds stock.
    assert!(ui + bg <= 2.5 + 1e-9, "ui={ui} bg={bg}");
    // Strict Pareto priority: high-ROI interactive retains a larger share of its ask than background.
    let ui_ask = d
        .releases
        .iter()
        .find(|r| r.actuator == "interactive")
        .unwrap()
        .target;
    let bg_ask = d
        .releases
        .iter()
        .find(|r| r.actuator == "background")
        .unwrap()
        .target;
    assert!(ui / ui_ask > bg / bg_ask);

    // Dual feasibility & complementary slackness: binding stock publishes positive shadow price.
    let lam = d.shadow_prices.get("cpu").copied().unwrap_or(0.0);
    assert!(ui + bg >= 2.5 - 1e-6, "stock should bind at 2.5");
    assert!(lam > 0.0, "binding stock must publish shadow price");

    // Slack stock yields zero shadow price.
    let slack = gov.decide(
        &[Observation::measured("cpu", 0.5).capacity(100.0)],
        &claims,
        &[],
    );
    assert!(!slack.shadow_prices.contains_key("cpu"));
}

#[test]
fn coupled_lagrangian_prices_tax_consumers_and_subsidize_relief() {
    let mut gov = Governor::new([
        Actuator::new("burner", "cpu", 1.0, 0.0).couples("power", 1.0),
        Actuator::new("cooler", "cpu", 1.0, 0.0).couples("power", -1.0),
        Actuator::new("neutral", "cpu", 1.0, 0.0),
    ]);
    let claims = [
        Claim::named("c_burn").visibility(4.0).on("burner"),
        Claim::named("c_cool").visibility(4.0).on("cooler"),
        Claim::named("c_neut").visibility(4.0).on("neutral"),
    ];
    // CPU is slightly busy, power is heavily stressed -> coupled Lagrangian must order cooler > neutral > burner.
    let d = gov.decide(
        &[
            Observation::measured("cpu", 0.5),
            Observation::measured("power", 2.0),
        ],
        &claims,
        &[],
    );
    let burn = d.effort_of("burner").unwrap();
    let neut = d.effort_of("neutral").unwrap();
    let cool = d.effort_of("cooler").unwrap();
    assert!(
        cool > neut && neut > burn,
        "expected cooler ({cool}) > neutral ({neut}) > burner ({burn})"
    );
}

#[test]
fn pigouvian_mg1_burstiness_amplifies_congestion_toll_and_round_trips_in_logs() {
    assert_eq!(pigouvian_congestion(0.0, 10.0), 0.0);
    let smooth = pigouvian_congestion(1.0, 0.5);
    let poisson = pigouvian_congestion(1.0, 1.0);
    let bursty = pigouvian_congestion(1.0, 4.0);
    assert!((smooth - 1.5).abs() < 1e-12);
    assert!((poisson - 3.0).abs() < 1e-12);
    assert!((bursty - 12.0).abs() < 1e-12);

    let act = [Actuator::new("worker", "cpu", 1.0, 0.0)];
    let claims = [Claim::named("work").visibility(2.0).on("worker")];
    let obs_smooth = [Observation::measured("cpu", 1.0).burstiness(0.5)];
    let obs_bursty = [Observation::measured("cpu", 1.0).burstiness(4.0)];

    let mut g1 = Governor::new(act.clone());
    let mut g2 = Governor::new(act.clone());
    let d_smooth = g1.decide(&obs_smooth, &claims, &[]);
    let d_bursty = g2.decide(&obs_bursty, &claims, &[]);
    assert!(d_bursty.prices["cpu"].get().unwrap() > d_smooth.prices["cpu"].get().unwrap());
    assert!(d_bursty.effort_of("worker").unwrap() < d_smooth.effort_of("worker").unwrap());

    // Text and compact binary log round-trip preserve burstiness identically.
    let mut log = Log::new();
    log.decide(&obs_bursty, &claims, &[]);
    let parsed = Log::parse(&log.encode()).expect("parse text log");
    let mut g_txt = Governor::new(act.clone());
    let mut g_bin = Governor::new(act);
    assert_eq!(parsed.replay(&mut g_txt), vec![d_bursty.clone()]);
    let decoded = Log::decode_compact(&log.encode_compact()).expect("decode binary log");
    assert_eq!(decoded.replay(&mut g_bin), vec![d_bursty]);
}

#[test]
fn unit_invariance_holds_across_gib_and_bytes_with_coupled_stocks() {
    let gib = (1024.0_f64).powi(3);
    let claims = [
        Claim::named("a").visibility(5.0).on("cache"),
        Claim::named("b").visibility(1.0).on("prefetch"),
    ];

    let mut g_gb = Governor::new([
        Actuator::new("cache", "memory", 4.0, 0.0),
        Actuator::new("prefetch", "memory", 4.0, 0.0),
    ]);
    let mut g_b = Governor::new([
        Actuator::new("cache", "memory", 4.0 * gib, 0.0),
        Actuator::new("prefetch", "memory", 4.0 * gib, 0.0),
    ]);

    let d_gb = g_gb.decide(
        &[Observation::measured("memory", 0.5).capacity(10.0)],
        &claims,
        &[],
    );
    let d_b = g_b.decide(
        &[Observation::measured("memory", 0.5).capacity(10.0 * gib)],
        &claims,
        &[],
    );

    assert!(
        (d_gb.prices["memory"].get().unwrap() - d_b.prices["memory"].get().unwrap()).abs() < 1e-12
    );
    for id in ["cache", "prefetch"] {
        let f_gb = d_gb.effort_of(id).unwrap() / 10.0;
        let f_b = d_b.effort_of(id).unwrap() / (10.0 * gib);
        assert!(
            (f_gb - f_b).abs() < 1e-12,
            "unit mismatch for {id}: {f_gb} vs {f_b}"
        );
    }
}

#[test]
fn second_order_kinematics_computes_exact_quadratic_braking_and_oom_horizon() {
    // Critically-damped alpha-beta-gamma filter converges smoothly on quadratic ramp x(t) = t^2.
    let mut traj = Trajectory::new();
    let s = 1_000_000_000.0_f64;
    traj.observe(0.0, None);
    for t in 1..=8 {
        traj.observe((t * t) as f64, Some(s));
    }
    let v_up = traj.upper_velocity();
    let a_up = traj.upper_acceleration();
    assert!(v_up * s > 12.0, "v_up={}", v_up * s);
    assert!(a_up * s * s > 1.5, "a_up={}", a_up * s * s);

    // Braking distance over TTE must equal exact remaining stock under the quadratic kinematics.
    let available = 40.0;
    let tte = traj.time_to_exhaustion_ns(available).unwrap();
    let brake = traj.braking_distance(tte);
    assert!(
        (brake - available).abs() < 1e-6,
        "brake={brake} avail={available}"
    );
}

#[test]
fn nyquist_phase_margin_and_edk_exponent_behave_monotonically() {
    assert_eq!(min_stable_churn(0.0, 2.0), 0.0);
    assert_eq!(min_stable_churn(2.0, 0.0), 0.0);
    let c_low = min_stable_churn(2.0, 1.0);
    let c_high = min_stable_churn(8.0, 2.0);
    assert!(c_low > 0.0 && c_high > c_low);

    // High power price + low urgency -> energy-first (k near 0).
    let k_battery_bg = edk_exponent(0.05, 5.0);
    // Low power price + high interactive urgency -> delay-first (k near 2).
    let k_ac_ui = edk_exponent(10.0, 0.0);
    assert!(k_battery_bg < 0.3, "k_battery_bg={k_battery_bg}");
    assert!(k_ac_ui > 1.7, "k_ac_ui={k_ac_ui}");
}

#[test]
fn router_lcb_gibbs_and_fault_penalty_route_around_thrashing_variants() {
    let mut gov = Governor::new([Actuator::new("work", "cpu", 1.0, 0.0)]);
    let obs = [
        Observation::measured("cpu", 0.0).capacity(8.0),
        Observation::measured("power", 2.0).capacity(10.0),
    ];
    let d = gov.decide(&obs, &[], &[]);

    let mut router = Router::new([
        Variant::new("p_core")
            .seed_wall(1.0)
            .seed_load("power", 3.0),
        Variant::new("e_core")
            .seed_wall(1.4)
            .seed_load("power", 1.0),
    ])
    .exploration_beta(0.5)
    .temperature(2.0);

    // Under high power pressure and low urgency, e_core wins and Gibbs conductances sum to 1.0.
    let c1 = router.choose(&d, &obs, 0.1).unwrap();
    assert_eq!(c1.chosen, "e_core");
    let sum: f64 = c1.conductances.iter().map(|(_, g)| *g).sum();
    assert!((sum - 1.0).abs() < 1e-12);

    // If e_core triggers OS page-fault thrashing (fault_penalty = 20.0), router immediately abandons it!
    for _ in 0..4 {
        router.observe_with_faults("e_core", 1.4, &[("power", 1.0)], 20.0);
    }
    let c2 = router.choose(&d, &obs, 0.1).unwrap();
    assert_eq!(c2.chosen, "p_core");
    assert!(c2.switched);
}

#[test]
fn counterfactual_settle_retire_and_caps_preserve_isolation() {
    let mut gov = Governor::new([
        Actuator::new("a", "cpu", 1.0, 0.0),
        Actuator::new("b", "cpu", 1.0, 0.0),
    ]);
    let obs = [Observation::measured("cpu", 0.5).capacity(8.0)];
    let claims = [
        Claim::named("spec").future_saving(4.0).on("a"),
        Claim::named("child").visibility(2.0).after("spec").on("b"),
    ];

    let before = gov.counterfactual(&obs, &claims, &[Cap::new("cap_a", "a", 0.5)]);
    assert_eq!(before.effort_of("a"), Some(0.5));

    // Counterfactual must not pollute Governor beliefs or last_effort.
    let real = gov.decide(&obs, &claims, &[]);
    assert!(real.effort_of("a").unwrap() > 1.0);

    // Zero realized saving reduces future fidelity of "spec" without touching other claims.
    gov.settle("spec", 0.0);
    gov.settle("spec", 0.0);
    let after_miss = gov.decide(&obs, &claims, &[]);
    assert!(after_miss.effort_of("a").unwrap() < real.effort_of("a").unwrap());

    gov.retire("spec");
    gov.report(Outcome::measured("a", 0.5));
    let after_retire = gov.decide(&obs, &claims, &[]);
    assert!(!after_retire.fidelity.contains_key("spec"));
}
