use std::hint::black_box;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use trg::{Actuator, CacheStats, Claim, Focus, Log, Provenance, Router, Variant};
use trg_host::{
    CACHE_LINE_BYTES, ConcurrencyGate, FlightConfig, GovernedHost, HardwareProfile, HostConfig,
    HostSensors, PeerMesh, ProcessSnap, Reclaimable, SIMD_LANE_BYTES, SharedHost, SpeculativeJob,
    SystemSnap, Task, WorkStep, global, govern_paths, item_footprint,
};

#[test]
fn hardware_profile_and_compile_time_helpers_are_sane() {
    const { assert!(CACHE_LINE_BYTES >= 64) };
    const { assert!(SIMD_LANE_BYTES >= 16) };
    assert_eq!(item_footprint::<u64>(10), 80);

    let hw = HardwareProfile::probe();
    assert!(hw.logical_cores >= 1);
    assert!(hw.physical_cores >= 1);
    assert!(hw.cache_line >= 32);
    assert!(hw.fork_join_ns >= 1_000);
    assert!(hw.read_bytes_per_ns() > 0.0);
    assert!(hw.work_bytes_per_thread() >= hw.cache_line);
    assert!(hw.scan_thread_cap() >= 1);
    assert!(hw.worker_wake_cost(100_000.0) > 0.0);
    assert_eq!(hw.worker_wake_cost(0.0), 0.0);
    assert!(hw.memory_quantum_bytes() >= hw.cache_line as u64);
    let gib = 1024u64 * 1024 * 1024;
    let r8 = hw.memory_reserve_bytes(8 * gib);
    let r64 = hw.memory_reserve_bytes(64 * gib);
    let r512 = hw.memory_reserve_bytes(512 * gib);
    assert!(r8 < r64 && r64 < r512);
    assert_eq!(hw.optimal_threads(10.0), 1);
}

#[test]
fn process_and_system_sensors_measure_real_activity_without_faking() {
    let short0 = ProcessSnap::capture();
    let short_t = std::time::Instant::now();
    let mut acc = 1u64;
    while short_t.elapsed() < Duration::from_millis(2) {
        for _ in 0..10_000 {
            acc = acc.wrapping_mul(6364136223846793005).wrapping_add(1);
        }
    }
    black_box(acc);
    let short1 = ProcessSnap::capture();
    let short_delta = short0.delta(&short1);
    assert!(short_delta.wall_ns >= 1_500_000.0);
    if short_delta.cycles.is_some_and(|c| c > 0) {
        assert!(short_delta.cpu_ns.is_some_and(|ns| ns > 0));
    }
    if cfg!(any(windows, unix)) {
        assert!(short_delta.thread_cpu_ns.is_some_and(|ns| ns > 0));
    }

    let t0 = ProcessSnap::capture();
    // Burn >20ms so coarse OS CPU timers (e.g. 15.6ms Windows tick) register CPU time.
    while t0.wall.elapsed() < Duration::from_millis(25) {
        for _ in 0..100_000 {
            acc = acc.wrapping_mul(6364136223846793005).wrapping_add(1);
        }
    }
    black_box(acc);
    let t1 = ProcessSnap::capture();
    let delta = t0.delta(&t1);
    assert!(delta.wall_ns >= 20_000_000.0);
    if let Some(cpu_ns) = delta.cpu_ns {
        assert!(cpu_ns > 0);
    }
    if let Some(cycles) = delta.cycles {
        assert!(cycles > 0);
    }

    let sys = SystemSnap::capture();
    if let (Some(total), Some(avail)) = (sys.mem_total_bytes, sys.mem_avail_bytes) {
        assert!(total > 0);
        assert!(avail <= total);
    }

    let mut sensors = HostSensors::new();
    let hw = HardwareProfile::probe();
    let initial = sensors.observations(hw);
    assert_eq!(initial.len(), 4);
    assert_eq!(initial[0].resource, "cpu");
    assert_eq!(initial[0].capacity, Some(hw.scan_thread_cap() as f64));
    assert_eq!(initial[2].resource, "io");
    assert!(initial[2].capacity.is_some_and(|c| c > 0.0));
    if cfg!(any(windows, target_os = "linux")) {
        assert!(t1.commit_bytes.is_some_and(|b| b > 0));
    }

    sensors.record_delta(2, &delta);
    if delta.cpu_ns.is_some_and(|c| c > 0) {
        assert!(sensors.cpu_stall().is_some());
        let after = sensors.observations(hw);
        assert_eq!(after[0].pressure.provenance(), Provenance::Derived);
    }
}

#[test]
fn governed_host_learns_cost_cadence_couplings_and_stall() {
    let mut host = GovernedHost::new([Actuator::new("search", "cpu", 1.0, 0.0)
        .couples("memory", 0.0)
        .couples("io", 0.0)]);

    let claims = [Claim::named("find").visibility(2.0).on("search")];
    let first = host.decide(&claims, &[]);
    let threads = first.release_of("search").unwrap().threads(4);
    assert!(threads >= 1);

    let span1 = host.begin_work("search", "query", 1);
    let t1 = std::time::Instant::now();
    let mut acc = 1u64;
    while t1.elapsed() < Duration::from_millis(20) {
        for _ in 0..100_000 {
            acc = acc.wrapping_mul(6364136223846793005).wrapping_add(1);
        }
    }
    black_box(acc);
    let delta1 = span1.finish(100);
    assert!(delta1.wall_ns >= 15_000_000.0);

    let mid = host.decide(&claims, &[]);
    assert_eq!(mid.cost_center.get("cpu"), Some(&0.0));

    // A separate op name on the same actuator keeps an independent baseline.
    let cold_span = host.begin_work("search", "cold_scan", 1);
    assert_eq!(cold_span.progress_cancelability(75, 100).get(), Some(0.25));
    let other_focus = Focus::from_latency(Some("ui"), 30_000_000.0, 10_000_000.0);
    let own_focus = Focus::from_latency(Some("search"), 30_000_000.0, 10_000_000.0);
    assert!(cold_span.should_yield(Some(&other_focus)));
    assert!(!cold_span.should_yield(Some(&own_focus)));
    std::thread::sleep(Duration::from_millis(12));
    cold_span.finish(100);
    let after_cold = host.decide(&claims, &[]);
    assert_eq!(after_cold.cost_center.get("cpu"), Some(&0.0));

    std::thread::sleep(Duration::from_millis(3));
    let span2 = host.begin_work("search", "query", 1);
    let mut buf = vec![1u8; 64 * 1024];
    black_box(&mut buf);
    let t2 = std::time::Instant::now();
    while t2.elapsed() < Duration::from_millis(40) {
        for _ in 0..100_000 {
            acc = acc.wrapping_mul(6364136223846793005).wrapping_add(1);
        }
    }
    black_box(acc);
    std::thread::sleep(Duration::from_millis(25));
    let delta2 = span2.finish(100);
    assert!(delta2.wall_ns > delta1.wall_ns);

    let cadence = host.meter.get("query").expect("query cadence recorded");
    assert!(cadence.duration_center().is_some());
    assert!(cadence.interval_center().is_some_and(|i| i >= 20_000_000.0));

    let second = host.decide(&claims, &[]);
    assert!(second.cost_center.get("cpu").is_some_and(|c| *c > 0.0));
    if delta1.cpu_ns.is_some_and(|c| c > 0) {
        assert!(mid.pressure_center.contains_key("cpu"));
        assert!(second.pressure_center.contains_key("cpu"));
        let calm_after =
            host.governor
                .counterfactual(&[trg::Observation::measured("cpu", 0.0)], &claims, &[]);
        assert!(calm_after.effort_of("search").unwrap() < 3.0);
    }

    host.decay(0.5);
    assert!(host.meter.get("query").unwrap().duration_center().is_some());

    host.register_router(
        "scan_mode",
        Router::new([Variant::new("query"), Variant::new("cold_scan")]),
    );
    let explore1 = host
        .choose_variant("scan_mode", &second, &claims[0])
        .unwrap();
    assert_eq!(explore1.chosen, "query");
    let s_q = host.begin_work("search", "query", 1);
    std::thread::sleep(Duration::from_millis(2));
    s_q.finish(10);
    let explore2 = host
        .choose_variant("scan_mode", &second, &claims[0])
        .unwrap();
    assert_eq!(explore2.chosen, "cold_scan");
}

#[test]
fn zero_config_task_and_govern_paths_macro_auto_register_explore_and_route() {
    let mut host = GovernedHost::empty();

    let single = host.run(Task::interactive("fuzzy", "match", 500), |ctx| {
        assert!(ctx.threads >= 1);
        assert_eq!(ctx.units, 500);
        42usize
    });
    assert_eq!(single, 42);

    let mut seen = Vec::new();
    for _ in 0..3 {
        let chosen = govern_paths!(
            host,
            Task::interactive("grep", "file_search", 1_000),
            "fast_simd" => |ctx| {
                let t = std::time::Instant::now();
                let mut x = 1u64;
                while t.elapsed() < Duration::from_millis(2) {
                    x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                }
                black_box(x);
                ctx.variant.clone()
            },
            "slow_stream" => |ctx| {
                let t = std::time::Instant::now();
                let mut x = 1u64;
                while t.elapsed() < Duration::from_millis(10) {
                    x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                }
                black_box(x);
                ctx.variant.clone()
            },
        );
        seen.push(chosen);
    }
    assert_eq!(seen[0], "fast_simd");
    assert_eq!(seen[1], "slow_stream");
    assert_eq!(seen[2], "fast_simd");

    // Export calibration snapshot and warm-start a brand new host: skips exploration on call 1!
    let snap = host.export_calibration();
    assert!(snap.contains("variant file_search fast_simd"));
    let mut warm_host = GovernedHost::empty();
    warm_host.import_calibration(&snap);
    let immediate = govern_paths!(
        warm_host,
        Task::interactive("grep", "file_search", 1_000),
        "fast_simd" => |ctx| ctx.variant.clone(),
        "slow_stream" => |ctx| ctx.variant.clone(),
    );
    assert_eq!(immediate, "fast_simd");
}

#[test]
fn shared_host_runs_concurrent_spans_unlocked_and_settles_cache_hit_rates() {
    let shared = SharedHost::empty();
    std::thread::scope(|s| {
        for i in 0..4 {
            let h = shared.clone();
            s.spawn(move || {
                let res = h.run(Task::interactive("worker", "batch", 200), |ctx| {
                    assert!(ctx.chunk_units(64) >= 1);
                    std::thread::sleep(Duration::from_millis(5));
                    i + 1
                });
                assert_eq!(res, i + 1);
            });
        }
    });
    assert!(!global().export_calibration().contains("invalid"));

    let mut host = GovernedHost::new([Actuator::new("trigram", "cpu", 1.0, 0.0)]);
    host.meter.observe_run("cold_q", 20_000_000.0, None);
    host.meter.observe_run("warm_q", 2_000_000.0, None);
    host.meter.observe_run("build_idx", 9_000_000.0, None);
    let claim = host.meter.claim_cache(
        "tri_cache",
        "trigram",
        "cold_q",
        "warm_q",
        "build_idx",
        100,
        100,
    );
    let initial_d = host.decide(std::slice::from_ref(&claim), &[]);

    // Only 10% hit rate (1 hit, 9 misses) -> realized saving is 10% of asserted -> lowers effort!
    let mut stats = CacheStats::new(100);
    stats.record_hit();
    for _ in 0..9 {
        stats.record_miss();
    }
    let settled = host.settle_cache("tri_cache", &stats, "cold_q", "warm_q", "build_idx");
    assert!(settled.is_some_and(|v| v > 0.1 && v < 0.25));
    let after_d = host.decide(std::slice::from_ref(&claim), &[]);
    assert!(after_d.effort_of("trigram").unwrap() < initial_d.effort_of("trigram").unwrap());
}

#[test]
fn fast_profile_and_snapshot_round_trip() {
    let fast = HardwareProfile::fast();
    assert!(fast.logical_cores >= 1);
    assert!(fast.physical_cores >= 1);
    assert!(fast.cache_line >= 32);

    let snap = fast.to_snapshot();
    let parsed = HardwareProfile::from_snapshot(&snap).expect("parse hardware snapshot");
    assert_eq!(parsed, *fast);
    assert!(HardwareProfile::from_snapshot("invalid line").is_none());
}

#[test]
fn routers_with_identical_variant_names_stay_isolated_and_dropped_spans_clean_up() {
    let mut host = GovernedHost::fast([Actuator::new("a", "cpu", 1.0, 0.0)
        .couples("memory", 0.0)
        .couples("io", 0.0)]);

    // Router 1: "fast" is quick, "frugal" is slow.
    for _ in 0..2 {
        govern_paths!(
            host,
            Task::interactive("a", "router_one", 100),
            "fast" => |_ctx| {
                std::thread::sleep(Duration::from_millis(1));
            },
            "frugal" => |_ctx| {
                std::thread::sleep(Duration::from_millis(10));
            },
        );
    }
    // Router 2 uses the exact same variant names, with reversed timings.
    for _ in 0..2 {
        govern_paths!(
            host,
            Task::interactive("a", "router_two", 100),
            "fast" => |_ctx| {
                std::thread::sleep(Duration::from_millis(10));
            },
            "frugal" => |_ctx| {
                std::thread::sleep(Duration::from_millis(1));
            },
        );
    }

    let r1_fast = host
        .router("router_one")
        .unwrap()
        .variant("fast")
        .unwrap()
        .wall_center()
        .unwrap();
    let r1_frugal = host
        .router("router_one")
        .unwrap()
        .variant("frugal")
        .unwrap()
        .wall_center()
        .unwrap();
    let r2_fast = host
        .router("router_two")
        .unwrap()
        .variant("fast")
        .unwrap()
        .wall_center()
        .unwrap();
    let r2_frugal = host
        .router("router_two")
        .unwrap()
        .variant("frugal")
        .unwrap()
        .wall_center()
        .unwrap();
    assert!(r1_fast < r1_frugal);
    assert!(r2_frugal < r2_fast);

    // Dropping a span early must not break isolation tracking for later spans.
    let shared = SharedHost::fast([Actuator::new("w", "cpu", 1.0, 0.0).couples("memory", 0.0)]);
    {
        let _dropped = shared.start_span("w", "aborted", 1);
    }
    let s1 = shared.start_span("w", "ok", 1);
    let _ = s1.finish(10);
}

struct MockCache {
    name: &'static str,
    bytes: AtomicUsize,
}

impl Reclaimable for MockCache {
    fn id(&self) -> &str {
        self.name
    }

    fn resident_bytes(&self) -> usize {
        self.bytes.load(Ordering::Relaxed)
    }

    fn trim_to(&self, target_bytes: usize) -> usize {
        let prev = self.bytes.load(Ordering::Relaxed);
        let next = prev.min(target_bytes);
        self.bytes.store(next, Ordering::Relaxed);
        prev - next
    }
}

#[test]
fn yield_token_reclaimable_pacer_and_concurrency_gate_enforce_limits() {
    let host = SharedHost::fast([]);
    let token = host.yield_token();
    assert!(!token.should_yield());

    {
        let _focus = host.enter_focus();
        assert!(token.should_yield());
        assert!(token.focus_active());
        // Pacer aborts immediately while interactive focus is held.
        let pacer = host.pacer();
        assert!(!pacer.sleep(Duration::from_secs(5), 1.0));
    }
    assert!(!token.should_yield());

    // Reclaimable trims largest caches down to budget.
    let big = Arc::new(MockCache {
        name: "big_cache",
        bytes: AtomicUsize::new(10_000),
    });
    let small = Arc::new(MockCache {
        name: "small_cache",
        bytes: AtomicUsize::new(2_000),
    });
    host.register_reclaimable(Arc::clone(&big) as Arc<dyn Reclaimable>);
    host.register_reclaimable(Arc::clone(&small) as Arc<dyn Reclaimable>);

    let freed = host.enforce_memory_limit(5_000);
    assert_eq!(freed, 7_000);
    assert_eq!(big.resident_bytes() + small.resident_bytes(), 5_000);

    // ConcurrencyGate dynamically bounds active permits and grows on set_limit.
    let gate = ConcurrencyGate::new(1);
    let p1 = gate.try_acquire().expect("first permit");
    assert!(gate.try_acquire().is_none());
    gate.set_limit(2);
    let p2 = gate.try_acquire().expect("second permit after growth");
    assert!(gate.try_acquire().is_none());
    drop(p1);
    drop(p2);
}

#[test]
fn slack_harvester_prewarms_highest_roi_work_and_yields_to_focus() {
    let host = SharedHost::fast([]);
    let ran_hi = Arc::new(AtomicUsize::new(0));
    let ran_lo = Arc::new(AtomicUsize::new(0));

    let hi_c = Arc::clone(&ran_hi);
    host.submit_speculative(SpeculativeJob::new(
        "prewarm_index",
        Claim::named("prewarm_index")
            .future_saving(4.0)
            .reusability(3.0)
            .cancelability(1.0),
        move |tok| {
            assert!(!tok.should_yield());
            let step = hi_c.fetch_add(1, Ordering::Relaxed) + 1;
            if step < 2 {
                WorkStep::More {
                    completed_units: 50,
                }
            } else {
                WorkStep::Done {
                    completed_units: 50,
                }
            }
        },
    ));

    let lo_c = Arc::clone(&ran_lo);
    host.submit_speculative(SpeculativeJob::new(
        "low_priority_compact",
        Claim::named("low_priority_compact")
            .future_saving(0.5)
            .cancelability(1.0),
        move |_tok| {
            lo_c.fetch_add(1, Ordering::Relaxed);
            WorkStep::Done {
                completed_units: 10,
            }
        },
    ));

    // Interactive focus completely blocks background slack harvesting.
    {
        let _focus = host.enter_focus();
        assert!(host.harvest_slack_once().is_none());
        assert_eq!(ran_hi.load(Ordering::Relaxed), 0);
    }

    // Idle slack picks the highest-ROI speculative job first.
    let first = host.harvest_slack_once().expect("harvested high-ROI slice");
    assert_eq!(first.job_id, "prewarm_index");
    assert!(!first.finished);

    // Managed background worker finishes remaining slices cleanly.
    let worker = host.spawn_slack_worker(Duration::from_millis(2));
    let start = std::time::Instant::now();
    while host.pending_speculative() > 0 && start.elapsed() < Duration::from_secs(2) {
        std::thread::sleep(Duration::from_millis(5));
    }
    worker.stop();
    assert_eq!(host.pending_speculative(), 0);
    assert_eq!(ran_hi.load(Ordering::Relaxed), 2);
    assert_eq!(ran_lo.load(Ordering::Relaxed), 1);
}

#[test]
fn artifact_slot_auto_settles_hits_and_misses_to_close_speculative_loop() {
    let host = SharedHost::fast([Actuator::new("bg", "cpu", 1.0, 0.0)]);
    let claim_hit = Claim::named("useful_prewarm").future_saving(4.0).on("bg");
    let claim_miss = Claim::named("wasted_prewarm").future_saving(4.0).on("bg");
    let _ = host.decide(&[claim_hit.clone(), claim_miss.clone()], &[]);

    let useful = host.artifact_slot::<Vec<u8>>("useful_prewarm", 4.0);
    let wasted = host.artifact_slot::<Vec<u8>>("wasted_prewarm", 4.0);

    useful.store(vec![1, 2, 3]);
    assert!(useful.is_ready());
    assert_eq!(useful.take(), Some(vec![1, 2, 3]));
    assert_eq!(useful.stats(), (1, 0));

    wasted.store(vec![9, 9]);
    wasted.invalidate();
    assert_eq!(wasted.stats(), (0, 1));

    let after = host.decide(&[claim_hit, claim_miss], &[]);
    assert_eq!(after.fidelity.get("useful_prewarm"), Some(&1.0));
    assert_eq!(after.fidelity.get("wasted_prewarm"), Some(&0.0));
}

#[test]
fn peer_mesh_propagates_focus_between_independent_instances() {
    let mesh_path =
        std::env::temp_dir().join(format!("governor-test-mesh-{}.bin", std::process::id()));
    let _ = std::fs::remove_file(&mesh_path);

    let peer_a = PeerMesh::join_at(&mesh_path, 101).expect("join peer A");
    let peer_b = PeerMesh::join_at(&mesh_path, 102).expect("join peer B");

    assert!(!peer_b.peer_focus_active());
    peer_a.publish(true, false, 4096);
    let summary = peer_b.summary();
    assert_eq!(summary.active_peers, 1);
    assert!(summary.peer_focus_active);
    assert_eq!(summary.peer_reclaimable_bytes, 4096);

    peer_a.publish(false, false, 0);
    assert!(!peer_b.peer_focus_active());

    drop(peer_a);
    drop(peer_b);
    let _ = std::fs::remove_file(&mesh_path);
}

#[test]
fn host_config_runs_closed_loop_calibration_and_binary_incident_dump() {
    let base = std::env::temp_dir().join(format!("governor-closed-loop-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let cal_path = base.join("calibration.txt");
    let inc_dir = base.join("incidents");

    let host = HostConfig::new()
        .fast_startup()
        .flight_recorder(Some(FlightConfig {
            max_frames: 64,
            keyframe_interval: 8,
            pressure_deadband: 0.01,
            effort_swing_trigger: 0.25,
            max_incidents: 16,
        }))
        .incident_dir(&inc_dir)
        .calibration_path(&cal_path)
        .build([
            Actuator::new("search", "cpu", 1.0, 0.0),
            Actuator::new("indexer", "cpu", 1.0, 0.0),
        ]);

    let claim = [Claim::named("find").visibility(2.0).on("search")];
    for _ in 0..10 {
        host.decide(&claim, &[]);
    }
    let focus = Focus::on("search", 2.0);
    host.decide_focus(&claim, &[], Some(&focus));

    // Binary flight recorder decodes back to a replayable Log and wrote an incident file.
    let bin = host.flight_recorder_binary();
    let decoded = Log::decode_compact(&bin).expect("decode incident binary");
    assert!(!decoded.is_empty());
    assert!(host.flight_summary_json().contains("FocusDebt"));
    assert!(
        std::fs::read_dir(&inc_dir)
            .expect("incident dir")
            .flatten()
            .any(|e| e.path().extension().and_then(|s| s.to_str()) == Some("trgl"))
    );

    // Calibration round-trips cleanly through disk for warm restart.
    host.save_calibration(&cal_path).expect("save calibration");
    let reloaded = HostConfig::new()
        .fast_startup()
        .calibration_path(&cal_path)
        .build([]);
    assert!(reloaded.export_calibration().contains("hw "));

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn hybrid_core_profile_snapshot_and_storage_io_and_custom_sensor_source() {
    let hw = HardwareProfile::fast();
    assert!(hw.performance_cores >= 1);
    assert_eq!(
        hw.performance_cores + hw.efficiency_cores,
        hw.physical_cores
    );
    assert!(hw.cores_per_llc_domain >= 1);
    assert!(hw.background_thread_cap() >= 1);
    let snap = hw.to_snapshot();
    let parsed = HardwareProfile::from_snapshot(&snap).expect("round-trip hybrid snapshot");
    assert_eq!(parsed, *hw);

    // Custom SensorSource feeds arbitrary resources (e.g. "gpu") directly into SharedHost::decide.
    struct GpuSensor;
    impl trg_host::SensorSource for GpuSensor {
        fn name(&self) -> &str {
            "gpu_sensor"
        }
        fn sample(&self) -> Vec<trg::Observation> {
            vec![trg::Observation::measured("gpu", 2.0).capacity(8.0)]
        }
    }
    let host = HostConfig::new()
        .fast_startup()
        .sensor_source(Arc::new(GpuSensor))
        .build([Actuator::new("render", "gpu", 2.0, 0.0)]);
    let d = host.decide(&[Claim::named("frame").visibility(2.0).on("render")], &[]);
    assert_eq!(d.pressure_center.get("gpu"), Some(&2.0));

    // Normal 500 MB/s storage read should not look 100x stalled like DRAM-bandwidth comparison did.
    let mut sensors = trg_host::HostSensors::with_initial_stall(None);
    let delta = trg_host::ProcessDelta {
        wall_ns: 10_000_000.0,
        cpu_ns: Some(1_000_000),
        thread_cpu_ns: Some(1_000_000),
        io_read_bytes: Some(5 * 1024 * 1024),
        io_write_bytes: Some(0),
        ..trg_host::ProcessDelta::default()
    };
    sensors.record_delta(1, &delta);
    assert!(
        sensors.io_stall().unwrap() < 2.0,
        "storage I/O falsely looked stalled: {:?}",
        sensors.io_stall()
    );
}

#[test]
fn reclaimable_dropping_artifact_slot_never_deadlocks_and_fires_on_reclaim() {
    use std::sync::Mutex;

    struct SlotCache {
        slot: Mutex<Option<Arc<trg_host::ArtifactSlot<Vec<u8>>>>>,
        bytes: AtomicUsize,
    }
    impl Reclaimable for SlotCache {
        fn id(&self) -> &str {
            "slot_cache"
        }
        fn resident_bytes(&self) -> usize {
            self.bytes.load(Ordering::Relaxed)
        }
        fn trim_to(&self, target: usize) -> usize {
            let cur = self.bytes.swap(target, Ordering::Relaxed);
            // Dropping the unused ArtifactSlot calls `host.settle()` reentrantly.
            let _ = self.slot.lock().unwrap().take();
            cur.saturating_sub(target)
        }
    }

    let purged = Arc::new(AtomicUsize::new(0));
    let purged_hook = Arc::clone(&purged);
    let host = HostConfig::new()
        .fast_startup()
        .on_reclaim(Arc::new(move |freed| {
            purged_hook.fetch_add(freed, Ordering::Relaxed);
        }))
        .build([]);
    let slot = host.artifact_slot::<Vec<u8>>("warm_idx", 2.0);
    slot.store(vec![7u8; 4096]);
    let cache = Arc::new(SlotCache {
        slot: Mutex::new(Some(slot)),
        bytes: AtomicUsize::new(4096),
    });
    host.register_reclaimable(cache);

    let freed = host.enforce_memory_limit(0);
    assert_eq!(freed, 4096);
    assert_eq!(purged.load(Ordering::Relaxed), 4096);
}

#[test]
fn peer_mesh_avoids_windows_pid_mod4_collisions_and_pacer_and_calibration_edge_cases() {
    let path = std::env::temp_dir().join(format!("trg-peer-collision-{}.bin", std::process::id()));
    let _ = std::fs::remove_file(&path);

    let p1 = PeerMesh::join_at(&path, 100).expect("p1");
    let p2 = PeerMesh::join_at(&path, 132).expect("p2");
    let p3 = PeerMesh::join_at(&path, 164).expect("p3");
    p1.publish(true, false, 1024);
    p2.publish(false, true, 2048);

    let sum = p3.summary();
    assert_eq!(sum.active_peers, 2);
    assert!(sum.peer_focus_active);
    assert!(sum.peer_memory_critical);
    assert_eq!(sum.peer_reclaimable_bytes, 3072);

    drop(p2);
    let after_drop = p3.summary();
    assert_eq!(after_drop.active_peers, 1);
    assert!(after_drop.peer_focus_active);

    let _ = std::fs::remove_file(&path);

    // Pacer never panics on huge Duration::MAX overflow.
    let host = SharedHost::fast([]);
    let pacer = host.pacer();
    assert!(!pacer.sleep(Duration::from_secs(u64::MAX / 2), 1e-6));

    // Calibration export/import preserves names containing spaces.
    let mut local = GovernedHost::fast([]);
    local.set_op_baseline_unit_ns("my actuator", "my op=1", 42.5);
    let exported = local.export_calibration();
    let mut reloaded = GovernedHost::fast([]);
    reloaded.import_calibration(&exported);
    assert!(reloaded.export_calibration().contains("my%20actuator"));

    // ProcessSnap::capture_pid works on self and returns None for PID 0.
    assert!(ProcessSnap::capture_pid(0).is_none());
    let self_snap = ProcessSnap::capture_pid(std::process::id()).expect("self pid snap");
    assert!(self_snap.rss_bytes.is_some());
}

#[test]
fn slack_worker_survives_panicking_speculative_job_and_concurrency_gate_wakes() {
    let host = SharedHost::fast([]);
    let ran_after_panic = Arc::new(AtomicUsize::new(0));
    let flag = Arc::clone(&ran_after_panic);

    host.submit_speculative(SpeculativeJob::new(
        "boom",
        Claim::named("boom").future_saving(10.0),
        |_| panic!("simulated job panic"),
    ));
    host.submit_speculative(SpeculativeJob::new(
        "healthy",
        Claim::named("healthy").future_saving(2.0),
        move |_| {
            flag.fetch_add(1, Ordering::Relaxed);
            WorkStep::Done { completed_units: 1 }
        },
    ));

    let worker = host.spawn_slack_worker(Duration::from_millis(2));
    let t0 = std::time::Instant::now();
    while ran_after_panic.load(Ordering::Relaxed) == 0 && t0.elapsed() < Duration::from_secs(2) {
        std::thread::sleep(Duration::from_millis(5));
    }
    worker.stop();
    assert_eq!(ran_after_panic.load(Ordering::Relaxed), 1);

    // ConcurrencyGate::set_limit reliably wakes blocked waiter and acquire_timeout works.
    let gate = ConcurrencyGate::new(1);
    let _held = gate.acquire();
    assert!(gate.acquire_timeout(Duration::from_millis(5)).is_none());
    let g2 = Arc::clone(&gate);
    let waiter = std::thread::spawn(move || g2.acquire_timeout(Duration::from_secs(2)).is_some());
    std::thread::sleep(Duration::from_millis(15));
    gate.set_limit(2);
    assert!(waiter.join().unwrap());
}

#[test]
fn dynamic_qos_routing_adapts_to_power_urgency_and_evacuates_fault_storms() {
    use trg::{Observation, Router, Variant};
    use trg_host::{PriorityClass, current_thread_qos};

    let mut host = GovernedHost::fast([Actuator::new("bg", "cpu", 1.0, 0.0).couples("power", 0.5)]);
    let claim_bg = Claim::named("index").future_saving(0.2).on("bg");
    let claim_ui = Claim::named("search").visibility(4.0).on("bg");

    // On idle AC (power=0), interactive chooses Interactive and urgent background chooses Normal.
    let ac_obs = [
        Observation::measured("cpu", 0.0).capacity(8.0),
        Observation::measured("power", 0.0),
    ];
    let ac_dec = host
        .governor
        .decide(&ac_obs, std::slice::from_ref(&claim_ui), &[]);
    let ui_qos = host.choose_qos("search_op", true, &ac_dec, &ac_obs, &claim_ui);
    assert_eq!(ui_qos, PriorityClass::Interactive);

    let bg_ac_dec = host
        .governor
        .decide(&ac_obs, std::slice::from_ref(&claim_bg), &[]);
    let bg_ac_qos = host.choose_qos("index_op", false, &bg_ac_dec, &ac_obs, &claim_bg);
    assert_eq!(bg_ac_qos, PriorityClass::Normal);

    // Under confirmed battery/thermal stress (2 readings confirm regime shift past Huber outlier gate),
    // background shifts to Efficient or Idle and coupled Lagrangian throttles bg effort.
    let bat_obs = [
        Observation::measured("cpu", 0.0).capacity(8.0),
        Observation::measured("power", 3.0),
    ];
    let _ = host
        .governor
        .decide(&bat_obs, std::slice::from_ref(&claim_bg), &[]);
    let bat_dec = host
        .governor
        .decide(&bat_obs, std::slice::from_ref(&claim_bg), &[]);
    let bg_bat_qos = host.choose_qos("index_op", false, &bat_dec, &bat_obs, &claim_bg);
    assert!(
        matches!(bg_bat_qos, PriorityClass::Efficient | PriorityClass::Idle),
        "expected Efficient/Idle on battery, got {bg_bat_qos:?}"
    );

    // Coupled Lagrangian check: power pressure directly throttles bg actuator even with cpu=0.
    assert!(bat_dec.effort_of("bg").unwrap() < bg_ac_dec.effort_of("bg").unwrap());

    // Self-correction: if OS Efficient/Idle causes page-fault thrashing or Race-to-Sleep energy blowup,
    // closed-loop telemetry automatically evacuates back to Normal!
    let mut r = Router::new([
        Variant::new("normal")
            .seed_wall(1.0)
            .seed_load("power", 1.2),
        Variant::new("efficient")
            .seed_wall(1.4)
            .seed_load("power", 0.5),
        Variant::new("idle").seed_wall(2.0).seed_load("power", 0.45),
    ])
    .exploration_beta(0.0);
    for _ in 0..4 {
        r.observe_with_faults("efficient", 3.5, &[("power", 2.5)], 15.0);
        r.observe_with_faults("idle", 5.0, &[("power", 3.0)], 20.0);
    }
    host.register_router("__qos::faulty_op", r);
    let rescued = host.choose_qos("faulty_op", false, &bat_dec, &bat_obs, &claim_bg);
    assert_eq!(rescued, PriorityClass::Normal);

    // Explicit Task::qos applies inside SharedHost::run and restores cleanly on exit.
    let shared = SharedHost::fast([]);
    assert_eq!(current_thread_qos(), PriorityClass::Normal);
    let observed_inside = shared.run(
        Task::background("bg", "pinned_op", 10).qos(PriorityClass::Efficient),
        |ctx| {
            assert_eq!(ctx.qos, PriorityClass::Efficient);
            current_thread_qos()
        },
    );
    assert_eq!(observed_inside, PriorityClass::Efficient);
    assert_eq!(current_thread_qos(), PriorityClass::Normal);
}

#[test]
fn policy_slo_traces_par_chunks_unified_span_and_autosave_calibration() {
    use std::sync::Mutex;
    use trg_host::{
        Budget, DecisionTrace, Host, Policy, PolicyPreset, Reason, WorkClass, current_thread_qos,
    };

    let base = std::env::temp_dir().join(format!("trg-phase2b-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base);
    let cal_path = base.join("auto_cal.txt");

    let traces: Arc<Mutex<Vec<DecisionTrace>>> = Arc::new(Mutex::new(Vec::new()));
    let traces_hook = Arc::clone(&traces);

    {
        let policy = Policy::from_preset(PolicyPreset::Interactive).with_budget(
            Budget::new()
                .p95_ns(16_000_000.0)
                .max_power_watts(25.0)
                .thermal_ceiling_c(85.0),
        );
        let host = HostConfig::new()
            .fast_startup()
            .policy(policy)
            .calibration_path(&cal_path)
            .auto_save_calibration(true)
            .on_trace(Arc::new(move |tr| {
                traces_hook.lock().unwrap().push(tr.clone());
            }))
            .build([]);

        assert_eq!(host.policy(), policy);

        // Unified Span supports should_yield and progress_cancelability.
        let span = host.start_span("bg", "scan", 2);
        assert_eq!(span.progress_cancelability(25, 100).get(), Some(0.75));
        let other_focus = Focus::from_latency(Some("ui"), 20_000_000.0, 5_000_000.0);
        assert!(span.should_yield(Some(&other_focus)));
        let _ = span.finish(100);

        // Task with SLO + WorkClass emits structured reasons and invokes on_trace unlocked.
        let res = host.run(
            Task::interactive("search", "query_slo", 200)
                .slo(Duration::from_millis(16))
                .work_class(WorkClass::MemoryBandwidth),
            |ctx| {
                assert!(!ctx.reasons.is_empty());
                assert!(ctx.budget_bytes(64) > 0);
                assert!(ctx.cooldown(Duration::from_millis(10)) < Duration::MAX);
                ctx.threads
            },
        );
        assert!(res >= 1);

        // par_chunks processes every item and propagates QoS + YieldToken to worker threads.
        let data: Vec<usize> = (1..=512).collect();
        let sum = AtomicUsize::new(0);
        let saw_qos = AtomicUsize::new(0);
        host.par_chunks(
            Task::background("worker", "par_sum", data.len())
                .qos(trg_host::PriorityClass::Efficient),
            &data,
            |chunk, tok| {
                assert!(!tok.should_yield());
                if current_thread_qos() == trg_host::PriorityClass::Efficient {
                    saw_qos.fetch_add(1, Ordering::Relaxed);
                }
                let local: usize = chunk.iter().sum();
                sum.fetch_add(local, Ordering::Relaxed);
            },
        );
        assert_eq!(sum.load(Ordering::Relaxed), 512 * 513 / 2);
        assert!(saw_qos.load(Ordering::Relaxed) >= 1);

        // Switching to Efficiency raises power weight and lowers urgency weight.
        let eff = Policy::from_preset(PolicyPreset::Efficiency);
        host.set_policy(eff);
        let active = host.policy();
        assert!(active.power_weight > active.urgency_weight);
    }

    // Last Host clone dropped -> auto_save_calibration wrote the snapshot cleanly.
    let saved = std::fs::read_to_string(&cal_path).expect("auto-saved calibration");
    assert!(saved.contains("hw "));
    assert!(saved.contains("usl "));

    let captured = traces.lock().unwrap();
    assert!(captured.len() >= 2);
    assert!(captured[0].to_string().contains("search::query_slo"));
    assert!(
        captured[0]
            .reasons
            .iter()
            .all(|r| !matches!(r, Reason::EffortFloor))
    );

    // Reloading calibration preserves USL + I/O bandwidth snapshots.
    let reloaded = Host::fast([]);
    reloaded
        .load_calibration(&cal_path)
        .expect("load calibration");
    assert!(reloaded.export_calibration().contains("usl "));

    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn peer_mesh_publishes_reclaimable_and_thread_demand_and_signals_yield_without_slack_worker() {
    let mesh_path = std::env::temp_dir().join(format!("trg-p2b-mesh-{}.bin", std::process::id()));
    let _ = std::fs::remove_file(&mesh_path);
    let peer_a = PeerMesh::join_at(&mesh_path, 201).expect("join peer A");
    let peer_b = PeerMesh::join_at(&mesh_path, 202).expect("join peer B");
    let host_a = HostConfig::new()
        .fast_startup()
        .with_peer_mesh(peer_a)
        .build([]);
    let host_b = HostConfig::new()
        .fast_startup()
        .with_peer_mesh(peer_b)
        .build([]);

    let cache = Arc::new(MockCache {
        name: "shared_idx",
        bytes: AtomicUsize::new(65_536),
    });
    host_a.register_reclaimable(cache);

    let span_a = host_a.start_span("worker", "busy_op", 3);
    let sum_on_b = host_b.peer_summary().expect("peer summary");
    assert!(sum_on_b.peer_reclaimable_bytes >= 65_536);
    assert!(sum_on_b.peer_thread_demand >= 3);

    // Peer focus propagates to YieldToken without running SlackWorker.
    let tok_b = host_b.yield_token();
    {
        let _focus_a = host_a.enter_focus();
        let mut yielded = false;
        for _ in 0..128 {
            if tok_b.should_yield() {
                yielded = true;
                break;
            }
        }
        assert!(
            yielded,
            "YieldToken should observe peer focus without SlackWorker"
        );
    }
    let _ = span_a.finish(10);
    drop(host_a);
    drop(host_b);
    let _ = std::fs::remove_file(&mesh_path);
}

struct CountingSensor {
    calls: Arc<AtomicUsize>,
}

impl trg_host::SensorSource for CountingSensor {
    fn name(&self) -> &str {
        "counting_sensor"
    }

    fn sample(&self) -> Vec<trg::Observation> {
        self.calls.fetch_add(1, Ordering::Relaxed);
        vec![trg::Observation::measured("gpu", 0.1)]
    }
}

#[test]
fn sensor_ttl_cache_and_sub_ms_sampling_stride_cut_hot_path_overhead() {
    let calls = Arc::new(AtomicUsize::new(0));
    let host = HostConfig::new()
        .fast_startup()
        .sensor_ttl(Duration::from_millis(200))
        .sensor_source(Arc::new(CountingSensor {
            calls: Arc::clone(&calls),
        }))
        .build([]);

    for _ in 0..100 {
        let _ = host.run(Task::interactive("hot", "micro_op", 1), |ctx| ctx.threads);
    }
    let cached_polls = calls.load(Ordering::Relaxed);
    assert!(
        cached_polls <= 3,
        "TTL cache should collapse 100 rapid calls into <=3 sensor polls, got {cached_polls}"
    );

    // Explicit refresh busts cache immediately.
    let _ = host.refresh_sensors();
    assert!(calls.load(Ordering::Relaxed) > cached_polls);

    // Disabling TTL polls fresh on every call.
    host.set_sensor_ttl(Duration::ZERO);
    let before = calls.load(Ordering::Relaxed);
    for _ in 0..5 {
        let _ = host.run(Task::interactive("hot", "micro_op", 1), |ctx| ctx.threads);
    }
    assert_eq!(calls.load(Ordering::Relaxed) - before, 5);
}

#[test]
fn measured_e_core_speed_ratio_and_snapshot_roundtrip() {
    let hw = HardwareProfile::probe();
    assert!(
        hw.e_core_speed_ratio.is_finite()
            && hw.e_core_speed_ratio >= 0.15
            && hw.e_core_speed_ratio <= 1.0,
        "measured e_core_speed_ratio out of bounds: {}",
        hw.e_core_speed_ratio
    );
    if hw.efficiency_cores > 0 {
        assert!(hw.barrier_e_core_breakeven() >= 1);
    } else {
        assert_eq!(hw.barrier_e_core_breakeven(), 0);
    }
    let snap = hw.to_snapshot();
    let parsed = HardwareProfile::from_snapshot(&snap).expect("parse hardware snapshot");
    assert!((parsed.e_core_speed_ratio - hw.e_core_speed_ratio).abs() < 1e-6);
}

#[test]
fn elastic_tier_router_adapts_to_slo_policy_and_rejects_harmful_spillover() {
    use trg::{Observation, Policy, PolicyPreset, Resource, Router, Variant};
    use trg_host::WorkClass;

    let hybrid: &'static HardwareProfile = Box::leak(Box::new(HardwareProfile {
        logical_cores: 20,
        physical_cores: 14,
        performance_cores: 6,
        efficiency_cores: 8,
        cores_per_llc_domain: 14,
        cache_line: 64,
        l2_bytes: 1 << 20,
        llc_bytes: 24 << 20,
        numa_nodes: 1,
        clock_hz: 3.0e9,
        mem_latency_ns: 70.0,
        fork_join_ns: 15_000,
        bandwidth_knee: 4,
        peak_read_bytes_per_ns: 48.0,
        e_core_speed_ratio: 0.5,
    }));

    let mut host = GovernedHost::with_profile([Actuator::new("search", "cpu", 1.0, 0.25)], hybrid);
    host.set_policy(Policy::from_preset(PolicyPreset::Interactive));

    // Seed an observed workload where p_cores takes 6ms (1.0x wall, 1.0x cycles) and
    // all_cores speeds up to 3.7ms (0.62x wall) at +80% cycle cost (1.8x CPU, 1.45x POWER).
    let mut r = Router::new([
        Variant::new("p_cores").switch_cost(0.10),
        Variant::new("all_cores").switch_cost(0.10),
    ])
    .exploration_beta(0.0);
    for _ in 0..4 {
        r.observe(
            "p_cores",
            1.0,
            &[(Resource::CPU, 1.0), (Resource::POWER, 1.0)],
        );
        r.observe(
            "all_cores",
            0.62,
            &[(Resource::CPU, 1.80), (Resource::POWER, 1.45)],
        );
    }
    host.register_router("__tier::elastic_search", r);
    host.import_calibration("tier_wall_ns __tier::elastic_search 6000000\n");

    let idle_obs = [
        Observation::measured("cpu", 0.0).capacity(20.0),
        Observation::measured("power", 0.0),
    ];
    let claim = Claim::named("search").visibility(4.0).on("search");
    let dec = host
        .governor
        .decide(&idle_obs, std::slice::from_ref(&claim), &[]);

    // 1. Loose 16ms SLO: p_cores (6ms) easily clears budget -> stays on p_cores to save cycles.
    let (tier_loose, _) =
        host.choose_tier("elastic_search", 1, Some(16_000_000.0), &dec, &idle_obs);
    assert_eq!(tier_loose, "p_cores");

    // 2. Tight 4.5ms SLO: p_cores (6ms) misses budget -> unlocks all_cores with zero oscillation.
    let mut all_count = 0usize;
    for _ in 0..10 {
        let (tier, _) = host.choose_tier("elastic_search", 1, Some(4_500_000.0), &dec, &idle_obs);
        if tier == "all_cores" {
            all_count += 1;
        }
    }
    assert_eq!(
        all_count, 10,
        "tight SLO must hold all_cores without oscillating"
    );

    // 3. Efficiency policy overrides tight SLO to protect cycles & battery.
    host.set_policy(Policy::from_preset(PolicyPreset::Efficiency));
    let (tier_eff, _) = host.choose_tier("elastic_search", 1, Some(4_500_000.0), &dec, &idle_obs);
    assert_eq!(tier_eff, "p_cores");

    // 4. Barrier-straggler workload: all_cores is SLOWER (1.25x wall) AND burns 1.6x cycles.
    // Even under Interactive with an impossible 1ms SLO, TRG rejects harmful E-core spillover.
    host.set_policy(Policy::from_preset(PolicyPreset::Interactive));
    let mut barrier_r = Router::new([
        Variant::new("p_cores").switch_cost(0.10),
        Variant::new("all_cores").switch_cost(0.10),
    ])
    .exploration_beta(0.0);
    for _ in 0..4 {
        barrier_r.observe(
            "p_cores",
            1.0,
            &[(Resource::CPU, 1.0), (Resource::POWER, 1.0)],
        );
        barrier_r.observe(
            "all_cores",
            1.25,
            &[(Resource::CPU, 1.60), (Resource::POWER, 1.35)],
        );
    }
    host.register_router("__tier::barrier_op", barrier_r);
    host.import_calibration("tier_wall_ns __tier::barrier_op 6000000\n");

    let (tier_barrier, _) = host.choose_tier("barrier_op", 1, Some(1_000_000.0), &dec, &idle_obs);
    assert_eq!(
        tier_barrier, "p_cores",
        "strictly Pareto-dominated E-core barrier spillover must be rejected"
    );

    // 5. End-to-end GovernedHost::run with WorkClass::Elastic dispatches <=6T on p_cores and >6T on all_cores.
    let threads_loose = host.run(
        Task::interactive("search", "elastic_search", 1)
            .work_class(WorkClass::Elastic)
            .slo(Duration::from_millis(16)),
        |ctx| {
            assert_eq!(ctx.variant, "p_cores");
            std::thread::scope(|s| {
                for _ in 0..ctx.threads {
                    s.spawn(|| {
                        let t0 = std::time::Instant::now();
                        let mut acc = 0u64;
                        while t0.elapsed() < Duration::from_millis(6) {
                            acc = acc.wrapping_add(1);
                            std::hint::black_box(acc);
                        }
                    });
                }
            });
            ctx.threads
        },
    );
    assert!(
        threads_loose <= 6,
        "p_cores tier must cap at 6 P-cores, got {threads_loose}"
    );

    let threads_tight = host.run(
        Task::interactive("search", "elastic_search", 1)
            .work_class(WorkClass::Elastic)
            .slo(Duration::from_millis(4)),
        |ctx| {
            assert_eq!(ctx.variant, "all_cores");
            ctx.threads
        },
    );
    assert!(
        threads_tight > 6 && threads_tight <= 20,
        "all_cores tier should unlock >6 threads under 4ms SLO, got {threads_tight}"
    );
}

#[test]
fn race_to_sleep_rejects_e_cores_when_static_power_dominates() {
    use trg::{Observation, Policy, PolicyPreset, Resource, Router, Variant};
    use trg_host::PriorityClass;

    let mut host = GovernedHost::fast([Actuator::new("bg", "cpu", 1.0, 0.0).couples("power", 0.5)]);
    host.set_policy(Policy::from_preset(PolicyPreset::Efficiency));
    let claim_bg = Claim::named("bg_work").future_saving(0.3).on("bg");
    let bat_obs = [
        Observation::measured("cpu", 0.0).capacity(8.0),
        Observation::measured("power", 2.5),
    ];
    let _ = host
        .governor
        .decide(&bat_obs, std::slice::from_ref(&claim_bg), &[]);
    let bat_dec = host
        .governor
        .decide(&bat_obs, std::slice::from_ref(&claim_bg), &[]);

    // High static platform draw: E-cores take 2.2x wall time and burn 1.55x MORE total Joules.
    let mut r = Router::new([
        Variant::new("normal").switch_cost(0.15),
        Variant::new("efficient").switch_cost(0.15),
        Variant::new("idle").switch_cost(0.15),
    ])
    .exploration_beta(0.0);
    for _ in 0..4 {
        r.observe(
            "normal",
            1.0,
            &[(Resource::POWER, 1.0), (Resource::CPU, 1.0)],
        );
        r.observe(
            "efficient",
            2.2,
            &[(Resource::POWER, 1.55), (Resource::CPU, 1.1)],
        );
        r.observe("idle", 3.0, &[(Resource::POWER, 2.0), (Resource::CPU, 1.2)]);
    }
    host.register_router("__qos::rts_op", r);

    let qos = host.choose_qos("rts_op", false, &bat_dec, &bat_obs, &claim_bg);
    assert_eq!(
        qos,
        PriorityClass::Normal,
        "Race-to-Sleep must choose Normal when E-cores burn more total energy"
    );
}

#[test]
fn idle_actuator_caps_preserve_baseline_and_flush_calibration_writes_immediately() {
    use trg::{Policy, PolicyPreset, Resource};
    use trg_host::WorkClass;

    let cal_path = std::env::temp_dir().join(format!(
        "trg-flush-cal-{}-{}.txt",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let _ = std::fs::remove_file(&cal_path);

    let host = HostConfig::new()
        .fast_startup()
        .policy(Policy::from_preset(PolicyPreset::Interactive))
        .calibration_path(&cal_path)
        .auto_save_calibration(true)
        .build([
            Actuator::new("search", Resource::CPU, 6.0, 0.25),
            Actuator::new("scan", Resource::CPU, 2.0, 0.25),
        ]);

    // Running "scan" first idle-caps "search" to 0.0 during scan's decide.
    let _ = host.run(Task::background("scan", "walk", 10), |ctx| ctx.threads);

    // "search" must NOT cold-start from 0.0 (1 thread); it must start from its baseline (>=4T).
    let hw_perf = HardwareProfile::fast().performance_cores.max(1);
    let expected_min = hw_perf.min(6).div_ceil(2).max(1);
    let first_search_threads = host.run(
        Task::interactive("search", "fuzzy", 10_000).work_class(WorkClass::Elastic),
        |ctx| ctx.threads,
    );
    assert!(
        first_search_threads >= expected_min,
        "idle cap from scan must not reset search to 1 thread: got {first_search_threads} (expected >= {expected_min})"
    );

    // Explicit flush writes calibration while Host is still alive (required for static LazyLock<Host>).
    assert!(host.flush_calibration().expect("flush calibration"));
    let written = std::fs::read_to_string(&cal_path).expect("read flushed calibration");
    assert!(written.contains("hw logical_cores="));
    let _ = std::fs::remove_file(&cal_path);
}
