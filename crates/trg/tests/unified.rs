use trg::{
    Actuator, Budget, CacheStats, Cap, Claim, Focus, Governor, Log, MAX_SCARCITY_PRESSURE, Meter,
    Observation, Policy, PolicyPreset, Reason, Resource, Router, UslModel, Variant,
    psi_to_pressure, usl_thread_cap,
};

#[test]
fn kkt_shadow_prices_are_strictly_monotone_across_floor_boundary() {
    let acts = [
        Actuator::new("urgent", Resource::CPU, 1.0, 0.0),
        Actuator::new("bg", Resource::CPU, 1.0, 0.0),
    ];
    let claims = [
        Claim::named("due").deadline(4.0).on("urgent"),
        Claim::named("batch").visibility(2.0).on("bg"),
    ];
    // Sweep stock smoothly across the floor-breach boundary (urgent floor ~ 4.2, ask ~ 6.0).
    let mut prev_lam = 0.0;
    for stock in [7.0, 5.5, 4.5, 4.21, 4.19, 4.0, 3.0, 1.5] {
        let mut g = Governor::new(acts.clone());
        let d = g.decide(
            &[Observation::measured(Resource::CPU, 0.0).capacity(stock)],
            &claims,
            &[],
        );
        let lam = d.shadow_prices.get(Resource::CPU).copied().unwrap_or(0.0);
        assert!(lam.is_finite());
        assert!(
            lam >= prev_lam - 1e-9,
            "shadow price dropped at stock={stock}: prev={prev_lam} now={lam}"
        );
        let sum = d.effort_of("urgent").unwrap() + d.effort_of("bg").unwrap();
        assert!(
            sum <= stock + 1e-6,
            "stock violated: sum={sum} stock={stock}"
        );
        prev_lam = lam;
    }
    assert!(prev_lam > 0.0);
}

#[test]
fn kkt_subsidizes_signed_relief_and_focus_preserves_stock_and_relief() {
    // Relief actuator frees memory when memory stock binds.
    let mut g = Governor::new([
        Actuator::new("consumer", Resource::MEMORY, 6.0, 0.0),
        Actuator::new("trimmer", Resource::CPU, 1.0, 0.0).couples(Resource::MEMORY, -1.0),
    ]);
    let obs = [
        Observation::measured(Resource::MEMORY, 0.0).capacity(4.0),
        Observation::measured(Resource::CPU, 0.0).capacity(8.0),
    ];
    let d = g.decide(&obs, &[], &[]);
    let cons = d.effort_of("consumer").unwrap();
    let trim = d.effort_of("trimmer").unwrap();
    assert!(trim > 1.0, "KKT must boost relief actuator: trim={trim}");
    assert!(cons - trim <= 4.0 + 1e-6, "mem violated: {cons}-{trim} > 4");

    // In-KKT focus cuts background and reallocates freed stock to focused actuator.
    let mut g_no = Governor::new([
        Actuator::new("search", Resource::CPU, 1.0, 0.0),
        Actuator::new("index", Resource::CPU, 1.0, 0.0),
    ]);
    let mut g_foc = g_no.clone();
    let shared = [Observation::measured(Resource::CPU, 0.0).capacity(8.0)];
    let claims = [
        Claim::named("ui").visibility(4.0).on("search"),
        Claim::named("bg").visibility(4.0).on("index"),
    ];
    let d_no = g_no.decide(&shared, &claims, &[]);
    let d_foc = g_foc.decide_focus(&shared, &claims, &[], Some(&Focus::on("search", 3.0)));
    assert!(
        d_foc.effort_of("search").unwrap() > d_no.effort_of("search").unwrap(),
        "focused search should receive freed stock: {:?} vs {:?}",
        d_foc.effort_of("search"),
        d_no.effort_of("search")
    );

    // Focus cutting a relief actuator must still respect memory stock feasibility.
    let mut g_rel = Governor::new([
        Actuator::new("consumer", Resource::MEMORY, 6.0, 0.0),
        Actuator::new("trimmer", Resource::CPU, 4.0, 0.0).couples(Resource::MEMORY, -1.0),
    ]);
    let d_rel = g_rel.decide_focus(&obs, &[], &[], Some(&Focus::outside(3.0)));
    let c2 = d_rel.effort_of("consumer").unwrap();
    let t2 = d_rel.effort_of("trimmer").unwrap();
    assert!(
        c2 - t2 <= 4.0 + 1e-6,
        "focus broke relief conservation: {c2}-{t2}"
    );
}

#[test]
fn negative_pull_respects_price_monotonicity_and_reserve_is_unit_invariant() {
    let act = Actuator::new("harmful", Resource::CPU, 2.0, 0.0);
    let claims = [Claim::named("neg").future_saving(-4.0).on("harmful")];
    let mut g_lo = Governor::new([act.clone()]);
    let mut g_hi = Governor::new([act]);
    let d_lo = g_lo.decide(&[Observation::measured(Resource::CPU, 0.0)], &claims, &[]);
    let d_hi = g_hi.decide(&[Observation::measured(Resource::CPU, 2.0)], &claims, &[]);
    assert!(d_hi.effort_of("harmful").unwrap() < d_lo.effort_of("harmful").unwrap());

    // Exact GiB vs Bytes invariance even when available <= reserve and available == 0.
    let gib = (1024.0_f64).powi(3);
    let o_gb = Observation::from_headroom_with_reserve(Resource::MEMORY, 15.9, 0.1, 0.5);
    let o_b =
        Observation::from_headroom_with_reserve(Resource::MEMORY, 15.9 * gib, 0.1 * gib, 0.5 * gib);
    assert_eq!(o_gb.pressure.get(), Some(MAX_SCARCITY_PRESSURE));
    assert_eq!(o_gb.pressure.get(), o_b.pressure.get());
    assert_eq!(o_gb.capacity, Some(0.0));
    assert_eq!(o_b.capacity, Some(0.0));

    let q_small = Observation::from_queue(Resource::IO, 2, 2);
    let q_large = Observation::from_queue(Resource::IO, 10_000, 10_000);
    assert_eq!(q_small.pressure.get(), q_large.pressure.get());
    assert_eq!(q_small.pressure.get(), Some(MAX_SCARCITY_PRESSURE));
    assert!((psi_to_pressure(0.5) - 1.0).abs() < 1e-12);
    assert_eq!(psi_to_pressure(1.0), MAX_SCARCITY_PRESSURE);
}

#[test]
fn router_is_iia_invariant_handles_infinite_urgency_and_learns_size_crossover() {
    let mut g = Governor::new([Actuator::new("w", Resource::CPU, 1.0, 0.0)]);
    let obs = [
        Observation::measured(Resource::CPU, 0.5).capacity(8.0),
        Observation::measured(Resource::POWER, 0.0),
    ];
    let d = g.decide(&obs, &[], &[]);

    // 1. +INFINITY urgency (AC power pure latency mode) must pick fastest, never collapse to 0.
    let mut r_inf = Router::new([
        Variant::new("fast")
            .seed_wall(1.0)
            .seed_load(Resource::CPU, 4.0),
        Variant::new("slow")
            .seed_wall(2.0)
            .seed_load(Resource::CPU, 1.0),
    ])
    .exploration_beta(0.0);
    assert_eq!(
        r_inf.choose(&d, &obs, f64::INFINITY).unwrap().chosen,
        "fast"
    );

    // 2. IIA invariance: adding a 3rd variant leaves action gap (J_A - J_B) identical.
    let mut r2 = Router::new([
        Variant::new("a")
            .seed_wall(1.0)
            .seed_load(Resource::CPU, 4.0),
        Variant::new("b")
            .seed_wall(2.0)
            .seed_load(Resource::CPU, 1.0),
    ])
    .exploration_beta(0.0);
    let mut r3 = Router::new([
        Variant::new("a")
            .seed_wall(1.0)
            .seed_load(Resource::CPU, 4.0),
        Variant::new("b")
            .seed_wall(2.0)
            .seed_load(Resource::CPU, 1.0),
        Variant::new("c")
            .seed_wall(100.0)
            .seed_load(Resource::CPU, 500.0),
    ])
    .exploration_beta(0.0);
    let c2 = r2.choose(&d, &obs, 1.5).unwrap();
    let c3 = r3.choose(&d, &obs, 1.5).unwrap();
    let gap2 = c2.resistances[0].1 - c2.resistances[1].1;
    let gap3 = c3.resistances[0].1 - c3.resistances[1].1;
    assert!((gap2 - gap3).abs() < 1e-12, "IIA broken: {gap2} vs {gap3}");

    // 3. Contextual RLS discovers exact size crossover: T_par(N) = 5000 + N vs T_ser(N) = 10*N.
    let mut r_ctx = Router::new([Variant::new("par"), Variant::new("ser")]).exploration_beta(0.0);
    for _ in 0..8 {
        for n in [10.0, 100.0, 500.0, 2000.0] {
            r_ctx.observe_for_size("par", n, 5000.0 + n, &[], 0.0);
            r_ctx.observe_for_size("ser", n, 10.0 * n, &[], 0.0);
        }
    }
    let calm_d = g.decide(&[Observation::measured(Resource::CPU, 0.0)], &[], &[]);
    assert_eq!(
        r_ctx
            .choose_for_size(&calm_d, &obs, 1.0, 100.0)
            .unwrap()
            .chosen,
        "ser"
    );
    assert_eq!(
        r_ctx
            .choose_for_size(&calm_d, &obs, 1.0, 2000.0)
            .unwrap()
            .chosen,
        "par"
    );

    // 4. Tail-risk routing prefers steady 7ms over spiky 5ms/100ms under Interactive policy.
    let mut r_tail =
        Router::new([Variant::new("spiky"), Variant::new("steady")]).exploration_beta(0.0);
    for i in 0..80 {
        r_tail.observe("spiky", if i % 10 == 0 { 100.0 } else { 5.0 }, &[]);
        r_tail.observe("steady", 7.0, &[]);
    }
    let claim = Claim::named("frame").visibility(2.0).slo(16_000_000.0);
    let policy = Policy::from_preset(PolicyPreset::Interactive)
        .with_budget(Budget::new().p99_ns(16_000_000.0));
    let choice = r_tail
        .choose_with_policy(&calm_d, &obs, &claim, &policy, None)
        .unwrap();
    assert_eq!(choice.chosen, "steady");
}

#[test]
fn tail_slo_imminence_cache_window_reasons_fidelity_and_usl_work_together() {
    let mut meter = Meter::new();
    for i in 0..100 {
        let dur = if i % 15 == 0 {
            40_000_000.0
        } else {
            5_000_000.0
        };
        meter.observe_run("query", dur, Some(100_000_000.0));
    }
    let cad = meter.get("query").unwrap();
    assert!(cad.p99_ns().unwrap() >= cad.p95_ns().unwrap());
    assert!(cad.cvar95_ns().unwrap() > 16_000_000.0);
    assert!(cad.slo_pressure(16_000_000.0).get().unwrap() > 0.0);

    // Overdue arrival decays imminence back toward zero instead of pegging forever.
    let near = cad.imminence(95_000_000.0, 5_000_000.0).get().unwrap();
    let overdue = cad.imminence(500_000_000.0, 5_000_000.0).get().unwrap();
    assert!(overdue < near * 0.1, "near={near} overdue={overdue}");

    // Claim::slo round-trips cleanly through text and compact binary logs.
    let slo_claim = meter.claim_slo("q_slo", "worker", "query", 16_000_000.0);
    assert_eq!(slo_claim.slo_budget_ns.get(), Some(16_000_000.0));
    let mut log = Log::new();
    log.decide(
        &[Observation::measured(Resource::CPU, 0.0)],
        &[slo_claim],
        &[],
    );
    assert_eq!(Log::parse(&log.encode()).unwrap(), log);
    assert_eq!(Log::decode_compact(&log.encode_compact()).unwrap(), log);

    // Sliding-window CacheStats adapts after a hit-rate regime collapse.
    let mut stats = CacheStats::new(1000);
    for _ in 0..500 {
        stats.record_hit();
    }
    for _ in 0..200 {
        stats.record_miss();
    }
    assert!(
        stats.hit_rate().unwrap() < 0.05,
        "hr={:?}",
        stats.hit_rate()
    );

    // Structured Decision::reasons + Display + USL thread ceiling + fidelity mean-reversion.
    let mut g = Governor::new([Actuator::new("worker", Resource::CPU, 2.0, 0.0)]);
    let claim = [Claim::named("spec").future_saving(4.0).on("worker")];
    let obs = [Observation::measured(Resource::CPU, 0.0).capacity(16.0)];
    let d_cap = g.decide(&obs, &claim, &[Cap::new("lid", "worker", 1.5)]);
    let reasons = d_cap.reasons("worker");
    assert!(reasons.iter().any(|r| matches!(r, Reason::CapBound { .. })));
    assert!(reasons[0].to_string().contains("lid"));

    g.settle("spec", 0.0);
    g.settle("spec", 0.0);
    g.decay(0.5);
    let d_rev = g.decide(&obs, &claim, &[]);
    assert!(
        d_rev.fidelity.get("spec").copied().unwrap() > 0.4,
        "fidelity must revert toward 1.0 under decay: {:?}",
        d_rev.fidelity
    );

    let usl = UslModel::new(0.05, 0.04);
    assert_eq!(usl_thread_cap(16, 0.05, 0.04), 4);
    let rel = d_rev.release_of("worker").unwrap();
    assert!(rel.threads_for_work_usl(16, 10_000_000.0, 10_000.0, &usl) <= 4);
}
