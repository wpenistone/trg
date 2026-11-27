use std::sync::{Arc, Barrier, LazyLock, OnceLock};
use std::time::Instant;

use crate::process::ProcessSnap;
use crate::qos::{PriorityClass, QosGuard};
use crate::topology::{
    Topology, cgroup_memory_limit, physical_perf_cpus, sample_perf_and_eff_cpus,
};

/// Compile-time cache line width in bytes for the target architecture.
pub const CACHE_LINE_BYTES: usize = if cfg!(target_arch = "aarch64") {
    128
} else {
    64
};

/// Compile-time SIMD vector register width in bytes.
pub const SIMD_LANE_BYTES: usize = if cfg!(target_feature = "avx512f") {
    64
} else if cfg!(target_feature = "avx2") {
    32
} else {
    16
};

/// Compile-time byte footprint for `count` elements of `T`.
pub const fn item_footprint<T>(count: usize) -> usize {
    count.saturating_mul(std::mem::size_of::<T>())
}

/// Roofline workload bottleneck class determining hardware concurrency ceilings.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum WorkClass {
    /// Barrier-synchronized ALU/compute work scaling across physical performance cores.
    Compute,
    /// Work-stealing parallel compute eligible for dynamic P-core vs all-core (P+E) tier routing.
    Elastic,
    /// Cache-sensitive work sharing last-level cache capacity across concurrent threads.
    CacheResident { working_set_bytes: usize },
    /// Streaming DRAM-bandwidth-bound work saturating at `bandwidth_knee`.
    MemoryBandwidth,
}

/// Measured machine topology, cache hierarchy, DRAM latency, and worker scaling bounds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct HardwareProfile {
    /// Usable logical cores (cgroup-capped on Linux).
    pub logical_cores: usize,
    /// Physical core count excluding SMT siblings.
    pub physical_cores: usize,
    /// High-performance (P-core / big) physical core count.
    pub performance_cores: usize,
    /// Power-efficiency (E-core / LITTLE) physical core count.
    pub efficiency_cores: usize,
    /// Physical cores sharing one last-level cache domain (e.g. one AMD X3D CCD).
    pub cores_per_llc_domain: usize,
    /// Data cache line width in bytes.
    pub cache_line: usize,
    /// Private L2 cache size per core in bytes (0 if unknown).
    pub l2_bytes: usize,
    /// Last-level shared cache size in bytes (0 if unknown).
    pub llc_bytes: usize,
    /// NUMA node count visible to this process.
    pub numa_nodes: usize,
    /// Maximum CPU clock frequency in Hz (0 if unknown).
    pub clock_hz: f64,
    /// Measured pointer-chase DRAM latency in ns (0 when probing disabled).
    pub mem_latency_ns: f64,
    /// Measured worker wake/join barrier overhead in ns.
    pub fork_join_ns: u64,
    /// Thread count reaching ~90% of peak memory read bandwidth.
    pub bandwidth_knee: usize,
    /// Measured aggregate peak memory read bandwidth in bytes/ns (0 when unmeasured).
    pub peak_read_bytes_per_ns: f64,
    /// Measured efficiency-core to performance-core throughput ratio in `(0, 1]` (`1.0` on symmetric CPUs, `0.0` when unprobed).
    pub e_core_speed_ratio: f64,
}

static PROBED_PROFILE: OnceLock<HardwareProfile> = OnceLock::new();

impl HardwareProfile {
    /// Capture or return the cached hardware profile for this process.
    pub fn probe() -> &'static Self {
        PROBED_PROFILE.get_or_init(HardwareProfile::measure)
    }

    /// Return the already-probed profile if available, otherwise [`HardwareProfile::fast`] without blocking.
    pub fn current() -> &'static Self {
        PROBED_PROFILE.get().unwrap_or_else(|| Self::fast())
    }

    /// Return an instant topology-only profile with zero microbenchmarking or large allocations.
    pub fn fast() -> &'static Self {
        static FAST: LazyLock<HardwareProfile> = LazyLock::new(|| {
            let topo = Topology::detect();
            HardwareProfile::from_topology(topo)
        });
        &FAST
    }

    /// Pre-install a cached profile (e.g. from [`HardwareProfile::from_snapshot`]) before the first [`HardwareProfile::probe`].
    pub fn install(profile: HardwareProfile) -> bool {
        PROBED_PROFILE.set(profile).is_ok()
    }

    /// Run full hardware calibration on a detached background thread so startup stays non-blocking.
    pub fn warm_in_background() {
        if PROBED_PROFILE.get().is_some() {
            return;
        }
        let _ = std::thread::Builder::new()
            .name("trg-hw-probe".into())
            .spawn(|| {
                let _ = HardwareProfile::probe();
            });
    }

    /// Serialize this hardware profile into a compact text snapshot for disk caching.
    pub fn to_snapshot(&self) -> String {
        format!(
            "hw logical_cores={} physical_cores={} performance_cores={} efficiency_cores={} cores_per_llc_domain={} cache_line={} l2_bytes={} llc_bytes={} numa_nodes={} clock_hz={:?} mem_latency_ns={:?} fork_join_ns={} bandwidth_knee={} peak_read_bytes_per_ns={:?} e_core_speed_ratio={:?}",
            self.logical_cores,
            self.physical_cores,
            self.performance_cores,
            self.efficiency_cores,
            self.cores_per_llc_domain,
            self.cache_line,
            self.l2_bytes,
            self.llc_bytes,
            self.numa_nodes,
            self.clock_hz,
            self.mem_latency_ns,
            self.fork_join_ns,
            self.bandwidth_knee,
            self.peak_read_bytes_per_ns,
            self.e_core_speed_ratio,
        )
    }

    /// Parse a hardware profile written by [`HardwareProfile::to_snapshot`].
    pub fn from_snapshot(text: &str) -> Option<Self> {
        let line = text.lines().find(|l| l.starts_with("hw "))?;
        let mut logical_cores = None;
        let mut physical_cores = None;
        let mut performance_cores = None;
        let mut efficiency_cores = None;
        let mut cores_per_llc_domain = None;
        let mut cache_line = None;
        let mut l2_bytes = None;
        let mut llc_bytes = None;
        let mut numa_nodes = None;
        let mut clock_hz = None;
        let mut mem_latency_ns = None;
        let mut fork_join_ns = None;
        let mut bandwidth_knee = None;
        let mut peak_read_bytes_per_ns = None;
        let mut e_core_speed_ratio = None;
        for tok in line.split_whitespace().skip(1) {
            let (k, v) = tok.split_once('=')?;
            match k {
                "logical_cores" => logical_cores = v.parse::<usize>().ok().filter(|&n| n >= 1),
                "physical_cores" => physical_cores = v.parse::<usize>().ok().filter(|&n| n >= 1),
                "performance_cores" => {
                    performance_cores = v.parse::<usize>().ok().filter(|&n| n >= 1)
                }
                "efficiency_cores" => efficiency_cores = v.parse::<usize>().ok(),
                "cores_per_llc_domain" => {
                    cores_per_llc_domain = v.parse::<usize>().ok().filter(|&n| n >= 1)
                }
                "cache_line" => cache_line = v.parse::<usize>().ok().filter(|&n| n >= 1),
                "l2_bytes" => l2_bytes = v.parse::<usize>().ok(),
                "llc_bytes" => llc_bytes = v.parse::<usize>().ok(),
                "numa_nodes" => numa_nodes = v.parse::<usize>().ok().filter(|&n| n >= 1),
                "clock_hz" => {
                    clock_hz = v.parse::<f64>().ok().filter(|v| v.is_finite() && *v > 0.0)
                }
                "mem_latency_ns" => {
                    mem_latency_ns = v.parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0);
                }
                "fork_join_ns" => fork_join_ns = v.parse::<u64>().ok().filter(|&n| n >= 1),
                "bandwidth_knee" => bandwidth_knee = v.parse::<usize>().ok().filter(|&n| n >= 1),
                "peak_read_bytes_per_ns" => {
                    peak_read_bytes_per_ns =
                        v.parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0);
                }
                "e_core_speed_ratio" => {
                    e_core_speed_ratio = v
                        .parse::<f64>()
                        .ok()
                        .filter(|v| v.is_finite() && (0.0..=1.0).contains(v));
                }
                _ => {}
            }
        }
        let phys = physical_cores?;
        let perf = performance_cores.unwrap_or(phys).clamp(1, phys);
        let eff = efficiency_cores
            .unwrap_or_else(|| phys.saturating_sub(perf))
            .min(phys.saturating_sub(perf));
        let llc_dom = cores_per_llc_domain.unwrap_or(perf).clamp(1, phys);
        Some(Self {
            logical_cores: logical_cores?,
            physical_cores: phys,
            performance_cores: perf,
            efficiency_cores: eff,
            cores_per_llc_domain: llc_dom,
            cache_line: cache_line?,
            l2_bytes: l2_bytes?,
            llc_bytes: llc_bytes?,
            numa_nodes: numa_nodes?,
            clock_hz: clock_hz?,
            mem_latency_ns: mem_latency_ns?,
            fork_join_ns: fork_join_ns?,
            bandwidth_knee: bandwidth_knee?,
            peak_read_bytes_per_ns: peak_read_bytes_per_ns.unwrap_or(0.0),
            e_core_speed_ratio: e_core_speed_ratio.unwrap_or(if eff == 0 { 1.0 } else { 0.0 }),
        })
    }

    /// Sustained single-core read throughput in bytes/ns (measured peak/knee or Little's Law fallback).
    pub fn read_bytes_per_ns(&self) -> f64 {
        if self.peak_read_bytes_per_ns.is_finite() && self.peak_read_bytes_per_ns > 0.0 {
            let knee = self.bandwidth_knee.max(1) as f64;
            return (self.peak_read_bytes_per_ns / knee).clamp(0.05, 64.0);
        }
        const MLP: f64 = 10.0;
        let latency = if self.mem_latency_ns > 0.0 {
            self.mem_latency_ns
        } else {
            80.0
        };
        (self.cache_line as f64 * MLP / latency).clamp(0.05, 64.0)
    }

    /// Work bytes per thread required to amortize one fork/join cycle.
    pub fn work_bytes_per_thread(&self) -> usize {
        let bytes = (self.read_bytes_per_ns() * self.fork_join_ns as f64) as usize;
        let lo = self.cache_line.max(1);
        let hi = if self.llc_bytes > 0 {
            self.llc_bytes
        } else {
            8 << 20
        };
        bytes.clamp(lo, hi)
    }

    /// Roofline concurrency ceiling tailored to `WorkClass` bottleneck physics.
    pub fn thread_cap_for(&self, class: WorkClass) -> usize {
        let by_perf = self.performance_cores.max(1);
        let by_log = self.logical_cores.max(1);
        match class {
            WorkClass::Compute => by_perf.min(by_log).clamp(1, 256),
            WorkClass::Elastic => by_log.clamp(1, 256),
            WorkClass::MemoryBandwidth => self
                .bandwidth_knee
                .max(1)
                .min(by_perf)
                .min(by_log)
                .clamp(1, 256),
            WorkClass::CacheResident { working_set_bytes } => {
                let by_llc_domain = self.cores_per_llc_domain.max(1);
                let by_ws = if self.llc_bytes == 0 || working_set_bytes == 0 {
                    by_perf
                } else {
                    (self.llc_bytes / working_set_bytes).max(1)
                };
                let by_numa = (self.physical_cores.max(1) / self.numa_nodes.max(1)).max(1);
                by_perf
                    .min(by_llc_domain)
                    .min(by_ws)
                    .min(by_numa)
                    .min(by_log)
                    .clamp(1, 256)
            }
        }
    }

    /// Effective E-core relative throughput in `(0, 1]`, using measured ratio when probed.
    pub fn effective_e_speed(&self) -> f64 {
        if self.efficiency_cores == 0 {
            return 1.0;
        }
        if self.e_core_speed_ratio.is_finite() && (0.05..=1.0).contains(&self.e_core_speed_ratio) {
            return self.e_core_speed_ratio;
        }
        if let Some(probed) = PROBED_PROFILE.get()
            && probed.e_core_speed_ratio.is_finite()
            && (0.05..=1.0).contains(&probed.e_core_speed_ratio)
        {
            return probed.e_core_speed_ratio;
        }
        0.55
    }

    /// Minimum E-cores required for a static barrier loop across P+E to break even with P-cores alone.
    pub fn barrier_e_core_breakeven(&self) -> usize {
        if self.efficiency_cores == 0 {
            return 0;
        }
        let r = self.effective_e_speed().clamp(0.05, 1.0);
        let np = self.performance_cores.max(1) as f64;
        ((np * (1.0 - r) / r).floor() as usize).saturating_add(1)
    }

    /// Hardware upper bound on concurrent interactive/memory-bound worker threads (P-cores + LLC domain).
    pub fn scan_thread_cap(&self) -> usize {
        let by_cache = self.thread_cap_for(WorkClass::CacheResident {
            working_set_bytes: 2 * 1024 * 1024,
        });
        let by_bw = self.thread_cap_for(WorkClass::MemoryBandwidth);
        by_cache.min(by_bw).clamp(1, 256)
    }

    /// Suggested background worker count preferring efficiency cores when present.
    pub fn background_thread_cap(&self) -> usize {
        if self.efficiency_cores > 0 {
            self.efficiency_cores.min(self.logical_cores.max(1))
        } else {
            (self.physical_cores / 2).max(1)
        }
    }

    /// Dimensionless wake cost of one fork/join relative to `baseline_work_ns`.
    pub fn worker_wake_cost(&self, baseline_work_ns: f64) -> f64 {
        if baseline_work_ns.is_finite() && baseline_work_ns > 0.0 {
            (self.fork_join_ns as f64 / baseline_work_ns).max(0.0)
        } else {
            0.0
        }
    }

    /// Intrinsic burst memory footprint across shared LLC domains plus private L2 caches in bytes.
    pub fn memory_quantum_bytes(&self) -> u64 {
        let phys = self.physical_cores.max(1);
        let llc_domains = phys
            .div_ceil(self.cores_per_llc_domain.max(1))
            .max(self.numa_nodes.max(1)) as u64;
        let shared_llc = llc_domains.saturating_mul(self.llc_bytes as u64);
        let private_l2 = if self.llc_bytes == self.l2_bytes && self.cores_per_llc_domain > 1 {
            0
        } else {
            (phys as u64).saturating_mul(self.l2_bytes as u64)
        };
        let cache_total = shared_llc.saturating_add(private_l2);
        let work_floor = (phys as u64).saturating_mul(self.work_bytes_per_thread() as u64);
        cache_total
            .max(work_floor)
            .max(self.cache_line.max(1) as u64)
    }

    /// Scale-invariant calm memory safety buffer `sqrt(total_bytes * memory_quantum_bytes)` in bytes.
    pub fn memory_reserve_bytes(&self, total_bytes: u64) -> u64 {
        trg::reserve_geometric(total_bytes as f64, self.memory_quantum_bytes() as f64).round()
            as u64
    }

    /// Amdahl-optimal worker count `sqrt(work_ns / fork_join_ns)` bounded by `scan_thread_cap()`.
    pub fn optimal_threads(&self, work_ns: f64) -> usize {
        if !work_ns.is_finite() || work_ns <= 0.0 {
            return 1;
        }
        let fj = (self.fork_join_ns.max(1)) as f64;
        let n = (work_ns / fj).sqrt().floor().max(1.0) as usize;
        n.clamp(1, self.scan_thread_cap())
    }

    /// Item count per batch that amortizes one fork/join barrier for items of `item_bytes`.
    pub fn chunk_units(&self, item_bytes: usize) -> usize {
        (self.work_bytes_per_thread() / item_bytes.max(1)).max(1)
    }

    fn from_topology(topo: Topology) -> Self {
        Self {
            logical_cores: topo.logical_cores,
            physical_cores: topo.physical_cores,
            performance_cores: topo.performance_cores,
            efficiency_cores: topo.efficiency_cores,
            cores_per_llc_domain: topo.cores_per_llc_domain,
            cache_line: topo.cache_line,
            l2_bytes: topo.l2_bytes,
            llc_bytes: topo.llc_bytes,
            numa_nodes: topo.numa_nodes,
            clock_hz: if topo.clock_hz > 0.0 {
                topo.clock_hz
            } else {
                3.0e9
            },
            mem_latency_ns: 0.0,
            fork_join_ns: 25_000,
            bandwidth_knee: topo.performance_cores.max(1),
            peak_read_bytes_per_ns: 0.0,
            e_core_speed_ratio: if topo.efficiency_cores == 0 { 1.0 } else { 0.0 },
        }
    }

    fn measure() -> Self {
        let topo = Topology::detect();
        if probe_disabled() {
            return Self::from_topology(topo);
        }
        let (mem_latency_ns, measured_hz) = measure_latency_and_clock(topo.llc_bytes);
        let fork_join_ns = measure_fork_join_ns(topo.performance_cores.max(1));
        let (bandwidth_knee, peak_read_bytes_per_ns) =
            measure_bandwidth_knee(topo.performance_cores.max(1), topo.llc_bytes);
        let e_core_speed_ratio = measure_e_core_speed_ratio(topo.efficiency_cores);
        let clock_hz = measured_hz
            .or_else(|| (topo.clock_hz > 0.0).then_some(topo.clock_hz))
            .unwrap_or(3.0e9);
        Self {
            logical_cores: topo.logical_cores,
            physical_cores: topo.physical_cores,
            performance_cores: topo.performance_cores,
            efficiency_cores: topo.efficiency_cores,
            cores_per_llc_domain: topo.cores_per_llc_domain,
            cache_line: topo.cache_line,
            l2_bytes: topo.l2_bytes,
            llc_bytes: topo.llc_bytes,
            numa_nodes: topo.numa_nodes,
            clock_hz,
            mem_latency_ns,
            fork_join_ns,
            bandwidth_knee,
            peak_read_bytes_per_ns,
            e_core_speed_ratio,
        }
    }
}

pub(crate) fn probe_disabled() -> bool {
    std::env::var_os("TRG_NO_PROBE").is_some()
        || std::env::var_os("GOVERNOR_NO_PROBE").is_some()
        || std::env::var_os("FFF_NO_PROBE").is_some()
}

fn measure_fork_join_ns(logical_cores: usize) -> u64 {
    let workers = logical_cores.clamp(1, 8);
    if workers <= 1 {
        return 1_000;
    }
    let start = Arc::new(Barrier::new(workers));
    let done = Arc::new(Barrier::new(workers));
    let mut reps = [0u64; 5];

    std::thread::scope(|scope| {
        for _ in 1..workers {
            let s = Arc::clone(&start);
            let d = Arc::clone(&done);
            scope.spawn(move || {
                for _ in 0..5 {
                    s.wait();
                    d.wait();
                }
            });
        }
        for r in &mut reps {
            let t0 = Instant::now();
            start.wait();
            done.wait();
            *r = t0.elapsed().as_nanos() as u64;
        }
    });

    reps.sort_unstable();
    let median = reps[2];
    if (1_000..10_000_000).contains(&median) {
        median
    } else {
        25_000
    }
}

fn measure_latency_and_clock(llc_bytes: usize) -> (f64, Option<f64>) {
    const PAGE_BYTES: usize = 4096;
    const SLOTS_PER_PAGE: usize = 8;
    const SLOT_STRIDE: usize = PAGE_BYTES / SLOTS_PER_PAGE;
    const WARMUP_HOPS: usize = 4096;
    const MEASURE_HOPS: usize = 32_768;

    let mut want = if llc_bytes > 0 {
        llc_bytes.saturating_mul(2)
    } else {
        16 << 20
    }
    .clamp(4 << 20, 64 << 20);
    if let Some(limit) = cgroup_memory_limit() {
        want = want.min(limit / 8).max(1 << 20);
    }
    let num_pages = (want / PAGE_BYTES).clamp(64, 16_384);
    let alloc_bytes = num_pages * PAGE_BYTES;
    let align = if alloc_bytes >= (2 << 20) {
        2 << 20
    } else {
        PAGE_BYTES
    };
    let Ok(layout) = std::alloc::Layout::from_size_align(alloc_bytes, align) else {
        return (0.0, None);
    };
    let raw = unsafe { std::alloc::alloc_zeroed(layout) };
    if raw.is_null() {
        return (0.0, None);
    }
    #[cfg(target_os = "linux")]
    unsafe {
        let _ = libc::madvise(raw.cast::<libc::c_void>(), alloc_bytes, libc::MADV_HUGEPAGE);
    }
    let buf = unsafe { std::slice::from_raw_parts_mut(raw, alloc_bytes) };

    // Hierarchical intra-page + inter-page random cycle amortizes TLB misses while defeating prefetchers.
    let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut page_order: Vec<usize> = (0..num_pages).collect();
    for i in (1..num_pages).rev() {
        x = xorshift64(x);
        page_order.swap(i, (x as usize) % (i + 1));
    }
    let mut inner = [0usize; SLOTS_PER_PAGE];
    for (i, slot) in inner.iter_mut().enumerate() {
        *slot = i;
    }
    let mut prev_off: Option<usize> = None;
    let mut first_off = 0usize;
    for &p in &page_order {
        for i in (1..SLOTS_PER_PAGE).rev() {
            x = xorshift64(x);
            inner.swap(i, (x as usize) % (i + 1));
        }
        let base = p * PAGE_BYTES;
        for &s in &inner {
            let off = base + s * SLOT_STRIDE;
            if let Some(prev) = prev_off {
                buf[prev..prev + 8].copy_from_slice(&(off as u64).to_le_bytes());
            } else {
                first_off = off;
            }
            prev_off = Some(off);
        }
    }
    if let Some(last) = prev_off {
        buf[last..last + 8].copy_from_slice(&(first_off as u64).to_le_bytes());
    }

    let mut off = first_off;
    let mut acc: u64 = 0;
    for _ in 0..WARMUP_HOPS {
        let mut word = [0u8; 8];
        word.copy_from_slice(&buf[off..off + 8]);
        off = u64::from_le_bytes(word) as usize;
        if off + 8 > buf.len() {
            off = first_off;
            break;
        }
    }

    let snap0 = ProcessSnap::capture();
    for _ in 0..MEASURE_HOPS {
        let mut word = [0u8; 8];
        word.copy_from_slice(&buf[off..off + 8]);
        let next = u64::from_le_bytes(word) as usize;
        acc = acc.wrapping_add(next as u64);
        off = next;
        if off + 8 > buf.len() {
            break;
        }
    }
    let snap1 = ProcessSnap::capture();
    let elapsed_ns = snap1.wall.saturating_duration_since(snap0.wall).as_nanos() as f64;
    let ns = elapsed_ns / MEASURE_HOPS as f64;
    let measured_hz = match (snap0.cycles, snap1.cycles) {
        (Some(c0), Some(c1)) if c1 > c0 && elapsed_ns >= 100_000.0 => {
            let hz = ((c1 - c0) as f64) / (elapsed_ns * 1e-9);
            (0.4e9..10.0e9).contains(&hz).then_some(hz)
        }
        _ => None,
    };
    std::hint::black_box(acc);
    unsafe {
        std::alloc::dealloc(buf.as_mut_ptr(), layout);
    }
    let lat = if (25.0..2000.0).contains(&ns) {
        ns
    } else {
        0.0
    };
    (lat, measured_hz)
}

fn measure_bandwidth_knee(physical_cores: usize, llc_bytes: usize) -> (usize, f64) {
    let by_cores = {
        let base = physical_cores.max(1);
        #[cfg(target_os = "linux")]
        {
            crate::topology::cgroup_cpu_count()
                .map_or(base, |cap| base.min(cap))
                .max(1)
        }
        #[cfg(not(target_os = "linux"))]
        {
            base
        }
    };
    let mut want = if llc_bytes > 0 {
        llc_bytes.saturating_mul(4)
    } else {
        16 << 20
    }
    .clamp(4 << 20, 128 << 20);
    if let Some(limit) = cgroup_memory_limit() {
        want = want.min(limit / 8).max(2 << 20);
    }
    let mut buf = vec![0u64; want / 8];
    let allowed = physical_perf_cpus();
    // Parallel first-touch distributes pages across NUMA nodes instead of pinning all pages to node 0.
    parallel_first_touch(&mut buf, by_cores, allowed.as_deref());

    let mut counts = Vec::new();
    let mut t = 1usize;
    while t < by_cores {
        counts.push(t);
        t = t.saturating_mul(2);
    }
    counts.push(by_cores);
    counts.sort_unstable();
    counts.dedup();
    let samples: Vec<(usize, f64)> = counts
        .into_iter()
        .map(|t| (t, parallel_read_bw(&buf, t, allowed.as_deref())))
        .collect();
    let peak = samples.iter().map(|(_, b)| *b).fold(0.0f64, f64::max);
    if peak <= 0.0 {
        return (by_cores, 0.0);
    }
    let knee = samples
        .iter()
        .find(|(_, b)| *b >= peak * 0.9)
        .map(|(t, _)| *t)
        .unwrap_or(by_cores);
    (knee, peak)
}

fn parallel_first_touch(buf: &mut [u64], threads: usize, allowed: Option<&[usize]>) {
    let workers = threads.max(1);
    let per = buf.len().div_ceil(workers);
    std::thread::scope(|s| {
        for (t, chunk) in buf.chunks_mut(per).enumerate() {
            s.spawn(move || {
                pin_thread_to_core(t, allowed);
                let mut x: u64 = 0x243f_6a88_85a3_08d3 ^ (t as u64);
                for idx in (0..chunk.len()).step_by(8) {
                    x = x
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    chunk[idx] = x;
                }
            });
        }
    });
}

fn parallel_read_bw(buf: &[u64], threads: usize, allowed: Option<&[usize]>) -> f64 {
    #[repr(align(128))]
    struct Padded(std::sync::atomic::AtomicU64);
    let workers = threads.max(1);
    let slots: Vec<Padded> = (0..workers)
        .map(|_| Padded(std::sync::atomic::AtomicU64::new(0)))
        .collect();
    let n_bytes = buf.len() * 8;
    let ready = Arc::new(Barrier::new(workers + 1));
    let done = Arc::new(Barrier::new(workers + 1));
    let mut reps = [0.0f64; 3];

    // Barrier-synchronized timing excludes OS thread spawn/join overhead after a warmup pass.
    std::thread::scope(|s| {
        let per = buf.len().div_ceil(workers);
        for (t, slot) in slots.iter().enumerate() {
            let lo = (t * per).min(buf.len());
            let hi = ((t + 1) * per).min(buf.len());
            let slice = &buf[lo..hi];
            let r = Arc::clone(&ready);
            let d = Arc::clone(&done);
            s.spawn(move || {
                pin_thread_to_core(t, allowed);
                for _ in 0..4 {
                    r.wait();
                    let mut acc: u64 = 0;
                    for &v in slice {
                        acc = acc.wrapping_add(v);
                    }
                    slot.0.store(acc, std::sync::atomic::Ordering::Relaxed);
                    d.wait();
                }
            });
        }
        // Discard pass 0 (warmup) and keep median of 3 timed passes.
        ready.wait();
        done.wait();
        for rep in &mut reps {
            ready.wait();
            let t0 = Instant::now();
            done.wait();
            *rep = n_bytes as f64 / t0.elapsed().as_nanos().max(1) as f64;
        }
    });
    let mut total = 0u64;
    for slot in &slots {
        total = total.wrapping_add(slot.0.load(std::sync::atomic::Ordering::Relaxed));
    }
    std::hint::black_box(total);
    reps.sort_by(|a, b| a.total_cmp(b));
    reps[1]
}

fn measure_e_core_speed_ratio(efficiency_cores: usize) -> f64 {
    if efficiency_cores == 0 {
        return 1.0;
    }
    const ITERS: usize = 1_500_000;
    let run_kernel = || -> f64 {
        let mut reps = [0.0f64; 3];
        for rep in &mut reps {
            let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
            let mut y: u64 = 0x243F_6A88_85A3_08D3;
            let t0 = Instant::now();
            for _ in 0..ITERS {
                x = x
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                y ^= x >> 17;
                y = y.rotate_left(13).wrapping_add(x);
            }
            std::hint::black_box(x ^ y);
            *rep = t0.elapsed().as_nanos().max(1) as f64;
        }
        reps.sort_by(|a, b| a.total_cmp(b));
        reps[1]
    };

    let (p_ns, e_ns) = if let Some((p_cpu, e_cpu)) = sample_perf_and_eff_cpus() {
        std::thread::scope(|s| {
            let p_h = s.spawn(move || {
                pin_thread_to_core(0, Some(&[p_cpu]));
                let _qos = QosGuard::enter(PriorityClass::Interactive);
                run_kernel()
            });
            let p_res = p_h.join().unwrap_or(0.0);
            let e_h = s.spawn(move || {
                pin_thread_to_core(0, Some(&[e_cpu]));
                let _qos = QosGuard::enter(PriorityClass::Efficient);
                run_kernel()
            });
            let e_res = e_h.join().unwrap_or(0.0);
            (p_res, e_res)
        })
    } else {
        std::thread::scope(|s| {
            let p_h = s.spawn(|| {
                let _qos = QosGuard::enter(PriorityClass::Interactive);
                run_kernel()
            });
            let p_res = p_h.join().unwrap_or(0.0);
            let e_h = s.spawn(|| {
                let _qos = QosGuard::enter(PriorityClass::Idle);
                run_kernel()
            });
            let e_res = e_h.join().unwrap_or(0.0);
            (p_res, e_res)
        })
    };

    if p_ns > 0.0 && e_ns > 0.0 && p_ns.is_finite() && e_ns.is_finite() {
        (p_ns / e_ns).clamp(0.15, 1.0)
    } else {
        0.55
    }
}

fn xorshift64(mut x: u64) -> u64 {
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    x
}

#[cfg(target_os = "linux")]
fn pin_thread_to_core(t: usize, allowed: Option<&[usize]>) {
    let cpu = match allowed {
        Some(list) if !list.is_empty() => list[t % list.len()],
        _ => {
            let ncpu = crate::topology::effective_core_count().max(1);
            if ncpu <= 1 {
                return;
            }
            t % ncpu
        }
    };
    if cpu >= libc::CPU_SETSIZE as usize {
        return;
    }
    unsafe {
        let mut set: libc::cpu_set_t = std::mem::zeroed();
        libc::CPU_SET(cpu, &mut set);
        libc::pthread_setaffinity_np(
            libc::pthread_self(),
            std::mem::size_of::<libc::cpu_set_t>(),
            &set,
        );
    }
}

#[cfg(windows)]
fn pin_thread_to_core(t: usize, allowed: Option<&[usize]>) {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThread() -> *mut core::ffi::c_void;
        fn SetThreadAffinityMask(h: *mut core::ffi::c_void, mask: usize) -> usize;
    }
    let Some(list) = allowed.filter(|l| !l.is_empty()) else {
        return;
    };
    let cpu = list[t % list.len()];
    if cpu < (usize::BITS as usize) {
        unsafe {
            let _ = SetThreadAffinityMask(GetCurrentThread(), 1usize << cpu);
        }
    }
}

#[cfg(all(not(target_os = "linux"), not(windows)))]
fn pin_thread_to_core(_t: usize, _allowed: Option<&[usize]>) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roofline_caps_and_shared_llc_memory_quantum() {
        let hw = HardwareProfile {
            logical_cores: 32,
            physical_cores: 16,
            performance_cores: 16,
            efficiency_cores: 0,
            cores_per_llc_domain: 8,
            cache_line: 64,
            l2_bytes: 1 << 20,
            llc_bytes: 96 << 20,
            numa_nodes: 1,
            clock_hz: 4.5e9,
            mem_latency_ns: 70.0,
            fork_join_ns: 15_000,
            bandwidth_knee: 4,
            peak_read_bytes_per_ns: 64.0,
            e_core_speed_ratio: 1.0,
        };
        assert_eq!(hw.thread_cap_for(WorkClass::Compute), 16);
        assert_eq!(hw.thread_cap_for(WorkClass::Elastic), 32);
        assert_eq!(hw.thread_cap_for(WorkClass::MemoryBandwidth), 4);
        assert_eq!(
            hw.thread_cap_for(WorkClass::CacheResident {
                working_set_bytes: 24 << 20,
            }),
            4
        );
        // 2 LLC domains * 96 MiB + 16 * 1 MiB = 208 MiB (not 16 * 96 MiB = 1.5 GiB).
        assert_eq!(hw.memory_quantum_bytes(), (208u64) << 20);
        assert!((hw.read_bytes_per_ns() - 16.0).abs() < 1e-9);
        assert_eq!(hw.barrier_e_core_breakeven(), 0);

        let hybrid = HardwareProfile {
            logical_cores: 20,
            physical_cores: 14,
            performance_cores: 6,
            efficiency_cores: 8,
            e_core_speed_ratio: 0.5,
            ..hw
        };
        assert_eq!(hybrid.thread_cap_for(WorkClass::Compute), 6);
        assert_eq!(hybrid.thread_cap_for(WorkClass::Elastic), 20);
        // 6 P-cores with r=0.5 need >6 E-cores (7) for a barrier loop to beat P-cores alone.
        assert_eq!(hybrid.barrier_e_core_breakeven(), 7);
    }
}
