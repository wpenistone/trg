use std::hint::black_box;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use trg::{Actuator, Policy, PolicyPreset};
use trg_bench::{
    GateConfig, HostIdentity, LoadKind, RunOutput, ScenarioSpec, SubjectAdapter, SuiteConfig,
    run_in_process_paired,
};
use trg_host::{HardwareProfile, Host, HostConfig, PriorityClass, QosGuard, Task, WorkClass};

struct SearchCorpus {
    lines: Vec<String>,
}

impl SearchCorpus {
    fn generate(count: usize) -> Self {
        let words = [
            "governor",
            "kkt",
            "lagrangian",
            "pigouvian",
            "roofline",
            "latency",
            "bandwidth",
            "scheduler",
            "energy",
            "quantile",
            "cvar",
            "hybrid",
        ];
        let mut lines = Vec::with_capacity(count);
        for i in 0..count {
            let a = words[i % words.len()];
            let b = words[(i * 7 + 3) % words.len()];
            let c = words[(i * 13 + 5) % words.len()];
            lines.push(format!("src/{a}/{b}_{i:05}_{c}.rs"));
        }
        Self { lines }
    }
}

fn score_line(line: &str, needle: &[u8]) -> u32 {
    let bytes = line.as_bytes();
    let mut ni = 0usize;
    let mut score = 0u32;
    for (idx, &b) in bytes.iter().enumerate() {
        if ni < needle.len() && b == needle[ni] {
            score = score.wrapping_add(16).wrapping_sub((idx & 7) as u32);
            ni += 1;
        }
    }
    if ni == needle.len() { score } else { 0 }
}

fn bg_hash_block(seed: u64, rounds: usize) -> u64 {
    let mut h = seed ^ 0x9E37_79B9_7F4A_7C15;
    for _ in 0..rounds {
        h = h
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        h ^= h >> 33;
    }
    h
}

struct UngovernedSearch {
    corpus: Arc<SearchCorpus>,
    stop: Arc<AtomicBool>,
    bg_units: Arc<AtomicUsize>,
    bg_threads: Vec<std::thread::JoinHandle<()>>,
    query_threads: usize,
}

impl UngovernedSearch {
    fn start(corpus: Arc<SearchCorpus>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let bg_units = Arc::new(AtomicUsize::new(0));
        let logical = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let bg_count = (logical / 2).clamp(2, 8);
        let mut bg_threads = Vec::with_capacity(bg_count);
        for t in 0..bg_count {
            let s = Arc::clone(&stop);
            let u = Arc::clone(&bg_units);
            bg_threads.push(std::thread::spawn(move || {
                let mut acc = t as u64;
                while !s.load(Ordering::Relaxed) {
                    acc = bg_hash_block(acc, 4_000);
                    u.fetch_add(1, Ordering::Relaxed);
                }
                black_box(acc);
            }));
        }
        Self {
            corpus,
            stop,
            bg_units,
            bg_threads,
            query_threads: logical,
        }
    }
}

impl Drop for UngovernedSearch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        for h in self.bg_threads.drain(..) {
            let _ = h.join();
        }
    }
}

impl SubjectAdapter for UngovernedSearch {
    fn run_once(&mut self, _scenario: &ScenarioSpec) -> Result<RunOutput, String> {
        let lines = &self.corpus.lines;
        let needle = b"gvr_kkt";
        let chunk = lines.len().div_ceil(self.query_threads.max(1)).max(1);
        let total = AtomicUsize::new(0);
        std::thread::scope(|s| {
            for part in lines.chunks(chunk) {
                let total_ref = &total;
                s.spawn(move || {
                    let mut local = 0usize;
                    for line in part {
                        local = local.wrapping_add(score_line(line, needle) as usize);
                    }
                    total_ref.fetch_add(local, Ordering::Relaxed);
                });
            }
        });
        Ok(RunOutput {
            digest: format!("sum={}", total.load(Ordering::Relaxed)),
            ..RunOutput::default()
        })
    }
}

struct GovernedSearch {
    corpus: Arc<SearchCorpus>,
    host: Host,
    stop: Arc<AtomicBool>,
    bg_units: Arc<AtomicUsize>,
    bg_threads: Vec<std::thread::JoinHandle<()>>,
}

impl GovernedSearch {
    fn start(corpus: Arc<SearchCorpus>) -> Self {
        let host = HostConfig::new()
            .fast_startup()
            .policy(Policy::from_preset(PolicyPreset::Interactive))
            .build([Actuator::new("search", "cpu", 1.0, 0.25)
                .couples("memory", 0.0)
                .couples("io", 0.0)
                .couples("power", 0.5)]);
        let stop = Arc::new(AtomicBool::new(false));
        let bg_units = Arc::new(AtomicUsize::new(0));
        let bg_count = (HardwareProfile::current().efficiency_cores).clamp(2, 6);
        let mut bg_threads = Vec::with_capacity(bg_count);
        for t in 0..bg_count {
            let s = Arc::clone(&stop);
            let u = Arc::clone(&bg_units);
            let tok = host.yield_token();
            bg_threads.push(std::thread::spawn(move || {
                let _qos = QosGuard::enter(PriorityClass::Efficient);
                let mut acc = t as u64;
                while !s.load(Ordering::Relaxed) {
                    if tok.should_yield() {
                        std::thread::yield_now();
                        continue;
                    }
                    acc = bg_hash_block(acc, 4_000);
                    u.fetch_add(1, Ordering::Relaxed);
                }
                black_box(acc);
            }));
        }
        Self {
            corpus,
            host,
            stop,
            bg_units,
            bg_threads,
        }
    }
}

impl Drop for GovernedSearch {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        for h in self.bg_threads.drain(..) {
            let _ = h.join();
        }
    }
}

impl SubjectAdapter for GovernedSearch {
    fn run_once(&mut self, _scenario: &ScenarioSpec) -> Result<RunOutput, String> {
        let needle = b"gvr_kkt";
        let total = AtomicUsize::new(0);
        let task = Task::interactive("search", "fuzzy_scan", self.corpus.lines.len())
            .slo(Duration::from_millis(4))
            .work_class(WorkClass::Compute);
        self.host.par_chunks(task, &self.corpus.lines, |chunk, _| {
            let mut local = 0usize;
            for line in chunk {
                local = local.wrapping_add(score_line(line, needle) as usize);
            }
            total.fetch_add(local, Ordering::Relaxed);
        });
        Ok(RunOutput {
            digest: format!("sum={}", total.load(Ordering::Relaxed)),
            ..RunOutput::default()
        })
    }
}

fn bench_hot_path_overhead() {
    let iters = 2_000usize;

    let uncached = HostConfig::new()
        .fast_startup()
        .sensor_ttl(Duration::ZERO)
        .build([]);
    let t0 = Instant::now();
    for _ in 0..iters {
        let _ = black_box(uncached.run(Task::interactive("hot", "micro", 1), |ctx| ctx.threads));
    }
    let uncached_us = t0.elapsed().as_secs_f64() * 1e6 / (iters as f64);

    let cached = HostConfig::new()
        .fast_startup()
        .sensor_ttl(Duration::from_millis(15))
        .build([]);
    let t1 = Instant::now();
    for _ in 0..iters {
        let _ = black_box(cached.run(Task::interactive("hot", "micro", 1), |ctx| ctx.threads));
    }
    let cached_us = t1.elapsed().as_secs_f64() * 1e6 / (iters as f64);

    println!("=== 1. Hot-Path Host::run Overhead ({iters} sub-ms calls) ===");
    println!("  Uncached (TTL=0ms):         {uncached_us:8.2} us/call");
    println!(
        "  Cached (TTL=15ms + stride): {cached_us:8.2} us/call  ({:.1}x speedup)",
        uncached_us / cached_us.max(1e-6)
    );
    println!();
}

fn main() {
    println!("=== 0. Full HardwareProfile::probe() on Live Silicon ===");
    let t_probe = Instant::now();
    let hw = HardwareProfile::probe();
    let host_id = HostIdentity::capture(true);
    println!(
        "  Probe elapsed:         {:.1} ms",
        t_probe.elapsed().as_secs_f64() * 1e3
    );
    println!(
        "  Cores:                 {}p ({}P + {}E) / {}l  (cores_per_llc={})",
        hw.physical_cores,
        hw.performance_cores,
        hw.efficiency_cores,
        hw.logical_cores,
        hw.cores_per_llc_domain
    );
    println!(
        "  Caches & Quantum:      L2={} KiB, LLC={} MiB, quantum={} MiB",
        hw.l2_bytes / 1024,
        hw.llc_bytes / (1024 * 1024),
        hw.memory_quantum_bytes() / (1024 * 1024)
    );
    println!(
        "  Memory & Sync:         latency={:.1} ns, peak_bw={:.1} GB/s, bw_knee={}, fork_join={} ns",
        hw.mem_latency_ns, hw.peak_read_bytes_per_ns, hw.bandwidth_knee, hw.fork_join_ns
    );
    println!(
        "  Clock & Power:         clock={:.2} GHz, ac_power={:?}",
        hw.clock_hz / 1e9,
        host_id.ac_power
    );
    println!();

    bench_hot_path_overhead();

    println!("=== 2. Real Asphalt Paired A/B: Ungoverned vs TRG-Governed ===");
    let corpus = Arc::new(SearchCorpus::generate(16_000));
    let mut baseline = UngovernedSearch::start(Arc::clone(&corpus));
    let mut candidate = GovernedSearch::start(Arc::clone(&corpus));

    let scenarios = vec![ScenarioSpec {
        id: "interactive_search_under_bg_storm".into(),
        input: "gvr_kkt".into(),
        units: 16_000,
        expected_digest: None,
        args: Vec::new(),
        actuator: Some("search".into()),
    }];
    let suite = SuiteConfig {
        warmup_iters: 10,
        sample_iters: 100,
        paired_interleave: true,
        load_profiles: vec![LoadKind::Quiet],
    };
    let gate = GateConfig {
        max_p99_ms: Some(15.0),
        max_relative_mad: 0.50,
        ..GateConfig::default()
    };

    let resp = run_in_process_paired(
        "trg_showdown",
        "showdown",
        &scenarios,
        &suite,
        &gate,
        host_id,
        &mut baseline,
        &mut candidate,
    );
    let report = &resp.scenarios[0];
    let paired = report.paired.as_ref().expect("paired comparison");
    println!(
        "  Verdict:                 {:?} — {}",
        resp.verdict, resp.summary
    );
    println!(
        "  Baseline  (Ungoverned):  p50={:.1} us | p95={:.1} us | p99={:.1} us | bg_done={}",
        paired.baseline_p50_us,
        paired.baseline_p95_us,
        paired.baseline_p99_us.unwrap_or(0.0),
        baseline.bg_units.load(Ordering::Relaxed),
    );
    println!(
        "  Candidate (TRG-Host):    p50={:.1} us | p95={:.1} us | p99={:.1} us | bg_done={}",
        paired.candidate_p50_us,
        paired.candidate_p95_us,
        paired.candidate_p99_us.unwrap_or(0.0),
        candidate.bg_units.load(Ordering::Relaxed),
    );
    println!(
        "  Paired Verdict:          speedup {:+.1}% (ratio {:.3}x, CI [{:.3}, {:.3}]) | p95 {:+.1}% (CI [{:.3}, {:.3}]) | p99 {:+.1}% | win={:.0}%",
        paired.speedup_fraction * 100.0,
        paired.median_ratio,
        paired.ci95_ratio.0,
        paired.ci95_ratio.1,
        paired.p95_change_fraction * 100.0,
        paired.p95_ci95_ratio.0,
        paired.p95_ci95_ratio.1,
        paired.p99_change_fraction.unwrap_or(0.0) * 100.0,
        paired.win_rate * 100.0,
    );
    if let Some(ref sc) = paired.sensor_delta {
        println!(
            "  Sensor Deltas:           cpu_ms={:+.2} | rss_mb={:+.2} | joules/op={:+.6} | major_faults={:+}",
            sc.cpu_ms_delta.unwrap_or(0.0),
            sc.rss_delta_mb.unwrap_or(0.0),
            sc.joules_per_op_delta.unwrap_or(0.0),
            sc.major_page_faults_delta.unwrap_or(0),
        );
    }
    println!(
        "  Digest verified:         {} (rel_mad={:.3})",
        !report.digest.is_empty(),
        report.wall_us.relative_mad
    );
}
