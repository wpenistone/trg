use std::time::Duration;

use trg::{
    Actuator, Cadence, ChangeHint, Claim, Focus, Governor, Meter, Observation, Provenance,
    Quantity, Router, Trajectory, Variant, reserve_geometric,
};

#[test]
fn overhead_wake_holds_small_pull_at_baseline_and_slope_reduces_expansion() {
    let seen = [Observation::measured("cpu", 0.0).capacity(8.0)];
    let mut g = Governor::new([Actuator::new("pool", "cpu", 1.0, 0.0).overhead(2.0, 1.0)]);

    let below = g.decide(
        &seen,
        &[Claim::named("small").visibility(2.0).on("pool")],
        &[],
    );
    let r_below = below.release_of("pool").expect("pool release");
    assert_eq!(r_below.effort, 1.0);
    assert_eq!(r_below.target, 1.0);
    assert_eq!(r_below.appetite, Some(0.0));
    assert!(r_below.unbought.is_some_and(|u| u > 0.0));

    let absent_below = g.decide(
        &[Observation::of("cpu", Quantity::absent()).capacity(8.0)],
        &[Claim::named("small").visibility(1.5).on("pool")],
        &[],
    );
    assert!(
        !absent_below
            .would_change_if
            .contains(&ChangeHint::ObservePressure {
                resource: "cpu".into()
            })
    );

    let above = g.decide(
        &seen,
        &[Claim::named("big").visibility(4.0).on("pool")],
        &[],
    );
    let r_above = above.release_of("pool").expect("pool release");
    // Effective pull = 4 - 2 = 2 -> appetite = 2/3; slope = 1 -> headroom = 1/2.
    let expected = 1.0 + 7.0 * (2.0 / 3.0) * 0.5;
    assert!((r_above.effort - expected).abs() < 1e-12);
    assert_eq!(r_above.appetite, Some(2.0 / 3.0));

    let mut invalid = Governor::new([Actuator::new("pool", "cpu", 1.0, 0.0).overhead(-1.0, 2.0)]);
    let open = invalid.decide(
        &seen,
        &[Claim::named("small").visibility(1.5).on("pool")],
        &[],
    );
    assert!(open.effort_of("pool").unwrap() > 1.0);
}

#[test]
fn physical_ratio_constructors_preserve_absent_on_invalid_inputs() {
    let claim = Claim::named("index")
        .saving_from_durations(50_000_000.0, 1_000_000.0, 100_000_000.0)
        .reusability_from_cadence(10_000_000.0, 500_000_000.0)
        .breadth_from_coverage(25, 100)
        .freshness_from_lag(10, 100)
        .cost_from_work(100_000_000.0, 50_000_000.0)
        .deadline_from_budget(12_000_000.0, 16_000_000.0);

    assert_eq!(claim.future_saving.provenance(), Provenance::Derived);
    assert_eq!(claim.future_saving.get(), Some(0.49));
    assert_eq!(claim.reusability.get(), Some(50.0));
    assert_eq!(claim.breadth.get(), Some(0.25));
    assert_eq!(claim.freshness_risk.get(), Some(0.1));
    assert_eq!(claim.cost.get(), Some(2.0));
    assert_eq!(claim.deadline.get(), Some(0.75));

    let invalid = Claim::named("bad")
        .saving_from_durations(10.0, 5.0, 0.0)
        .reusability_from_cadence(0.0, 10.0)
        .breadth_from_coverage(1, 0)
        .freshness_from_age(-1.0, 10.0)
        .cost_from_work(10.0, 0.0)
        .deadline_from_budget(10.0, f64::NAN);
    assert_eq!(invalid.future_saving.provenance(), Provenance::Absent);
    assert_eq!(invalid.reusability.provenance(), Provenance::Absent);
    assert_eq!(invalid.breadth.provenance(), Provenance::Absent);
    assert_eq!(invalid.freshness_risk.provenance(), Provenance::Absent);
    assert_eq!(invalid.cost.provenance(), Provenance::Absent);
    assert_eq!(invalid.deadline.provenance(), Provenance::Absent);

    let focus = Focus::from_latency(Some("search"), 24_000_000.0, 16_000_000.0);
    assert_eq!(focus.debt, Quantity::derived(0.5));
    let on_time = Focus::from_latency(Some("search"), 10_000_000.0, 16_000_000.0);
    assert_eq!(on_time.debt, Quantity::derived(0.0));

    let stall = Observation::from_stall("cpu", 4, 10_000_000.0, 20_000_000.0);
    assert_eq!(stall.pressure, Quantity::derived(1.0));
    let headroom = Observation::from_headroom("memory", 2.0, 8.0);
    assert_eq!(headroom.pressure, Quantity::derived(0.25));
    assert_eq!(headroom.capacity, Some(8.0));
}

#[test]
fn meter_synthesizes_claims_and_focus_without_constants() {
    let mut cadence = Cadence::new();
    assert_eq!(cadence.duration_center(), None);
    assert_eq!(cadence.duty_cycle(), Quantity::absent());
    cadence.record_duration(2_000_000.0);
    cadence.record_interval(10_000_000.0);
    assert_eq!(cadence.duty_cycle(), Quantity::derived(0.2));

    let mut meter = Meter::new();
    let unobserved_claim = meter.claim_cache("cache", "index", "cold", "warm", "build", 0, 0);
    assert_eq!(
        unobserved_claim.future_saving.provenance(),
        Provenance::Absent
    );
    assert_eq!(
        unobserved_claim.freshness_risk.provenance(),
        Provenance::Absent
    );
    assert_eq!(
        meter.focus_on("search", "warm", 16_000_000.0).debt,
        Quantity::absent()
    );

    meter.observe_run("cold", 100_000_000.0, Some(50_000_000.0));
    meter.observe_run("warm", 2_000_000.0, Some(20_000_000.0));
    meter.observe_run("build", 50_000_000.0, Some(1_000_000_000.0));
    meter.observe_dirty("build", 50, Some(10_000_000.0));

    let claim = meter.claim_cache("cache", "index", "cold", "warm", "build", 1000, 500);
    assert!(claim.future_saving.get().is_some_and(|v| v > 1.0));
    assert_eq!(claim.reusability.get(), Some(50.0));
    assert_eq!(claim.breadth.get(), Some(0.5));
    assert_eq!(claim.freshness_risk.get(), Some(0.05));
    assert_eq!(claim.cost.provenance(), Provenance::Absent);

    let focus_ok = meter.focus_on("search", "warm", 16_000_000.0);
    assert_eq!(focus_ok.debt.get(), Some(0.0));
    meter.observe_run("warm", 32_000_000.0, Some(20_000_000.0));
    let focus_late = meter.focus_on("search", "warm", 16_000_000.0);
    assert_eq!(focus_late.debt.get(), Some(1.0));
}

#[test]
fn projections_prevent_thread_chatter_and_infer_explain_spends() {
    let mut g = Governor::new([Actuator::new("worker", "cpu", 2.0, 0.0)]);
    let open = g.decide(
        &[Observation::measured("cpu", 0.0).capacity(8.0)],
        &[Claim::named("tiny").visibility(0.01).on("worker")],
        &[],
    );
    let r = open.release_of("worker").unwrap();
    // previous is 2.0, effort is slightly above 2.0 (< 0.15 delta) -> deadband keeps 2 threads.
    assert!(r.effort > 2.0 && r.effort < 2.15);
    assert_eq!(r.threads(8), 2);
    assert_eq!(r.budget_bytes(1024), (r.effort * 1024.0).round() as usize);
    assert!(r.cooldown(Duration::from_secs(2)) < Duration::from_secs(1));

    let explained = open.explain_actuator("worker");
    assert_eq!(explained, open.explain("worker", "cpu"));
}

#[test]
fn quantum_sheds_weaker_contender_and_reallocates_stock_to_winner() {
    let mut g = Governor::new([
        Actuator::new("alpha", "memory", 0.0, 0.0).quantum(1.0),
        Actuator::new("beta", "memory", 0.0, 0.0).quantum(1.0),
    ]);
    // Capacity 1.5 cannot fund both above 1.0 (proportional share would give ~0.82 and ~0.68).
    let d = g.decide(
        &[Observation::measured("memory", 0.0).capacity(1.5)],
        &[
            Claim::named("high").visibility(4.0).on("alpha"),
            Claim::named("low").visibility(1.5).on("beta"),
        ],
        &[],
    );
    assert!(d.effort_of("alpha").unwrap() >= 1.0);
    assert_eq!(d.effort_of("beta"), Some(0.0));
    assert!(d.bound_by.contains(&"quantum".to_string()));
    assert!(
        d.release_of("beta")
            .unwrap()
            .bound_by
            .contains(&"quantum".to_string())
    );
}

#[test]
fn elastic_baseline_sheds_quality_smoothly_under_price_and_decay_adapts_beliefs() {
    let mut g = Governor::new([
        Actuator::new("rigid", "gpu", 1.0, 0.0),
        Actuator::new("lod", "gpu", 1.0, 0.0).elastic(0.5),
    ]);
    let calm = g.decide(&[Observation::measured("gpu", 0.0)], &[], &[]);
    assert_eq!(calm.effort_of("rigid"), Some(1.0));
    assert_eq!(calm.effort_of("lod"), Some(1.0));

    // Feed alternating pressures to build heavy belief inertia, then decay and shift.
    for p in [0.0, 0.1, 0.0, 0.1, 0.0, 0.1] {
        g.decide(&[Observation::measured("gpu", p)], &[], &[]);
    }
    g.decay(0.0);
    let busy = g.decide(&[Observation::measured("gpu", 2.0)], &[], &[]);
    // At pressure = 2.0, M/G/1 Pigouvian price = 2p + p^2 = 8.0 -> elastic target = 1 / (1 + 8 * 0.5) = 0.2.
    assert_eq!(busy.effort_of("rigid"), Some(1.0));
    assert!((busy.effort_of("lod").unwrap() - 0.2).abs() < 1e-12);
}

#[test]
fn queue_backpressure_and_progress_cancelability_govern_pipeline_stages() {
    let c_start = Claim::named("job")
        .freshness_risk(2.0)
        .cancelability_from_progress(0, 100);
    let c_nearly_done = Claim::named("job")
        .freshness_risk(2.0)
        .cancelability_from_progress(95, 100);
    assert_eq!(c_start.cancelability.get(), Some(1.0));
    assert!((c_nearly_done.cancelability.get().unwrap() - 0.05).abs() < 1e-12);

    // 2-stage pipeline: decode fills `frame_queue` (+1.0), encode drains `frame_queue` (-1.0).
    let mut pipe = Governor::new([
        Actuator::new("decode", "cpu", 1.0, 0.0).couples("frame_queue", 1.0),
        Actuator::new("encode", "cpu", 1.0, 0.0).couples("frame_queue", -1.0),
    ]);
    // Fast decoder (vis 6.0) feeding slower encoder (vis 1.0) through a 2-slot queue.
    let claims = [
        Claim::named("dec").visibility(6.0).on("decode"),
        Claim::named("enc").visibility(1.0).on("encode"),
    ];

    let empty_q = pipe.decide(
        &[
            Observation::measured("cpu", 0.0).capacity(8.0),
            Observation::from_queue("frame_queue", 0, 2),
        ],
        &claims,
        &[],
    );
    let full_q = pipe.decide(
        &[
            Observation::measured("cpu", 0.0).capacity(8.0),
            Observation::from_queue("frame_queue", 2, 2),
        ],
        &claims,
        &[],
    );
    // When queue is full (0 free slots), Pigouvian coupled backpressure ensures decode <= encode so the queue drains.
    assert!(full_q.effort_of("decode").unwrap() < empty_q.effort_of("decode").unwrap());
    assert!(full_q.effort_of("decode").unwrap() <= full_q.effort_of("encode").unwrap() + 1e-9);
}

#[test]
fn geometric_reserve_and_trajectory_braking_unload_40gb_cache_ahead_of_game_load() {
    let q_gb = 0.25; // 256 MiB hardware burst quantum
    let r_8 = reserve_geometric(8.0, q_gb);
    let r_64 = reserve_geometric(64.0, q_gb);
    let r_512 = reserve_geometric(512.0, q_gb);

    // Absolute buffer grows with sqrt(T), while fraction of RAM shrinks as T^-1/2.
    assert!(r_8 < r_64 && r_64 < r_512);
    assert!((r_64 - 4.0).abs() < 1e-12);
    assert!(r_8 / 8.0 > r_64 / 64.0 && r_64 / 64.0 > r_512 / 512.0);

    let cache_act = Actuator::new("lru_cache", "memory", 40.0, 1.0).stores(0.5, 0.05, 2.0);
    let horizon_s = cache_act.braking_ticks(); // 1 + 1 + 2 = 4.0s
    assert_eq!(horizon_s, 4.0);

    let mut g = Governor::new([cache_act]);
    let claim = [Claim::named("warm_lru")
        .future_saving(1.5)
        .reusability(4.0)
        .on("lru_cache")];

    let mut traj = Trajectory::new();
    // t=0: OS uses 8 GB, 40 GB cache is reclaimable, so 56 GB is available to (cache + free).
    traj.observe(8.0, None);
    traj.observe(8.0, Some(1.0));
    assert_eq!(traj.braking_distance(horizon_s), 0.0);

    let calm_obs = traj.observation("memory", 64.0, 56.0, q_gb, horizon_s);
    // Calm reserve = 4 GB -> 52 GB effective stock >= 40 GB cache.
    assert_eq!(calm_obs.capacity, Some(52.0));
    let d_calm = g.decide(&[calm_obs], &claim, &[]);
    let calm_effort = d_calm.effort_of("lru_cache").unwrap();
    assert!(calm_effort >= 40.0);

    // t=1..2s: Game begins streaming assets at 3.5 GB/s (+0.5 GB/s spike), while 48.5 GB is still available.
    traj.observe(11.0, Some(1.0));
    traj.observe(15.0, Some(1.0));
    assert!(traj.braking_distance(horizon_s) >= 14.0);
    assert!(traj.time_to_exhaustion_ns(49.0).is_some());

    let loading_obs = traj.observation("memory", 64.0, 49.0, q_gb, horizon_s);
    // Reserve (4 GB calm + ~16 GB braking) cuts effective stock below 40 GB while 9 GB free RAM remains!
    assert!(loading_obs.capacity.unwrap() < 40.0);
    let d_loading = g.decide(&[loading_obs], &claim, &[]);
    let loading_effort = d_loading.effort_of("lru_cache").unwrap();
    assert!(loading_effort < calm_effort);
    assert!(d_loading.bound_by.contains(&"memory".to_string()));
}

#[test]
fn cadence_burstiness_and_amdahl_thread_cap_scale_without_constants() {
    let mut metro = Cadence::new();
    metro.record_interval(10_000_000.0);
    metro.record_interval(10_000_000.0);
    metro.record_duration(2_000_000.0);
    metro.record_duration(2_000_000.0);
    assert_eq!(metro.burstiness().get(), Some(0.0));

    let mut bursty = Cadence::new();
    bursty.record_interval(1_000_000.0);
    bursty.record_interval(19_000_000.0);
    bursty.record_duration(1_000_000.0);
    bursty.record_duration(5_000_000.0);
    assert!(bursty.burstiness().get().is_some_and(|b| b > 0.2));

    let mut g = Governor::new([Actuator::new("scan", "cpu", 8.0, 0.0)]);
    let d = g.decide(
        &[Observation::measured("cpu", 0.0).capacity(16.0)],
        &[Claim::named("q").visibility(4.0).on("scan")],
        &[],
    );
    let r = d.release_of("scan").unwrap();
    // 40us work with 40us fork_join -> sqrt(1) = 1 thread, even though effort > 8.
    assert_eq!(r.threads_for_work(16, 40_000.0, 40_000.0), 1);
    // 640us work with 40us fork_join -> sqrt(16) = 4 threads.
    assert_eq!(r.threads_for_work(16, 640_000.0, 40_000.0), 4);
}

#[test]
fn router_switches_between_fast_and_frugal_paths_with_hysteresis_and_stock_gates() {
    let mut g = Governor::new([
        Actuator::new("grep", "cpu", 1.0, 0.0),
        Actuator::new("cache", "memory", 1.0, 0.0),
    ]);
    let mut router = Router::new([
        Variant::new("simd_mmap")
            .switch_cost(2.0)
            .seed_wall(1.0)
            .seed_load("cpu", 4.0)
            .seed_load("memory", 50.0)
            .require_stock("memory", 40.0),
        Variant::new("streaming_read")
            .switch_cost(2.0)
            .seed_wall(2.5)
            .seed_load("cpu", 1.0)
            .seed_load("memory", 1.0),
    ]);

    // 1. Calm host: resources are free -> fast path (`simd_mmap`) wins even at low urgency.
    let obs_calm = [
        Observation::measured("cpu", 0.0).capacity(8.0),
        Observation::measured("memory", 0.0).capacity(100.0),
    ];
    let d_calm = g.decide(&obs_calm, &[], &[]);
    let c1 = router.choose(&d_calm, &obs_calm, 0.1).unwrap();
    assert_eq!(c1.chosen, "simd_mmap");
    assert!(!c1.switched);

    // 2. Mild pressure: frugal is slightly cheaper before switch penalty, but switch_cost=2.0 holds incumbent.
    let mut g_mild = Governor::new([
        Actuator::new("grep", "cpu", 1.0, 0.0),
        Actuator::new("cache", "memory", 1.0, 0.0),
    ]);
    let obs_mild = [
        Observation::measured("cpu", 0.4).capacity(8.0),
        Observation::measured("memory", 0.0).capacity(100.0),
    ];
    let d_mild = g_mild.decide(&obs_mild, &[], &[]);
    let c2 = router.choose(&d_mild, &obs_mild, 0.1).unwrap();
    assert_eq!(c2.chosen, "simd_mmap");
    assert!(!c2.switched);

    // 3. Heavy resource contention + background urgency: resource cost dominates -> switches to `streaming_read`.
    let mut g_busy = Governor::new([
        Actuator::new("grep", "cpu", 1.0, 0.0),
        Actuator::new("cache", "memory", 1.0, 0.0),
    ]);
    let obs_busy = [
        Observation::measured("cpu", 1.5).capacity(8.0),
        Observation::measured("memory", 1.0).capacity(100.0),
    ];
    let d_busy = g_busy.decide(&obs_busy, &[], &[]);
    let c3 = router.choose(&d_busy, &obs_busy, 0.2).unwrap();
    assert_eq!(c3.chosen, "streaming_read");
    assert!(c3.switched);

    // 4. High interactive urgency on CPU-busy host (with ample memory): latency dominates -> switches back to `simd_mmap`.
    let mut g_cpu_busy = Governor::new([
        Actuator::new("grep", "cpu", 1.0, 0.0),
        Actuator::new("cache", "memory", 1.0, 0.0),
    ]);
    let obs_cpu_busy = [
        Observation::measured("cpu", 1.0).capacity(8.0),
        Observation::measured("memory", 0.0).capacity(100.0),
    ];
    let d_cpu_busy = g_cpu_busy.decide(&obs_cpu_busy, &[], &[]);
    let c4 = router.choose(&d_cpu_busy, &obs_cpu_busy, 15.0).unwrap();
    assert_eq!(c4.chosen, "simd_mmap");
    assert!(c4.switched);

    // 5. Tight memory stock (< 40.0 required by `simd_mmap`): `simd_mmap` is disqualified even at high urgency.
    let obs_low_mem = [
        Observation::measured("cpu", 0.0).capacity(8.0),
        Observation::measured("memory", 2.0).capacity(20.0),
    ];
    let c5 = router.choose(&d_cpu_busy, &obs_low_mem, 15.0).unwrap();
    assert_eq!(c5.chosen, "streaming_read");
    assert!(c5.switched);
}

#[test]
fn store_hold_is_scale_invariant_when_stock_is_observed() {
    let claim_gb = [Claim::named("cache").future_saving(2.0).on("lru")];
    let claim_b = [Claim::named("cache").future_saving(2.0).on("lru")];
    let gib = (1024.0_f64).powi(3);

    let mut g_gb = Governor::new([Actuator::new("lru", "memory", 16.0, 0.0).stores(0.0, 0.5, 0.0)]);
    let mut g_b =
        Governor::new([Actuator::new("lru", "memory", 16.0 * gib, 0.0).stores(0.0, 0.5, 0.0)]);

    let d_gb = g_gb.decide(
        &[Observation::measured("memory", 0.5).capacity(64.0)],
        &claim_gb,
        &[],
    );
    let d_b = g_b.decide(
        &[Observation::measured("memory", 0.5).capacity(64.0 * gib)],
        &claim_b,
        &[],
    );

    let price_gb = d_gb.prices.get("memory").unwrap().get().unwrap();
    let price_b = d_b.prices.get("memory").unwrap().get().unwrap();
    assert!((price_gb - price_b).abs() < 1e-12);
    let frac_gb = d_gb.effort_of("lru").unwrap() / 64.0;
    let frac_b = d_b.effort_of("lru").unwrap() / (64.0 * gib);
    assert!((frac_gb - frac_b).abs() < 1e-12);
}

#[test]
fn router_reexplores_stale_variants_after_transient_regression() {
    let mut g = Governor::new([Actuator::new("work", "cpu", 1.0, 0.0)]);
    let obs = [Observation::measured("cpu", 0.0).capacity(8.0)];
    let d = g.decide(&obs, &[], &[]);

    let mut router = Router::new([
        Variant::new("a").seed_wall(1.0),
        Variant::new("b").seed_wall(10.0),
    ])
    .reexplore_after(4);

    for _ in 0..3 {
        let choice = router.choose(&d, &obs, 1.0).unwrap();
        assert_eq!(choice.chosen, "a");
    }
    // On decision 4, variant "b" has been unseen for 4 ticks and gets re-probed.
    let probe = router.choose(&d, &obs, 1.0).unwrap();
    assert_eq!(probe.chosen, "b");
    assert!(probe.switched);

    // If "b" has now become dramatically faster, repeated observations let it reclaim the lead.
    for _ in 0..6 {
        router.observe("b", 0.2, &[]);
    }
    let next = router.choose(&d, &obs, 1.0).unwrap();
    assert_eq!(next.chosen, "b");
}

#[test]
fn coupled_relief_with_caps_converges_cleanly() {
    let mut g = Governor::new([
        Actuator::new("a", "r1", 4.0, 0.0).couples("r2", -0.8),
        Actuator::new("b", "r2", 4.0, 0.0).couples("r1", -0.8),
    ]);
    let obs = [
        Observation::measured("r1", 0.0).capacity(2.0),
        Observation::measured("r2", 0.0).capacity(2.0),
    ];
    let caps = [trg::Cap::new("cap_a", "a", 1.5)];
    let d = g.decide(&obs, &[], &caps);
    assert!(d.effort_of("a").unwrap().is_finite());
    assert!(d.effort_of("b").unwrap().is_finite());
    assert!(d.effort_of("a").unwrap() <= 1.5);
}
