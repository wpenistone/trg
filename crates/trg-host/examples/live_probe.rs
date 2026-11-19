use std::hint::black_box;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use trg::{Actuator, Claim};
use trg_host::{
    CACHE_LINE_BYTES, GovernedHost, HardwareProfile, ProcessSnap, SIMD_LANE_BYTES, SystemSnap,
    item_footprint,
};

fn burn_us(micros: u64) -> u64 {
    let t0 = Instant::now();
    let mut acc = 0x9e37_79b9_7f4a_7c15u64;
    while t0.elapsed() < Duration::from_micros(micros) {
        for _ in 0..4_000 {
            acc = acc.wrapping_mul(6364136223846793005).wrapping_add(1);
        }
    }
    black_box(acc)
}

fn burn_parallel(threads: usize, micros: u64) {
    let threads = threads.max(1);
    if threads == 1 {
        burn_us(micros);
        return;
    }
    std::thread::scope(|scope| {
        for _ in 0..threads {
            scope.spawn(move || {
                burn_us(micros);
            });
        }
    });
}

fn main() {
    let hw = HardwareProfile::probe();
    let sys = SystemSnap::capture();

    println!("=== Stage 1: Hardware & OS Probe ===");
    println!(
        "  compile-time: cache_line={}B simd_lane={}B sample_item_10k={}B",
        CACHE_LINE_BYTES,
        SIMD_LANE_BYTES,
        item_footprint::<[u64; 4]>(10_000)
    );
    println!(
        "  topology:     logical_cores={} physical_cores={} numa_nodes={} cache_line={}B L2={}KiB LLC={}MiB",
        hw.logical_cores,
        hw.physical_cores,
        hw.numa_nodes,
        hw.cache_line,
        hw.l2_bytes / 1024,
        hw.llc_bytes / (1024 * 1024)
    );
    println!(
        "  calibration:  clock={:.2}GHz mem_lat={:.1}ns fork_join={}ns bw_knee={} scan_cap={} work_per_thread={}KiB",
        hw.clock_hz / 1e9,
        hw.mem_latency_ns,
        hw.fork_join_ns,
        hw.bandwidth_knee,
        hw.scan_thread_cap(),
        hw.work_bytes_per_thread() / 1024
    );
    println!(
        "  system:       mem_total={:?}MiB mem_avail={:?}MiB commit_total={:?}MiB commit_avail={:?}MiB ac_power={:?}",
        sys.mem_total_bytes.map(|b| b / (1024 * 1024)),
        sys.mem_avail_bytes.map(|b| b / (1024 * 1024)),
        sys.commit_total_bytes.map(|b| b / (1024 * 1024)),
        sys.commit_avail_bytes.map(|b| b / (1024 * 1024)),
        sys.ac_power
    );

    let wake_cost = hw.worker_wake_cost(100_000.0);
    let mut host = GovernedHost::new([
        Actuator::new("search", "cpu", 1.0, 0.5).overhead(wake_cost, 0.1),
        Actuator::new("bigram_index", "cpu", 0.5, 1.0)
            .stores(0.5, 0.1, 0.5)
            .couples("memory", 0.0),
        Actuator::new("watcher", "cpu", 1.0, 1.0),
    ]);

    println!("\n=== Stage 2: Sub-Millisecond / Fast Query Loop ===");
    let query_claims = [Claim::named("live_query").visibility(2.0).on("search")];
    let cap = hw.scan_thread_cap();
    for step in 0..5 {
        let d = host.decide(&query_claims, &[]);
        let r = d.release_of("search").unwrap();
        let threads = r.threads(cap);
        let span = host.begin_work("search", "search_warm", threads);
        burn_parallel(threads, 1_000);
        let delta = span.finish(1_000);
        println!(
            "  step={} effort={:.3} threads={} wall={:.2}ms cpu={:?}us thread_cpu={:?}us stall={:.3}",
            step,
            r.effort,
            threads,
            delta.wall_ns / 1e6,
            delta.cpu_ns.map(|n| n / 1_000),
            delta.thread_cpu_ns.map(|n| n / 1_000),
            host.sensors.cpu_stall().unwrap_or(0.0)
        );
        std::thread::sleep(Duration::from_millis(2));
    }
    if let Some(cad) = host.meter.get("search_warm") {
        println!(
            "  cadence(search_warm): dur_center={:.2}ms interval_center={:?}ms duty={:?}",
            cad.duration_center().unwrap_or(0.0) / 1e6,
            cad.interval_center().map(|v| v / 1e6),
            cad.duty_cycle().get()
        );
    }

    println!("\n=== Stage 3: Cache/Index ROI via Meter::claim_cache ===");
    let cold_span = host.begin_work("search", "search_cold", 1);
    burn_us(15_000);
    cold_span.finish(1_000);

    let build_span1 = host.begin_work("bigram_index", "bigram_build", 1);
    burn_us(8_000);
    build_span1.finish(1_000);
    std::thread::sleep(Duration::from_millis(10));
    let build_span2 = host.begin_work("bigram_index", "bigram_build", 1);
    burn_us(8_000);
    build_span2.finish(1_000);
    host.meter
        .observe_dirty("bigram_build", 250, Some(5_000_000_000.0));

    let cache_claim = host.meter.claim_cache(
        "cache_index",
        "bigram_index",
        "search_cold",
        "search_warm",
        "bigram_build",
        50_000,
        12_500,
    );
    println!(
        "  synthesized claim: future_saving={:?} reusability={:?} breadth={:?} freshness={:?} cost={:?}",
        cache_claim.future_saving.get(),
        cache_claim.reusability.get(),
        cache_claim.breadth.get(),
        cache_claim.freshness_risk.get(),
        cache_claim.cost.get()
    );

    let watcher_claim = Claim::named("watch_refresh")
        .freshness_from_lag(250, 50_000)
        .on("watcher");
    let roi_decision = host.decide(
        &[
            query_claims[0].clone(),
            cache_claim.clone(),
            watcher_claim.clone(),
        ],
        &[],
    );
    for part in &roi_decision.contributions {
        println!(
            "  contribution: claim={} dim={:?} amount={:.4}",
            part.claim, part.dimension, part.amount
        );
    }
    for name in ["search", "bigram_index", "watcher"] {
        let r = roi_decision.release_of(name).unwrap();
        println!(
            "  actuator={:<13} target={:.3} effort={:.3} threads={} price={:?}",
            name,
            r.target,
            r.effort,
            r.threads(cap),
            r.price
        );
    }

    println!("\n=== Stage 4: Live CPU Contention & Slowdown ===");
    let stop = Arc::new(AtomicBool::new(false));
    let mut contenders = Vec::new();
    for _ in 0..hw.logical_cores {
        let flag = Arc::clone(&stop);
        contenders.push(std::thread::spawn(move || {
            let mut x = 1u64;
            while !flag.load(Ordering::Relaxed) {
                for _ in 0..10_000 {
                    x = x.wrapping_mul(6364136223846793005).wrapping_add(1);
                }
            }
            black_box(x);
        }));
    }

    let search_threads = roi_decision.release_of("search").unwrap().threads(cap);
    for round in 0..3 {
        let span = host.begin_work("search", "search_warm", search_threads);
        burn_parallel(search_threads, 1_500);
        let delta = span.finish(1_000);
        let d = host.decide(
            &[
                query_claims[0].clone(),
                cache_claim.clone(),
                watcher_claim.clone(),
            ],
            &[],
        );
        println!(
            "  contended round={}: wall={:.2}ms sys_util={:?} stall={:.3} cpu_price={:.2} cost_center={:.3} search_effort={:.3} (t={}) index_effort={:.3}",
            round,
            delta.wall_ns / 1e6,
            delta.sys_cpu_utilization.map(|u| format!("{:.2}", u)),
            host.sensors.cpu_stall().unwrap_or(0.0),
            d.prices.get("cpu").and_then(|q| q.get()).unwrap_or(0.0),
            d.cost_center.get("cpu").copied().unwrap_or(0.0),
            d.effort_of("search").unwrap(),
            d.release_of("search").unwrap().threads(cap),
            d.effort_of("bigram_index").unwrap()
        );
    }

    stop.store(true, Ordering::Relaxed);
    for handle in contenders {
        let _ = handle.join();
    }

    // One uncontended observation restores low stall.
    std::thread::sleep(Duration::from_millis(20));
    let s0 = ProcessSnap::capture();
    burn_parallel(search_threads, 10_000);
    let s1 = ProcessSnap::capture();
    let calm_delta = s0.delta(&s1);
    host.sensors.record_delta(search_threads, &calm_delta);
    let recovered = host.decide(
        &[
            query_claims[0].clone(),
            cache_claim.clone(),
            watcher_claim.clone(),
        ],
        &[],
    );
    println!(
        "  after recovery:   sys_util={:?} stall={:.3} search_effort={:.3} index_effort={:.3}",
        calm_delta.sys_cpu_utilization.map(|u| format!("{:.2}", u)),
        host.sensors.cpu_stall().unwrap_or(0.0),
        recovered.effort_of("search").unwrap(),
        recovered.effort_of("bigram_index").unwrap()
    );

    println!("\n=== Stage 5: Interactive Focus Debt Wall ===");
    host.meter.observe_run("search_warm", 8_000_000.0, None);
    let focus = host.meter.focus_on("search", "search_warm", 2_000_000.0);
    println!("  focus={:?}", focus);
    let focused = host.decide_focus(
        &[query_claims[0].clone(), cache_claim, watcher_claim],
        &[],
        Some(&focus),
    );
    println!(
        "  bound_by={:?} focus_debt={:?}",
        focused.bound_by, focused.focus_debt
    );
    for name in ["search", "bigram_index", "watcher"] {
        let r = focused.release_of(name).unwrap();
        let cd = r.cooldown(Duration::from_millis(500));
        println!(
            "  actuator={:<13} effort={:.3} threads={} cooldown_from_500ms={:?} bound={:?}",
            name,
            r.effort,
            r.threads(cap),
            cd,
            r.bound_by
        );
    }
}
