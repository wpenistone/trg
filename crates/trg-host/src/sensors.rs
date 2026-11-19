use trg::{
    Budget, MAX_SCARCITY_PRESSURE, Observation, Quantity, Resource, Trajectory, psi_to_pressure,
    reserve_geometric,
};

use crate::hardware::{HardwareProfile, probe_disabled};
use crate::process::{EnergyScope, ProcessDelta, ProcessSnap};
use crate::system::SystemSnap;
use crate::topology::cgroup_memory_limit;

const DEFAULT_STORAGE_BYTES_PER_NS: f64 = 0.5;
const DEFAULT_IO_OP_NS: f64 = 50_000.0;
const MIN_IO_STALL_BYTES: u64 = 4096;
const SEQ_OP_THRESHOLD_BYTES: u64 = 16_384;

/// Pluggable custom resource sensor (e.g. GPU memory, network bandwidth, DB pool, API tokens).
pub trait SensorSource: Send + Sync {
    /// Stable unique name for this sensor source.
    fn name(&self) -> &str;
    /// Sample current observations to feed directly into the governor's price loop.
    fn sample(&self) -> Vec<Observation>;
}

/// Stateful host sensor reader that converts OS telemetry into `trg::Observation`s.
#[derive(Clone, Debug, PartialEq)]
pub struct HostSensors {
    last_cpu_stall: Option<f64>,
    last_io_stall: Option<f64>,
    cpu_burstiness: Option<f64>,
    learned_io_bytes_per_ns: Option<f64>,
    learned_io_op_ns: Option<f64>,
    sustained_watts: Option<f64>,
    static_watts: Option<f64>,
    last_rss_bytes: Option<u64>,
    major_fault_pressure: f64,
    last_compressor_ops: Option<u64>,
    compressor_pressure: f64,
    mem_trajectory: Trajectory,
}

impl Default for HostSensors {
    fn default() -> Self {
        Self::new()
    }
}

impl HostSensors {
    /// Create a sensor reader, seeding zero initial stall when startup probing is active.
    pub fn new() -> Self {
        let initial = (!probe_disabled()).then_some(0.0);
        Self::with_initial_stall(initial)
    }

    /// Create a sensor reader with an explicit initial CPU/IO stall (`None` keeps pressure absent).
    pub fn with_initial_stall(stall: Option<f64>) -> Self {
        let clean = stall.filter(|s| s.is_finite() && *s >= 0.0);
        Self {
            last_cpu_stall: clean,
            last_io_stall: clean,
            cpu_burstiness: None,
            learned_io_bytes_per_ns: None,
            learned_io_op_ns: None,
            sustained_watts: None,
            static_watts: None,
            last_rss_bytes: None,
            major_fault_pressure: 0.0,
            last_compressor_ops: None,
            compressor_pressure: 0.0,
            mem_trajectory: Trajectory::new(),
        }
    }

    /// Update or clear the aggregated Kingman burstiness factor `B >= 0.5` for CPU congestion pricing.
    pub fn set_cpu_burstiness(&mut self, burstiness: Option<f64>) {
        match burstiness.filter(|b| b.is_finite() && *b > 0.0) {
            Some(b) => self.fold_cpu_burstiness(b),
            None => self.cpu_burstiness = None,
        }
    }

    /// Fold an operation's Kingman burstiness with peak-preserving EWMA so calm ops do not mask bursts.
    pub fn fold_cpu_burstiness(&mut self, burstiness: f64) {
        if !burstiness.is_finite() || burstiness <= 0.0 {
            return;
        }
        let b = burstiness.max(0.5);
        self.cpu_burstiness = Some(match self.cpu_burstiness {
            Some(prev) if b > prev => prev * 0.5 + b * 0.5,
            Some(prev) => (prev * 0.9 + b * 0.1).max(0.5),
            None => b,
        });
    }

    /// Capture process counters.
    pub fn capture_process(&self) -> ProcessSnap {
        ProcessSnap::capture()
    }

    /// Capture system headroom and power state.
    pub fn capture_system(&self) -> SystemSnap {
        SystemSnap::capture()
    }

    /// Record latest process snapshot RSS for process-scoped memory budget enforcement.
    pub fn record_process_snap(&mut self, snap: &ProcessSnap) {
        if let Some(rss) = snap.rss_bytes {
            self.last_rss_bytes = Some(rss);
        }
    }

    /// Latest recorded process resident set size in bytes, if observed.
    pub fn last_rss_bytes(&self) -> Option<u64> {
        self.last_rss_bytes
    }

    /// Update live CPU, I/O, major-fault, and power beliefs from an isolated span delta.
    pub fn record_delta(&mut self, threads: usize, delta: &ProcessDelta) {
        self.record_delta_scoped(threads, delta, true);
    }

    /// Update live contention beliefs using true kernel run-queue/steal/throttle signals and dual-regime I/O.
    pub fn record_delta_scoped(&mut self, threads: usize, delta: &ProcessDelta, isolated: bool) {
        let mut best_stall: Option<f64> = None;
        let granted = if threads <= 1 {
            if isolated {
                delta.thread_cpu_ns.or(delta.cpu_ns)
            } else {
                delta.thread_cpu_ns
            }
        } else if isolated {
            delta.cpu_ns
        } else {
            None
        };

        let run_delay = if threads <= 1 {
            delta.thread_run_delay_ns.or(delta.run_delay_ns)
        } else if isolated {
            delta.run_delay_ns
        } else {
            None
        };
        if let (Some(delay_ns), Some(cpu_ns)) = (run_delay, granted)
            && cpu_ns > 0
        {
            let delay_stall = (delay_ns as f64 / cpu_ns as f64).min(MAX_SCARCITY_PRESSURE);
            if delay_stall.is_finite() {
                best_stall = Some(best_stall.map_or(delay_stall, |cur| cur.max(delay_stall)));
            }
        }

        if let Some(u_sys) = delta.sys_cpu_utilization
            && u_sys.is_finite()
        {
            let logical = HardwareProfile::current().logical_cores.max(1) as f64;
            let our_share = (threads.max(1) as f64 / logical).min(1.0);
            let other_busy = (u_sys - our_share).max(0.0);
            let sys_stall = psi_to_pressure(other_busy);
            if sys_stall.is_finite() {
                best_stall = Some(best_stall.map_or(sys_stall, |cur| cur.max(sys_stall)));
            }
        }
        if let Some(steal) = delta.sys_steal_fraction
            && steal.is_finite()
            && steal > 0.0
        {
            let steal_stall = psi_to_pressure(steal);
            if steal_stall.is_finite() {
                best_stall = Some(best_stall.map_or(steal_stall, |cur| cur.max(steal_stall)));
            }
        }
        if let Some(throttled) = delta.cgroup_throttle_fraction
            && throttled.is_finite()
            && throttled > 0.0
        {
            let cfs_stall = psi_to_pressure(throttled);
            if cfs_stall.is_finite() {
                best_stall = Some(best_stall.map_or(cfs_stall, |cur| cur.max(cfs_stall)));
            }
        }
        if let Some(stall) = best_stall {
            self.last_cpu_stall = Some(stall);
        }

        if !isolated {
            return;
        }

        if let Some(maj) = delta.major_page_faults {
            if maj > 0 && delta.wall_ns.is_finite() && delta.wall_ns > 0.0 {
                let rate_per_s = (maj as f64) / (delta.wall_ns * 1e-9).max(1e-4);
                let p = (rate_per_s / 50.0).min(MAX_SCARCITY_PRESSURE);
                self.major_fault_pressure = self.major_fault_pressure * 0.5 + p * 0.5;
            } else {
                self.major_fault_pressure *= 0.5;
                if self.major_fault_pressure < 1e-4 {
                    self.major_fault_pressure = 0.0;
                }
            }
        }

        let io_bytes = delta
            .io_read_bytes
            .unwrap_or(0)
            .saturating_add(delta.io_write_bytes.unwrap_or(0));
        let io_ops = delta
            .io_read_ops
            .unwrap_or(0)
            .saturating_add(delta.io_write_ops.unwrap_or(0));
        if (io_bytes >= MIN_IO_STALL_BYTES || io_ops > 0)
            && delta.wall_ns.is_finite()
            && delta.wall_ns > 0.0
        {
            // Divide summed multi-thread CPU time by active threads so multithreaded I/O wait isn't zeroed.
            let avg_thread_cpu = granted.unwrap_or(0) as f64 / (threads.max(1) as f64);
            let io_wait_ns = (delta.wall_ns - avg_thread_cpu).max(1.0);
            let avg_op_bytes = io_bytes.checked_div(io_ops).unwrap_or(io_bytes);

            if io_bytes >= MIN_IO_STALL_BYTES
                && (io_ops == 0 || avg_op_bytes >= SEQ_OP_THRESHOLD_BYTES)
            {
                let obs_bw = (io_bytes as f64 / delta.wall_ns).clamp(1e-4, 20.0);
                self.learned_io_bytes_per_ns = Some(match self.learned_io_bytes_per_ns {
                    Some(prev) if obs_bw > prev => prev * 0.5 + obs_bw * 0.5,
                    Some(prev) => (prev * 0.99 + obs_bw * 0.01).max(1e-3),
                    None => obs_bw.max(0.05),
                });
            }
            if io_ops > 0 && avg_op_bytes < SEQ_OP_THRESHOLD_BYTES {
                let eff_ops = (io_ops as f64 / threads.max(1) as f64).max(1.0);
                let obs_op_ns = (io_wait_ns / eff_ops).clamp(1_000.0, 5_000_000.0);
                self.learned_io_op_ns = Some(match self.learned_io_op_ns {
                    Some(prev) if obs_op_ns < prev => prev * 0.5 + obs_op_ns * 0.5,
                    Some(prev) => prev * 0.95 + obs_op_ns * 0.05,
                    None => obs_op_ns,
                });
            }

            let bw_ns = self.storage_bytes_per_ns();
            let op_ns = self.learned_io_op_ns.unwrap_or(DEFAULT_IO_OP_NS);
            let seq_ideal_ns = io_bytes as f64 / bw_ns;
            let iops_ideal_ns = (io_ops as f64 * op_ns) / (threads.max(1) as f64);
            let ideal_io_ns = (seq_ideal_ns + iops_ideal_ns).max(1.0);
            let io_stall =
                ((io_wait_ns - ideal_io_ns).max(0.0) / ideal_io_ns).min(MAX_SCARCITY_PRESSURE);
            if io_stall.is_finite() {
                self.last_io_stall = Some(io_stall);
            }
        }

        if let Some(e_uj) = delta.energy_uj
            && delta.wall_ns.is_finite()
            && delta.wall_ns >= 100_000.0
        {
            let watts = (e_uj as f64 * 1e-6) / (delta.wall_ns * 1e-9);
            if watts.is_finite() && watts >= 0.0 {
                self.sustained_watts = Some(match self.sustained_watts {
                    Some(prev) => prev * 0.8 + watts * 0.2,
                    None => watts,
                });
                // Lower-envelope package power at low CPU utilization estimates static idle baseline watts.
                if delta.energy_scope == EnergyScope::Package {
                    let cpu_duty = granted.unwrap_or(0) as f64 / delta.wall_ns;
                    if cpu_duty < 0.2 {
                        self.update_static_watts(watts);
                    }
                }
            }
        }
    }

    /// Learned sustained sequential storage bandwidth in bytes/ns (falls back to 500 MB/s prior).
    pub fn storage_bytes_per_ns(&self) -> f64 {
        self.learned_io_bytes_per_ns
            .unwrap_or(DEFAULT_STORAGE_BYTES_PER_NS)
            .max(1e-3)
    }

    /// Raw learned storage bandwidth in bytes/ns for calibration persistence (`None` if uncalibrated).
    pub fn learned_io_bytes_per_ns(&self) -> Option<f64> {
        self.learned_io_bytes_per_ns
    }

    /// Restore a persisted sequential storage bandwidth estimate in bytes/ns.
    pub fn set_learned_io_bytes_per_ns(&mut self, bytes_per_ns: f64) {
        if bytes_per_ns.is_finite() && bytes_per_ns > 0.0 {
            self.learned_io_bytes_per_ns = Some(bytes_per_ns.clamp(1e-3, 20.0));
        }
    }

    /// Latest CPU contention ratio observed from kernel run-queue delay, steal, or host utilization.
    pub fn cpu_stall(&self) -> Option<f64> {
        self.last_cpu_stall
    }

    /// Latest dual-regime storage I/O stall ratio observed from I/O spans.
    pub fn io_stall(&self) -> Option<f64> {
        self.last_io_stall
    }

    /// Filtered sustained package power draw in watts when energy counters are available.
    pub fn sustained_watts(&self) -> Option<f64> {
        self.sustained_watts
    }

    /// Estimated static/idle platform baseline power in watts for Race-to-Sleep crossover decisions.
    pub fn static_watts(&self) -> Option<f64> {
        self.static_watts
    }

    /// Inspect the tracked system memory intake trajectory.
    pub fn memory_trajectory(&self) -> &Trajectory {
        &self.mem_trajectory
    }

    /// Record a system memory, compressor, and battery-power snapshot over `dt_ns`.
    pub fn record_memory_sample(&mut self, sys: &SystemSnap, dt_ns: Option<f64>) {
        if let Some((_, used)) =
            effective_memory_pool(sys, cgroup_memory_limit(), None, self.last_rss_bytes)
        {
            self.mem_trajectory.observe(used as f64, dt_ns);
        }
        if let Some(ops) = sys.mem_compressor_ops {
            if let (Some(prev), Some(dt)) = (self.last_compressor_ops, dt_ns)
                && dt.is_finite()
                && dt > 0.0
            {
                let d_ops = ops.saturating_sub(prev);
                let ops_per_s = (d_ops as f64) / (dt * 1e-9).max(1e-3);
                let p = ((ops_per_s - 500.0).max(0.0) / 2_000.0).min(MAX_SCARCITY_PRESSURE);
                self.compressor_pressure = self.compressor_pressure * 0.7 + p * 0.3;
            }
            self.last_compressor_ops = Some(ops);
        }
        if let Some(bat_w) = sys.battery_power_watts
            && bat_w.is_finite()
            && bat_w > 0.0
        {
            self.update_static_watts(bat_w);
        }
    }

    /// Produce current `Observation`s for `cpu`, `memory`, `io`, and `power`.
    pub fn observations(&self, profile: &HardwareProfile) -> Vec<Observation> {
        self.observations_with_horizon(profile, 0.0)
    }

    /// Produce current `Observation`s reserving scale-invariant + braking memory over `horizon_ns`.
    pub fn observations_with_horizon(
        &self,
        profile: &HardwareProfile,
        horizon_ns: f64,
    ) -> Vec<Observation> {
        let sys = self.capture_system();
        self.observations_with_budget(profile, &sys, horizon_ns, None)
    }

    /// Produce `Observation`s from an already-captured `SystemSnap` (enables lock-free sensor sampling).
    pub fn observations_from_system(
        &self,
        profile: &HardwareProfile,
        sys: &SystemSnap,
        horizon_ns: f64,
    ) -> Vec<Observation> {
        self.observations_with_budget(profile, sys, horizon_ns, None)
    }

    /// Produce `Observation`s from `sys` enforcing optional declarative `Budget` caps.
    pub fn observations_with_budget(
        &self,
        profile: &HardwareProfile,
        sys: &SystemSnap,
        horizon_ns: f64,
        budget: Option<&Budget>,
    ) -> Vec<Observation> {
        let cpu_cap = profile.scan_thread_cap() as f64;
        let psi_cpu = sys.cpu_psi_some_avg10.map(|p| psi_to_pressure(p / 100.0));
        let mut cpu_obs = match (self.last_cpu_stall, psi_cpu) {
            (Some(s), Some(p)) => {
                Observation::of(Resource::CPU, Quantity::derived(s.max(p))).capacity(cpu_cap)
            }
            (Some(s), None) => {
                Observation::of(Resource::CPU, Quantity::derived(s)).capacity(cpu_cap)
            }
            (None, Some(p)) => {
                Observation::of(Resource::CPU, Quantity::measured(p)).capacity(cpu_cap)
            }
            (None, None) => Observation::of(Resource::CPU, Quantity::absent()).capacity(cpu_cap),
        };
        if let Some(b) = self.cpu_burstiness {
            cpu_obs = cpu_obs.burstiness(b);
        }

        let cg_limit = sys
            .cgroup_mem_limit_bytes
            .map(|n| n as usize)
            .or_else(cgroup_memory_limit);
        let budget_mem = budget.and_then(|b| b.max_memory_bytes);
        let eff_total = sys.mem_total_bytes.map(|t| {
            let t = cg_limit.map_or(t, |lim| t.min(lim as u64));
            budget_mem.map_or(t, |lim| t.min(lim as u64))
        });
        let reserve = if let Some(total) = eff_total {
            let calm = reserve_geometric(total as f64, profile.memory_quantum_bytes() as f64);
            let brake = if horizon_ns.is_finite() && horizon_ns > 0.0 {
                self.mem_trajectory.braking_distance(horizon_ns)
            } else {
                0.0
            };
            calm + brake
        } else {
            0.0
        };
        let extra_mem_pressure = self.major_fault_pressure + self.compressor_pressure;
        let mem_obs = memory_observation(
            sys,
            cg_limit,
            budget_mem,
            self.last_rss_bytes,
            reserve,
            extra_mem_pressure,
        );

        let io_cap = (self.storage_bytes_per_ns() * 1e9).max(1.0);
        let psi_io = sys.io_psi_some_avg10.map(|p| psi_to_pressure(p / 100.0));
        let wb_extra = dirty_writeback_pressure(sys.dirty_writeback_ratio);
        let io_obs = match (psi_io, self.last_io_stall) {
            (Some(p), Some(s)) => {
                let v = (p.max(s) + wb_extra).min(MAX_SCARCITY_PRESSURE);
                Observation::of(Resource::IO, Quantity::measured(v)).capacity(io_cap)
            }
            (Some(p), None) => {
                let v = (p + wb_extra).min(MAX_SCARCITY_PRESSURE);
                Observation::of(Resource::IO, Quantity::measured(v)).capacity(io_cap)
            }
            (None, Some(s)) => {
                let v = (s + wb_extra).min(MAX_SCARCITY_PRESSURE);
                Observation::of(Resource::IO, Quantity::derived(v)).capacity(io_cap)
            }
            (None, None) if wb_extra > 0.0 => {
                Observation::of(Resource::IO, Quantity::derived(wb_extra)).capacity(io_cap)
            }
            (None, None) => Observation::of(Resource::IO, Quantity::absent()).capacity(io_cap),
        };

        let power_obs = power_observation(sys, self.sustained_watts, budget);

        vec![cpu_obs, mem_obs, io_obs, power_obs]
    }

    fn update_static_watts(&mut self, watts: f64) {
        if !watts.is_finite() || watts <= 0.0 {
            return;
        }
        self.static_watts = Some(match self.static_watts {
            Some(prev) if watts < prev => prev * 0.5 + watts * 0.5,
            Some(prev) => prev * 0.98 + watts * 0.02,
            None => watts,
        });
    }
}

fn dirty_writeback_pressure(ratio: Option<f64>) -> f64 {
    match ratio {
        Some(r) if r.is_finite() && r > 0.05 => ((r - 0.05) * 10.0).min(MAX_SCARCITY_PRESSURE),
        _ => 0.0,
    }
}

fn power_observation(
    sys: &SystemSnap,
    sustained_watts: Option<f64>,
    budget: Option<&Budget>,
) -> Observation {
    let mut pressure: Option<f64> = match sys.ac_power {
        Some(true) => Some(0.0),
        Some(false) => {
            // Scale battery pressure smoothly from 1.0 (full) toward 2.0 (low battery).
            let low_extra = sys
                .battery_percent
                .map_or(0.0, |pct| ((50.0 - pct as f64).max(0.0)) / 50.0);
            Some(1.0 + low_extra)
        }
        None => None,
    };
    if sys.battery_saver == Some(true) {
        pressure = Some(pressure.unwrap_or(0.0) + 1.0);
    }
    if let Some(hr) = sys.thermal_headroom_ratio
        && hr.is_finite()
    {
        let clamped = hr.clamp(0.0, 1.0);
        if clamped < 0.5 {
            let thermal = ((0.5 - clamped) / 0.5) * 4.0;
            pressure = Some(pressure.unwrap_or(0.0) + thermal);
        } else if pressure.is_none() {
            pressure = Some(0.0);
        }
    }
    if let Some(temp) = sys.cpu_temp_c
        && temp.is_finite()
    {
        let ceiling = budget.and_then(|b| b.thermal_ceiling_c).unwrap_or(90.0);
        let warn = (ceiling - 15.0).max(40.0);
        if temp > warn {
            let over = ((temp - warn) / (ceiling - warn).max(5.0)).min(8.0);
            pressure = Some(pressure.unwrap_or(0.0) + over);
        } else if pressure.is_none() {
            pressure = Some(0.0);
        }
    }
    if let Some(fr) = sys.live_freq_ratio
        && fr.is_finite()
        && fr < 0.85
    {
        let throttle = ((0.85 - fr.max(0.1)) / 0.85) * 2.0;
        pressure = Some(pressure.unwrap_or(0.0) + throttle);
    }

    let active_watts = sustained_watts.or(sys.battery_power_watts);
    let max_watts = budget.and_then(|b| b.max_power_watts);
    if let (Some(w), Some(cap)) = (active_watts, max_watts)
        && w.is_finite()
        && cap > 0.0
    {
        let ratio = w / cap;
        let watts_p = if ratio >= 1.0 {
            1.0 + (ratio - 1.0) * 4.0
        } else if ratio > 0.7 {
            (ratio - 0.7) / 0.3
        } else {
            0.0
        };
        pressure = Some(pressure.unwrap_or(0.0) + watts_p);
    }

    let mut obs = match pressure {
        Some(p) => Observation::measured(Resource::POWER, p.min(MAX_SCARCITY_PRESSURE)),
        None => Observation::of(Resource::POWER, Quantity::absent()),
    };
    if let Some(cap) = max_watts {
        obs = obs.capacity(cap);
    }
    obs
}

pub(crate) fn effective_memory_pool(
    sys: &SystemSnap,
    cgroup_limit: Option<usize>,
    budget_max_bytes: Option<usize>,
    process_rss_bytes: Option<u64>,
) -> Option<(u64, u64)> {
    let (total, avail) = (sys.mem_total_bytes?, sys.mem_avail_bytes?);
    let cg_lim = sys
        .cgroup_mem_limit_bytes
        .or_else(|| cgroup_limit.map(|n| n as u64));
    let eff_total = cg_lim.map_or(total, |lim| total.min(lim));
    let mut eff_avail = avail.min(eff_total);
    let mut used = eff_total.saturating_sub(eff_avail);

    if let (Some(lim), Some(cur)) = (cg_lim, sys.cgroup_mem_current_bytes) {
        let cg_avail = lim.saturating_sub(cur);
        eff_avail = eff_avail.min(cg_avail);
        used = used.max(cur.min(lim));
    }
    if let (Some(c_total), Some(c_avail)) = (sys.commit_total_bytes, sys.commit_avail_bytes) {
        let commit_avail = c_avail.min(c_total);
        let commit_used = c_total.saturating_sub(commit_avail);
        eff_avail = eff_avail.min(commit_avail);
        used = used.max(commit_used);
    }
    if let Some(cap) = budget_max_bytes.map(|n| n as u64) {
        if let Some(rss) = process_rss_bytes {
            let b_avail = cap.saturating_sub(rss);
            let b_used = rss.min(cap);
            if b_avail < eff_avail {
                let host_scaled = if eff_avail > 0 {
                    ((used as f64 / eff_avail as f64) * b_avail as f64).round() as u64
                } else {
                    cap
                };
                eff_avail = b_avail;
                used = b_used.max(host_scaled);
            } else {
                used = used.max(b_used);
            }
        } else {
            eff_avail = eff_avail.min(cap);
            used = used.min(cap);
        }
    }
    Some((eff_avail, used))
}

fn memory_observation(
    sys: &SystemSnap,
    cgroup_limit: Option<usize>,
    budget_max_bytes: Option<usize>,
    process_rss_bytes: Option<u64>,
    reserve_bytes: f64,
    extra_pressure: f64,
) -> Observation {
    let comp_extra = match (sys.mem_compressed_bytes, sys.mem_total_bytes) {
        (Some(comp), Some(total)) if total > 0 => {
            let ratio = comp as f64 / total as f64;
            if ratio > 0.25 {
                (ratio - 0.25) * 4.0
            } else {
                0.0
            }
        }
        _ => 0.0,
    };
    let total_extra = (comp_extra
        + dirty_writeback_pressure(sys.dirty_writeback_ratio)
        + extra_pressure.max(0.0))
    .min(MAX_SCARCITY_PRESSURE);

    match effective_memory_pool(sys, cgroup_limit, budget_max_bytes, process_rss_bytes) {
        Some((eff_avail, used)) => {
            if eff_avail > 0 {
                let mut obs = Observation::from_headroom_with_reserve(
                    Resource::MEMORY,
                    used as f64,
                    eff_avail as f64,
                    reserve_bytes,
                );
                if total_extra > 0.0
                    && let Some(p) = obs.pressure.get()
                {
                    obs.pressure = Quantity::derived((p + total_extra).min(MAX_SCARCITY_PRESSURE));
                }
                obs
            } else {
                Observation::of(Resource::MEMORY, Quantity::derived(MAX_SCARCITY_PRESSURE))
                    .capacity(0.0)
            }
        }
        None => match sys.mem_psi_some_avg10 {
            Some(psi) => Observation::measured(
                Resource::MEMORY,
                (psi_to_pressure(psi / 100.0) + total_extra).min(MAX_SCARCITY_PRESSURE),
            ),
            None => Observation::of(Resource::MEMORY, Quantity::absent()),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn commit_headroom_tightens_memory_observation_when_physical_ram_is_free() {
        let gib = 1024u64 * 1024 * 1024;
        let phys_only = SystemSnap {
            mem_total_bytes: Some(64 * gib),
            mem_avail_bytes: Some(40 * gib),
            ..SystemSnap::default()
        };
        let tight_commit = SystemSnap {
            commit_total_bytes: Some(70 * gib),
            commit_avail_bytes: Some(2 * gib),
            ..phys_only
        };
        let o_phys = memory_observation(&phys_only, None, None, None, 0.0, 0.0);
        let o_tight = memory_observation(&tight_commit, None, None, None, 0.0, 0.0);
        assert_eq!(o_tight.capacity, Some((2 * gib) as f64));
        assert!(o_tight.pressure.get().unwrap() > o_phys.pressure.get().unwrap());
        assert_eq!(o_tight.pressure.get(), Some(68.0 / 2.0));
    }

    #[test]
    fn blocking_io_wait_is_not_misclassified_as_cpu_steal_and_multithread_io_tracks_stall() {
        let mut sensors = HostSensors::with_initial_stall(None);
        let delta = ProcessDelta {
            wall_ns: 20_000_000.0,
            cpu_ns: Some(2_000_000),
            thread_cpu_ns: Some(500_000),
            io_read_bytes: Some(4 * 4096),
            io_read_ops: Some(4),
            ..ProcessDelta::default()
        };
        sensors.record_delta(4, &delta);
        assert_eq!(sensors.cpu_stall(), None);
        assert!(sensors.io_stall().is_some_and(|s| s > 0.0));
    }

    #[test]
    fn budget_caps_tighten_memory_and_power_observations() {
        let mib = 1024u64 * 1024;
        let sys = SystemSnap {
            mem_total_bytes: Some(16_384 * mib),
            mem_avail_bytes: Some(12_000 * mib),
            ac_power: Some(true),
            thermal_headroom_ratio: Some(0.2),
            ..SystemSnap::default()
        };
        let mut sensors = HostSensors::new();
        sensors.last_rss_bytes = Some(480 * mib);
        sensors.sustained_watts = Some(18.0);
        let budget = Budget::new()
            .max_memory_bytes((512 * mib) as usize)
            .max_power_watts(10.0);
        let obs =
            sensors.observations_with_budget(HardwareProfile::fast(), &sys, 0.0, Some(&budget));
        let mem = obs.iter().find(|o| o.resource == Resource::MEMORY).unwrap();
        let pwr = obs.iter().find(|o| o.resource == Resource::POWER).unwrap();
        assert!(mem.capacity.unwrap() <= (32 * mib) as f64);
        assert_eq!(pwr.capacity, Some(10.0));
        assert!(pwr.pressure.get().unwrap() > 4.0);
    }
}
