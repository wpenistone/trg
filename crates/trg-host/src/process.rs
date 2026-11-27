use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use crate::hardware::HardwareProfile;

static LIVE_CLOCK_HZ: AtomicU64 = AtomicU64::new(0);

/// Attribution scope of energy counters reported by [`ProcessSnap`] and [`ProcessDelta`].
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum EnergyScope {
    /// No hardware energy counter is available on this host.
    #[default]
    Unavailable,
    /// Energy attributed specifically to this process (e.g. macOS `ri_billed_energy`).
    Process,
    /// Whole-package plus DRAM energy counter (e.g. Linux RAPL); includes system baseline draw.
    Package,
    /// Software DVFS-estimated energy derived from CPU time and live clock scaling.
    Estimated,
}

/// Point-in-time per-process, per-thread, and system CPU/resource counters.
#[derive(Clone, Copy, Debug)]
pub struct ProcessSnap {
    /// Monotonic timestamp of this snapshot.
    pub wall: Instant,
    /// Cumulative user + kernel CPU time across this process in nanoseconds.
    pub cpu_ns: Option<u64>,
    /// Cumulative user + kernel CPU time for the calling thread in nanoseconds.
    pub thread_cpu_ns: Option<u64>,
    /// Cumulative kernel run-queue wait delay for this process in nanoseconds (Linux schedstat).
    pub run_delay_ns: Option<u64>,
    thread_run_delay_ns: Option<u64>,
    /// Cumulative CPU cycles consumed by this process.
    pub cycles: Option<u64>,
    thread_cycles: Option<u64>,
    sys_cpu_ticks: Option<(u64, u64)>,
    sys_steal_ticks: Option<(u64, u64)>,
    cgroup_cpu_us: Option<(u64, u64)>,
    /// Current resident set size in bytes.
    pub rss_bytes: Option<u64>,
    /// Current process committed virtual memory in bytes.
    pub commit_bytes: Option<u64>,
    /// Per-thread net allocated bytes when [`crate::TrackingAlloc`] is installed.
    pub thread_alloc_bytes: Option<i64>,
    /// Per-thread cumulative gross allocated bytes when [`crate::TrackingAlloc`] is installed.
    pub thread_alloc_gross_bytes: Option<u64>,
    /// Cumulative page faults.
    pub page_faults: Option<u64>,
    /// Cumulative hard/major page faults (disk/swap backed).
    pub major_page_faults: Option<u64>,
    /// Cumulative storage bytes read.
    pub io_read_bytes: Option<u64>,
    /// Cumulative storage bytes written.
    pub io_write_bytes: Option<u64>,
    /// Cumulative read I/O operations.
    pub io_read_ops: Option<u64>,
    /// Cumulative write I/O operations.
    pub io_write_ops: Option<u64>,
    /// Monotonic unwrapped energy counter in microjoules.
    pub energy_uj: Option<u64>,
    /// Attribution scope of `energy_uj` (process-scoped vs package-wide).
    pub energy_scope: EnergyScope,
}

impl ProcessSnap {
    /// Lightweight wall-clock-only snapshot (~15ns, zero OS counter syscalls) for sub-ms fast paths.
    pub fn wall_only() -> Self {
        Self {
            wall: Instant::now(),
            cpu_ns: None,
            thread_cpu_ns: None,
            run_delay_ns: None,
            thread_run_delay_ns: None,
            cycles: None,
            thread_cycles: None,
            sys_cpu_ticks: None,
            sys_steal_ticks: None,
            cgroup_cpu_us: None,
            rss_bytes: None,
            commit_bytes: None,
            thread_alloc_bytes: None,
            thread_alloc_gross_bytes: None,
            page_faults: None,
            major_page_faults: None,
            io_read_bytes: None,
            io_write_bytes: None,
            io_read_ops: None,
            io_write_ops: None,
            energy_uj: None,
            energy_scope: EnergyScope::Unavailable,
        }
    }

    /// Capture current process, thread, and system counters; unavailable fields stay `None`.
    pub fn capture() -> Self {
        let mem = mem_info();
        let io = io_stats();
        let (sys_ticks, steal_ticks) = sys_cpu_and_steal_ticks();
        let (energy_uj, energy_scope) = energy_uj_with_scope();
        Self {
            wall: Instant::now(),
            cpu_ns: cpu_time_ns(),
            thread_cpu_ns: thread_cpu_time_ns(),
            run_delay_ns: process_run_delay_ns(),
            thread_run_delay_ns: thread_run_delay_ns(),
            cycles: process_cycles(),
            thread_cycles: thread_cycles(),
            sys_cpu_ticks: sys_ticks,
            sys_steal_ticks: steal_ticks,
            cgroup_cpu_us: crate::topology::cgroup_cpu_stat_us(),
            rss_bytes: mem.0,
            commit_bytes: mem.1,
            thread_alloc_bytes: crate::alloc_track::thread_alloc_net_bytes(),
            thread_alloc_gross_bytes: crate::alloc_track::thread_alloc_gross_bytes(),
            page_faults: mem.2,
            major_page_faults: mem.3,
            io_read_bytes: io.0,
            io_write_bytes: io.1,
            io_read_ops: io.2,
            io_write_ops: io.3,
            energy_uj,
            energy_scope,
        }
    }

    /// Capture counters for another process identified by OS `pid` (e.g. a benchmarked child process).
    pub fn capture_pid(pid: u32) -> Option<Self> {
        if pid == 0 {
            return None;
        }
        if pid == std::process::id() {
            return Some(Self::capture());
        }
        capture_external_pid(pid)
    }

    /// Difference from `self` to a `later` snapshot.
    pub fn delta(&self, later: &Self) -> ProcessDelta {
        let wall_ns = later.wall.saturating_duration_since(self.wall).as_nanos() as f64;
        let cycles = sub_delta(self.cycles, later.cycles);
        let thread_cyc = sub_delta(self.thread_cycles, later.thread_cycles);
        let cpu_ns = resolve_cpu_ns(self.cpu_ns, later.cpu_ns, cycles);
        let thread_cpu_ns = resolve_cpu_ns(self.thread_cpu_ns, later.thread_cpu_ns, thread_cyc);
        let sys_cpu_utilization = tick_fraction(self.sys_cpu_ticks, later.sys_cpu_ticks);
        let sys_steal_fraction = tick_fraction(self.sys_steal_ticks, later.sys_steal_ticks);
        let cgroup_throttle_fraction = match (self.cgroup_cpu_us, later.cgroup_cpu_us) {
            (Some((th0, u0)), Some((th1, u1))) => {
                let d_th = th1.saturating_sub(th0);
                let d_u = u1.saturating_sub(u0);
                let denom = d_th.saturating_add(d_u);
                (denom > 0).then_some((d_th as f64 / denom as f64).clamp(0.0, 1.0))
            }
            _ => None,
        };
        let rss_delta_bytes = signed_delta(self.rss_bytes, later.rss_bytes);
        let commit_delta_bytes = signed_delta(self.commit_bytes, later.commit_bytes);
        let thread_alloc_delta_bytes = match (self.thread_alloc_bytes, later.thread_alloc_bytes) {
            (Some(a), Some(b)) => Some(b.saturating_sub(a)),
            _ => None,
        };
        let energy_uj = sub_delta(self.energy_uj, later.energy_uj);
        let energy_scope = if energy_uj.is_some() && self.energy_scope == later.energy_scope {
            later.energy_scope
        } else {
            EnergyScope::Unavailable
        };
        ProcessDelta {
            wall_ns,
            cpu_ns,
            thread_cpu_ns,
            run_delay_ns: sub_delta(self.run_delay_ns, later.run_delay_ns),
            thread_run_delay_ns: sub_delta(self.thread_run_delay_ns, later.thread_run_delay_ns),
            cycles,
            sys_cpu_utilization,
            sys_steal_fraction,
            cgroup_throttle_fraction,
            rss_delta_bytes,
            commit_delta_bytes,
            thread_alloc_delta_bytes,
            thread_alloc_gross_delta_bytes: sub_delta(
                self.thread_alloc_gross_bytes,
                later.thread_alloc_gross_bytes,
            ),
            page_faults: sub_delta(self.page_faults, later.page_faults),
            major_page_faults: sub_delta(self.major_page_faults, later.major_page_faults),
            io_read_bytes: sub_delta(self.io_read_bytes, later.io_read_bytes),
            io_write_bytes: sub_delta(self.io_write_bytes, later.io_write_bytes),
            io_read_ops: sub_delta(self.io_read_ops, later.io_read_ops),
            io_write_ops: sub_delta(self.io_write_ops, later.io_write_ops),
            energy_uj,
            energy_scope,
        }
    }
}

/// Resource delta across one executed work span.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ProcessDelta {
    /// Elapsed wall-clock duration in nanoseconds.
    pub wall_ns: f64,
    /// CPU time granted to this process in nanoseconds.
    pub cpu_ns: Option<u64>,
    /// CPU time granted to the calling thread in nanoseconds.
    pub thread_cpu_ns: Option<u64>,
    /// Kernel run-queue wait delay incurred by this process in nanoseconds.
    pub run_delay_ns: Option<u64>,
    /// Kernel run-queue wait delay incurred by the calling thread in nanoseconds.
    pub thread_run_delay_ns: Option<u64>,
    /// CPU cycles elapsed across this process during the span.
    pub cycles: Option<u64>,
    /// Fraction `[0.0, 1.0]` of total host CPU capacity busy across the span.
    pub sys_cpu_utilization: Option<f64>,
    /// Fraction `[0.0, 1.0]` of host CPU ticks stolen by a hypervisor (Linux VMs).
    pub sys_steal_fraction: Option<f64>,
    /// Fraction `[0.0, 1.0]` of cgroup CPU time spent CFS-throttled (Linux containers).
    pub cgroup_throttle_fraction: Option<f64>,
    /// Signed change in resident memory in bytes.
    pub rss_delta_bytes: Option<i64>,
    /// Signed change in committed virtual memory in bytes.
    pub commit_delta_bytes: Option<i64>,
    /// Exact per-thread net bytes allocated during the span when [`crate::TrackingAlloc`] is active.
    pub thread_alloc_delta_bytes: Option<i64>,
    /// Exact per-thread gross bytes allocated during the span when [`crate::TrackingAlloc`] is active.
    pub thread_alloc_gross_delta_bytes: Option<u64>,
    /// Page faults incurred during the span.
    pub page_faults: Option<u64>,
    /// Hard/major page faults backed by disk/swap during the span.
    pub major_page_faults: Option<u64>,
    /// Bytes read from storage during the span.
    pub io_read_bytes: Option<u64>,
    /// Bytes written to storage during the span.
    pub io_write_bytes: Option<u64>,
    /// Read I/O operations executed during the span.
    pub io_read_ops: Option<u64>,
    /// Write I/O operations executed during the span.
    pub io_write_ops: Option<u64>,
    /// Energy consumed in microjoules.
    pub energy_uj: Option<u64>,
    /// Attribution scope of `energy_uj`.
    pub energy_scope: EnergyScope,
}

impl ProcessDelta {
    /// Construct a lightweight wall-clock-only delta for strided sub-ms spans.
    pub fn wall_only(wall_ns: f64) -> Self {
        Self {
            wall_ns,
            ..Self::default()
        }
    }

    /// Return measured `energy_uj` or a DVFS cubic dynamic power fallback (`P ~ (f/f_nom)^3`).
    pub fn energy_uj_or_estimated(
        &self,
        nominal_tdp_watts: f64,
        nominal_hz: f64,
    ) -> Option<(u64, EnergyScope)> {
        if let Some(e) = self.energy_uj
            && self.energy_scope != EnergyScope::Unavailable
        {
            return Some((e, self.energy_scope));
        }
        if !nominal_tdp_watts.is_finite() || nominal_tdp_watts <= 0.0 {
            return None;
        }
        let cpu_ns = match self.cpu_ns.or(self.thread_cpu_ns) {
            Some(ns) if ns > 0 => ns as f64,
            _ if self.wall_ns >= 500_000.0 => {
                let cyc = self.cycles.filter(|&c| c > 0)?;
                if !nominal_hz.is_finite() || nominal_hz <= 0.0 {
                    return None;
                }
                (cyc as f64 / nominal_hz) * 1e9
            }
            _ => return None,
        };
        let f_ratio = live_clock_ratio(nominal_hz).unwrap_or(1.0).clamp(0.2, 2.0);
        let cores = HardwareProfile::current().physical_cores.max(1) as f64;
        let per_core_watts = nominal_tdp_watts / cores;
        let uj = (per_core_watts * f_ratio.powi(3) * (cpu_ns * 1e-9) * 1e6).round();
        (uj.is_finite() && uj >= 0.0).then_some((uj as u64, EnergyScope::Estimated))
    }
}

/// Ratio `live_clock_hz / nominal_hz` from OS DVFS sensors or cycle recalibration.
pub fn live_clock_ratio(nominal_hz: f64) -> Option<f64> {
    if let Some(os_ratio) = crate::system::os_live_freq_ratio() {
        return Some(os_ratio.clamp(0.1, 4.0));
    }
    if !nominal_hz.is_finite() || nominal_hz <= 0.0 {
        return None;
    }
    let bits = LIVE_CLOCK_HZ.load(Ordering::Relaxed);
    if bits == 0 {
        return None;
    }
    let hz = f64::from_bits(bits);
    if hz.is_finite() && hz >= 0.4e9 {
        Some((hz / nominal_hz).clamp(0.1, 4.0))
    } else {
        None
    }
}

fn live_clock_hz() -> f64 {
    let bits = LIVE_CLOCK_HZ.load(Ordering::Relaxed);
    if bits != 0 {
        let hz = f64::from_bits(bits);
        if hz.is_finite() && hz >= 0.4e9 {
            return hz;
        }
    }
    HardwareProfile::current().clock_hz.max(1e9)
}

fn calibrate_clock_hz(cycles: u64, os_ns: u64) {
    if cycles == 0 || os_ns == 0 {
        return;
    }
    let observed = (cycles as f64) / (os_ns as f64 * 1e-9);
    if !(0.4e9..10.0e9).contains(&observed) {
        return;
    }
    let prev_bits = LIVE_CLOCK_HZ.load(Ordering::Relaxed);
    let next = if prev_bits == 0 {
        observed
    } else {
        let prev = f64::from_bits(prev_bits);
        if prev.is_finite() && (0.4e9..10.0e9).contains(&prev) {
            prev * 0.75 + observed * 0.25
        } else {
            observed
        }
    };
    LIVE_CLOCK_HZ.store(next.to_bits(), Ordering::Relaxed);
}

fn resolve_cpu_ns(before: Option<u64>, after: Option<u64>, cycles: Option<u64>) -> Option<u64> {
    let os_ns = sub_delta(before, after);
    // On Windows, keep smooth cycle-counter resolution across short spans while recalibrating on >=64ms spans.
    #[cfg(windows)]
    {
        if let Some(c) = cycles {
            if let Some(ns) = os_ns
                && ns >= 64_000_000
            {
                calibrate_clock_hz(c, ns);
            }
            if c == 0 {
                return Some(0);
            }
            let hz = live_clock_hz();
            let est = (c as f64 / (hz * 1e-9)).round() as u64;
            return Some(est.max(1));
        }
    }
    #[cfg(not(windows))]
    {
        let _ = (
            cycles,
            live_clock_hz as fn() -> f64,
            calibrate_clock_hz as fn(u64, u64),
        );
    }
    os_ns
}

fn tick_fraction(before: Option<(u64, u64)>, after: Option<(u64, u64)>) -> Option<f64> {
    match (before, after) {
        (Some((b0, t0)), Some((b1, t1))) => {
            let dt = t1.saturating_sub(t0);
            if dt > 0 {
                let db = b1.saturating_sub(b0);
                Some((db as f64 / dt as f64).clamp(0.0, 1.0))
            } else {
                None
            }
        }
        _ => None,
    }
}

fn sub_delta(before: Option<u64>, after: Option<u64>) -> Option<u64> {
    match (before, after) {
        (Some(a), Some(b)) => Some(b.saturating_sub(a)),
        _ => None,
    }
}

#[cfg(any(test, target_os = "linux"))]
fn wrap_energy_delta(prev: u64, cur: u64, max_range: u64) -> u64 {
    if cur >= prev {
        cur - prev
    } else if max_range > prev {
        (max_range - prev).saturating_add(cur)
    } else {
        0
    }
}

fn signed_delta(before: Option<u64>, after: Option<u64>) -> Option<i64> {
    match (before, after) {
        (Some(b), Some(a)) => i64::try_from(a)
            .ok()
            .zip(i64::try_from(b).ok())
            .map(|(av, bv)| av.saturating_sub(bv)),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
fn process_run_delay_ns() -> Option<u64> {
    let raw = std::fs::read_to_string("/proc/self/schedstat").ok()?;
    parse_schedstat_run_delay_ns(&raw)
}

#[cfg(target_os = "linux")]
fn thread_run_delay_ns() -> Option<u64> {
    let raw = std::fs::read_to_string("/proc/thread-self/schedstat").ok()?;
    parse_schedstat_run_delay_ns(&raw)
}

#[cfg(not(target_os = "linux"))]
fn process_run_delay_ns() -> Option<u64> {
    None
}

#[cfg(not(target_os = "linux"))]
fn thread_run_delay_ns() -> Option<u64> {
    None
}

#[cfg(any(test, target_os = "linux"))]
fn parse_schedstat_run_delay_ns(raw: &str) -> Option<u64> {
    raw.split_whitespace().nth(1)?.parse::<u64>().ok()
}

#[cfg(windows)]
fn cpu_time_ns() -> Option<u64> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut core::ffi::c_void;
        fn GetProcessTimes(
            h: *mut core::ffi::c_void,
            c: *mut u64,
            e: *mut u64,
            k: *mut u64,
            u: *mut u64,
        ) -> i32;
    }
    unsafe {
        let (mut c, mut e, mut k, mut u) = (0u64, 0u64, 0u64, 0u64);
        if GetProcessTimes(GetCurrentProcess(), &mut c, &mut e, &mut k, &mut u) != 0 {
            Some(k.saturating_add(u).saturating_mul(100))
        } else {
            None
        }
    }
}

#[cfg(unix)]
fn cpu_time_ns() -> Option<u64> {
    let self_ns = clock_ns(libc::CLOCK_PROCESS_CPUTIME_ID)?;
    let child_ns = child_cpu_ns().unwrap_or(0);
    Some(self_ns.saturating_add(child_ns))
}

#[cfg(unix)]
fn child_cpu_ns() -> Option<u64> {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::getrusage(libc::RUSAGE_CHILDREN, &mut ru) };
    if rc != 0 {
        return None;
    }
    let u = (ru.ru_utime.tv_sec.max(0) as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add((ru.ru_utime.tv_usec.max(0) as u64).saturating_mul(1_000));
    let s = (ru.ru_stime.tv_sec.max(0) as u64)
        .saturating_mul(1_000_000_000)
        .saturating_add((ru.ru_stime.tv_usec.max(0) as u64).saturating_mul(1_000));
    Some(u.saturating_add(s))
}

#[cfg(windows)]
fn thread_cpu_time_ns() -> Option<u64> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThread() -> *mut core::ffi::c_void;
        fn GetThreadTimes(
            h: *mut core::ffi::c_void,
            c: *mut u64,
            e: *mut u64,
            k: *mut u64,
            u: *mut u64,
        ) -> i32;
    }
    unsafe {
        let (mut c, mut e, mut k, mut u) = (0u64, 0u64, 0u64, 0u64);
        if GetThreadTimes(GetCurrentThread(), &mut c, &mut e, &mut k, &mut u) != 0 {
            Some(k.saturating_add(u).saturating_mul(100))
        } else {
            None
        }
    }
}

#[cfg(unix)]
fn thread_cpu_time_ns() -> Option<u64> {
    clock_ns(libc::CLOCK_THREAD_CPUTIME_ID)
}

#[cfg(unix)]
fn clock_ns(id: libc::clockid_t) -> Option<u64> {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    let rc = unsafe { libc::clock_gettime(id, &mut ts) };
    if rc == 0 && ts.tv_sec >= 0 && ts.tv_nsec >= 0 {
        Some((ts.tv_sec as u64).saturating_mul(1_000_000_000) + (ts.tv_nsec as u64))
    } else {
        None
    }
}

#[cfg(windows)]
fn process_cycles() -> Option<u64> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut core::ffi::c_void;
        fn QueryProcessCycleTime(h: *mut core::ffi::c_void, c: *mut u64) -> i32;
    }
    unsafe {
        let mut c = 0u64;
        (QueryProcessCycleTime(GetCurrentProcess(), &mut c) != 0).then_some(c)
    }
}

#[cfg(target_os = "macos")]
fn macos_rusage_v4_pid(pid: libc::c_int) -> Option<libc::rusage_info_v4> {
    let mut info: libc::rusage_info_v4 = unsafe { std::mem::zeroed() };
    let rc = unsafe {
        libc::proc_pid_rusage(
            pid,
            libc::RUSAGE_INFO_V4,
            (&mut info as *mut libc::rusage_info_v4).cast::<libc::rusage_info_t>(),
        )
    };
    (rc == 0).then_some(info)
}

#[cfg(target_os = "macos")]
fn macos_rusage_v4() -> Option<libc::rusage_info_v4> {
    macos_rusage_v4_pid(unsafe { libc::getpid() })
}

#[cfg(target_os = "macos")]
fn process_cycles() -> Option<u64> {
    macos_rusage_v4().and_then(|info| (info.ri_cycles > 0).then_some(info.ri_cycles))
}

#[cfg(all(not(windows), not(target_os = "macos")))]
fn process_cycles() -> Option<u64> {
    None
}

#[cfg(windows)]
fn thread_cycles() -> Option<u64> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThread() -> *mut core::ffi::c_void;
        fn QueryThreadCycleTime(h: *mut core::ffi::c_void, c: *mut u64) -> i32;
    }
    unsafe {
        let mut c = 0u64;
        (QueryThreadCycleTime(GetCurrentThread(), &mut c) != 0).then_some(c)
    }
}

#[cfg(not(windows))]
fn thread_cycles() -> Option<u64> {
    None
}

type TickPair = Option<(u64, u64)>;

#[cfg(windows)]
fn sys_cpu_and_steal_ticks() -> (TickPair, TickPair) {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetSystemTimes(idle: *mut u64, kernel: *mut u64, user: *mut u64) -> i32;
    }
    unsafe {
        let (mut idle, mut kernel, mut user) = (0u64, 0u64, 0u64);
        if GetSystemTimes(&mut idle, &mut kernel, &mut user) != 0 {
            let total = kernel.saturating_add(user);
            let busy = total.saturating_sub(idle);
            (Some((busy, total)), None)
        } else {
            (None, None)
        }
    }
}

#[cfg(target_os = "linux")]
fn sys_cpu_and_steal_ticks() -> (TickPair, TickPair) {
    let Ok(raw) = std::fs::read_to_string("/proc/stat") else {
        return (None, None);
    };
    parse_proc_stat_cpu_and_steal(&raw)
}

#[cfg(target_os = "macos")]
fn sys_cpu_and_steal_ticks() -> (TickPair, TickPair) {
    let mut info: libc::host_cpu_load_info = unsafe { std::mem::zeroed() };
    let mut count = libc::HOST_CPU_LOAD_INFO_COUNT;
    let host = unsafe { libc::mach_host_self() };
    let rc = unsafe {
        libc::host_statistics(
            host,
            libc::HOST_CPU_LOAD_INFO,
            (&mut info as *mut libc::host_cpu_load_info).cast::<libc::integer_t>(),
            &mut count,
        )
    };
    unsafe {
        libc::mach_port_deallocate(libc::mach_task_self(), host);
    }
    if rc != libc::KERN_SUCCESS {
        return (None, None);
    }
    let user = info.cpu_ticks[libc::CPU_STATE_USER as usize] as u64;
    let sys = info.cpu_ticks[libc::CPU_STATE_SYSTEM as usize] as u64;
    let idle = info.cpu_ticks[libc::CPU_STATE_IDLE as usize] as u64;
    let nice = info.cpu_ticks[libc::CPU_STATE_NICE as usize] as u64;
    let busy = user.saturating_add(sys).saturating_add(nice);
    let total = busy.saturating_add(idle);
    ((total > 0).then_some((busy, total)), None)
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn sys_cpu_and_steal_ticks() -> (TickPair, TickPair) {
    (None, None)
}

#[cfg(any(test, target_os = "linux"))]
fn parse_proc_stat_cpu_and_steal(raw: &str) -> (TickPair, TickPair) {
    let Some(line) = raw.lines().find(|l| l.starts_with("cpu ")) else {
        return (None, None);
    };
    let mut total = 0u64;
    let mut idle_all = 0u64;
    let mut steal = None;
    for (idx, tok) in line.split_whitespace().skip(1).enumerate() {
        let Ok(val) = tok.parse::<u64>() else {
            return (None, None);
        };
        total = total.saturating_add(val);
        if idx == 3 || idx == 4 {
            idle_all = idle_all.saturating_add(val);
        } else if idx == 7 {
            steal = Some(val);
        }
    }
    if total == 0 {
        return (None, None);
    }
    let busy = Some((total.saturating_sub(idle_all), total));
    let st = steal.map(|s| (s, total));
    (busy, st)
}

#[cfg(windows)]
fn mem_info() -> (Option<u64>, Option<u64>, Option<u64>, Option<u64>) {
    #[link(name = "psapi")]
    unsafe extern "system" {
        fn GetProcessMemoryInfo(h: *mut core::ffi::c_void, info: *mut MemCounters, cb: u32) -> i32;
    }
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut core::ffi::c_void;
    }
    #[repr(C)]
    struct MemCounters {
        cb: u32,
        faults: u32,
        peak_ws: usize,
        ws: usize,
        _pools: [usize; 4],
        pagefile: usize,
        peak_pagefile: usize,
    }
    unsafe {
        let mut m: MemCounters = std::mem::zeroed();
        m.cb = std::mem::size_of::<MemCounters>() as u32;
        if GetProcessMemoryInfo(GetCurrentProcess(), &mut m, m.cb) != 0 {
            (
                Some(m.ws as u64),
                Some(m.pagefile as u64),
                Some(m.faults as u64),
                None,
            )
        } else {
            (None, None, None, None)
        }
    }
}

#[cfg(target_os = "linux")]
fn mem_info() -> (Option<u64>, Option<u64>, Option<u64>, Option<u64>) {
    linux_mem_info_for("/proc/self")
}

#[cfg(target_os = "linux")]
fn linux_mem_info_for(base: &str) -> (Option<u64>, Option<u64>, Option<u64>, Option<u64>) {
    let status = std::fs::read_to_string(format!("{base}/status")).ok();
    let rss = status.as_deref().and_then(|s| {
        s.lines()
            .find_map(|line| line.strip_prefix("VmRSS:"))
            .and_then(|v| v.split_whitespace().next()?.parse::<u64>().ok())
            .map(|kb| kb.saturating_mul(1024))
    });
    let commit = status.as_deref().and_then(|s| {
        let mut sum_kb = 0u64;
        let mut found = false;
        for line in s.lines() {
            if let Some(v) = line
                .strip_prefix("VmData:")
                .or_else(|| line.strip_prefix("VmStk:"))
                && let Some(kb) = v
                    .split_whitespace()
                    .next()
                    .and_then(|t| t.parse::<u64>().ok())
            {
                sum_kb = sum_kb.saturating_add(kb);
                found = true;
            }
        }
        found.then_some(sum_kb.saturating_mul(1024))
    });
    let (faults, maj_faults) = std::fs::read_to_string(format!("{base}/stat"))
        .ok()
        .and_then(|s| {
            let rest = s.get(s.rfind(')')? + 2..)?;
            let p: Vec<&str> = rest.split_whitespace().collect();
            let minflt: u64 = p.get(7)?.parse().ok()?;
            let majflt: u64 = p.get(9)?.parse().ok()?;
            Some((Some(minflt.saturating_add(majflt)), Some(majflt)))
        })
        .unwrap_or((None, None));
    (rss, commit, faults, maj_faults)
}

#[cfg(target_os = "macos")]
fn mem_info() -> (Option<u64>, Option<u64>, Option<u64>, Option<u64>) {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    let (faults, maj) = if rc == 0 {
        let maj = ru.ru_majflt.max(0) as u64;
        let min = ru.ru_minflt.max(0) as u64;
        (Some(maj.saturating_add(min)), Some(maj))
    } else {
        (None, None)
    };
    if let Some(info) = macos_rusage_v4_pid(unsafe { libc::getpid() }) {
        (
            Some(info.ri_resident_size),
            Some(info.ri_phys_footprint),
            faults,
            maj,
        )
    } else {
        (None, None, faults, maj)
    }
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn mem_info() -> (Option<u64>, Option<u64>, Option<u64>, Option<u64>) {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    let rc = unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    let (faults, maj) = if rc == 0 {
        let maj = ru.ru_majflt.max(0) as u64;
        let min = ru.ru_minflt.max(0) as u64;
        (Some(maj.saturating_add(min)), Some(maj))
    } else {
        (None, None)
    };
    (None, None, faults, maj)
}

type IoStats = (Option<u64>, Option<u64>, Option<u64>, Option<u64>);

#[cfg(windows)]
fn io_stats() -> IoStats {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcess() -> *mut core::ffi::c_void;
        fn GetProcessIoCounters(h: *mut core::ffi::c_void, io: *mut Io) -> i32;
    }
    #[repr(C)]
    struct Io {
        read_ops: u64,
        write_ops: u64,
        _other_ops: u64,
        read_b: u64,
        write_b: u64,
        _other_b: u64,
    }
    unsafe {
        let mut io: Io = std::mem::zeroed();
        if GetProcessIoCounters(GetCurrentProcess(), &mut io) != 0 {
            (
                Some(io.read_b),
                Some(io.write_b),
                Some(io.read_ops),
                Some(io.write_ops),
            )
        } else {
            (None, None, None, None)
        }
    }
}

#[cfg(target_os = "linux")]
fn io_stats() -> IoStats {
    linux_io_stats_for("/proc/self/io")
}

#[cfg(any(test, target_os = "linux"))]
fn parse_linux_proc_io(s: &str) -> IoStats {
    let (mut rb, mut wb, mut ro, mut wo) = (None, None, None, None);
    for line in s.lines() {
        if let Some(v) = line.strip_prefix("read_bytes: ") {
            rb = v.trim().parse().ok();
        } else if let Some(v) = line.strip_prefix("write_bytes: ") {
            wb = v.trim().parse().ok();
        } else if let Some(v) = line.strip_prefix("syscr: ") {
            ro = v.trim().parse().ok();
        } else if let Some(v) = line.strip_prefix("syscw: ") {
            wo = v.trim().parse().ok();
        }
    }
    (rb, wb, ro, wo)
}

#[cfg(target_os = "linux")]
fn linux_io_stats_for(path: &str) -> IoStats {
    let Ok(s) = std::fs::read_to_string(path) else {
        return (None, None, None, None);
    };
    parse_linux_proc_io(&s)
}

#[cfg(target_os = "macos")]
fn io_stats() -> IoStats {
    match macos_rusage_v4() {
        Some(info) => (
            Some(info.ri_diskio_bytesread),
            Some(info.ri_diskio_byteswritten),
            None,
            None,
        ),
        None => (None, None, None, None),
    }
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn io_stats() -> IoStats {
    (None, None, None, None)
}

#[cfg(target_os = "linux")]
fn energy_uj_with_scope() -> (Option<u64>, EnergyScope) {
    use std::collections::BTreeMap;
    use std::sync::{LazyLock, Mutex};

    struct RaplState {
        last_raw: BTreeMap<String, u64>,
        cumulative_uj: u64,
    }
    static RAPL: LazyLock<Mutex<RaplState>> = LazyLock::new(|| {
        Mutex::new(RaplState {
            last_raw: BTreeMap::new(),
            cumulative_uj: 0,
        })
    });

    let domains = discover_rapl_domains();
    if domains.is_empty() {
        return (None, EnergyScope::Unavailable);
    }
    let mut state = RAPL.lock().unwrap_or_else(|e| e.into_inner());
    let mut read_any = false;
    for (id, energy_path, max_path) in domains {
        let Ok(raw_s) = std::fs::read_to_string(&energy_path) else {
            continue;
        };
        let Ok(cur) = raw_s.trim().parse::<u64>() else {
            continue;
        };
        let max_range = std::fs::read_to_string(&max_path)
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        read_any = true;
        if let Some(&prev) = state.last_raw.get(&id) {
            let delta = wrap_energy_delta(prev, cur, max_range);
            state.cumulative_uj = state.cumulative_uj.saturating_add(delta);
        } else {
            state.cumulative_uj = state.cumulative_uj.saturating_add(cur);
        }
        state.last_raw.insert(id, cur);
    }
    if read_any {
        (Some(state.cumulative_uj), EnergyScope::Package)
    } else {
        (None, EnergyScope::Unavailable)
    }
}

#[cfg(target_os = "linux")]
fn discover_rapl_domains() -> Vec<(String, std::path::PathBuf, std::path::PathBuf)> {
    let mut out = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for root in ["/sys/class/powercap/intel-rapl", "/sys/class/powercap"] {
        let Ok(entries) = std::fs::read_dir(root) else {
            continue;
        };
        for entry in entries.flatten() {
            let dir = entry.path();
            let name_os = entry.file_name();
            let Some(fname) = name_os.to_str() else {
                continue;
            };
            if !fname.starts_with("intel-rapl:") {
                continue;
            }
            let domain_name = std::fs::read_to_string(dir.join("name"))
                .map(|s| s.trim().to_ascii_lowercase())
                .unwrap_or_default();
            // Sum package and separate DRAM domains only; skip core/uncore/psys to avoid double-counting.
            let include = domain_name.starts_with("package-")
                || domain_name == "dram"
                || (domain_name.is_empty() && fname.matches(':').count() == 1);
            if !include || !seen.insert(fname.to_owned()) {
                continue;
            }
            let e_path = dir.join("energy_uj");
            if e_path.exists() {
                out.push((fname.to_owned(), e_path, dir.join("max_energy_range_uj")));
            }
        }
    }
    out
}

#[cfg(target_os = "macos")]
fn energy_uj_with_scope() -> (Option<u64>, EnergyScope) {
    match macos_rusage_v4()
        .and_then(|info| (info.ri_billed_energy > 0).then_some(info.ri_billed_energy / 1_000))
    {
        Some(uj) => (Some(uj), EnergyScope::Process),
        None => (None, EnergyScope::Unavailable),
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn energy_uj_with_scope() -> (Option<u64>, EnergyScope) {
    (None, EnergyScope::Unavailable)
}

#[cfg(windows)]
fn capture_external_pid(pid: u32) -> Option<ProcessSnap> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut core::ffi::c_void;
        fn CloseHandle(h: *mut core::ffi::c_void) -> i32;
        fn GetProcessTimes(
            h: *mut core::ffi::c_void,
            c: *mut u64,
            e: *mut u64,
            k: *mut u64,
            u: *mut u64,
        ) -> i32;
        fn QueryProcessCycleTime(h: *mut core::ffi::c_void, c: *mut u64) -> i32;
        fn GetProcessIoCounters(h: *mut core::ffi::c_void, io: *mut ExtIo) -> i32;
    }
    #[link(name = "psapi")]
    unsafe extern "system" {
        fn GetProcessMemoryInfo(
            h: *mut core::ffi::c_void,
            info: *mut ExtMemCounters,
            cb: u32,
        ) -> i32;
    }
    #[repr(C)]
    struct ExtMemCounters {
        cb: u32,
        faults: u32,
        peak_ws: usize,
        ws: usize,
        _pools: [usize; 4],
        pagefile: usize,
        peak_pagefile: usize,
    }
    #[repr(C)]
    struct ExtIo {
        read_ops: u64,
        write_ops: u64,
        _other_ops: u64,
        read_b: u64,
        write_b: u64,
        _other_b: u64,
    }
    const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
    let h = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
    if h.is_null() {
        return None;
    }
    let cpu_ns = unsafe {
        let (mut c, mut e, mut k, mut u) = (0u64, 0u64, 0u64, 0u64);
        (GetProcessTimes(h, &mut c, &mut e, &mut k, &mut u) != 0)
            .then(|| k.saturating_add(u).saturating_mul(100))
    };
    let cycles = unsafe {
        let mut c = 0u64;
        (QueryProcessCycleTime(h, &mut c) != 0).then_some(c)
    };
    let (rss_bytes, commit_bytes, page_faults) = unsafe {
        let mut m: ExtMemCounters = std::mem::zeroed();
        m.cb = std::mem::size_of::<ExtMemCounters>() as u32;
        if GetProcessMemoryInfo(h, &mut m, m.cb) != 0 {
            (
                Some(m.ws as u64),
                Some(m.pagefile as u64),
                Some(m.faults as u64),
            )
        } else {
            (None, None, None)
        }
    };
    let (io_read_bytes, io_write_bytes, io_read_ops, io_write_ops) = unsafe {
        let mut io: ExtIo = std::mem::zeroed();
        if GetProcessIoCounters(h, &mut io) != 0 {
            (
                Some(io.read_b),
                Some(io.write_b),
                Some(io.read_ops),
                Some(io.write_ops),
            )
        } else {
            (None, None, None, None)
        }
    };
    unsafe {
        let _ = CloseHandle(h);
    }
    let (sys_cpu_ticks, sys_steal_ticks) = sys_cpu_and_steal_ticks();
    Some(ProcessSnap {
        wall: Instant::now(),
        cpu_ns,
        thread_cpu_ns: None,
        run_delay_ns: None,
        thread_run_delay_ns: None,
        cycles,
        thread_cycles: None,
        sys_cpu_ticks,
        sys_steal_ticks,
        cgroup_cpu_us: None,
        rss_bytes,
        commit_bytes,
        thread_alloc_bytes: None,
        thread_alloc_gross_bytes: None,
        page_faults,
        major_page_faults: None,
        io_read_bytes,
        io_write_bytes,
        io_read_ops,
        io_write_ops,
        energy_uj: None,
        energy_scope: EnergyScope::Unavailable,
    })
}

#[cfg(target_os = "linux")]
fn capture_external_pid(pid: u32) -> Option<ProcessSnap> {
    let base = format!("/proc/{pid}");
    if !std::path::Path::new(&base).exists() {
        return None;
    }
    let mem = linux_mem_info_for(&base);
    let cpu_ns = std::fs::read_to_string(format!("{base}/stat"))
        .ok()
        .and_then(|s| {
            let rest = s.get(s.rfind(')')? + 2..)?;
            let p: Vec<&str> = rest.split_whitespace().collect();
            let utime: u64 = p.get(11)?.parse().ok()?;
            let stime: u64 = p.get(12)?.parse().ok()?;
            let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as u64;
            Some(utime.saturating_add(stime).saturating_mul(1_000_000_000) / hz)
        });
    let run_delay_ns = std::fs::read_to_string(format!("{base}/schedstat"))
        .ok()
        .and_then(|s| parse_schedstat_run_delay_ns(&s));
    let (io_read_bytes, io_write_bytes, io_read_ops, io_write_ops) =
        linux_io_stats_for(&format!("{base}/io"));
    let (sys_cpu_ticks, sys_steal_ticks) = sys_cpu_and_steal_ticks();
    let (energy_uj, energy_scope) = energy_uj_with_scope();
    Some(ProcessSnap {
        wall: Instant::now(),
        cpu_ns,
        thread_cpu_ns: None,
        run_delay_ns,
        thread_run_delay_ns: None,
        cycles: None,
        thread_cycles: None,
        sys_cpu_ticks,
        sys_steal_ticks,
        cgroup_cpu_us: crate::topology::cgroup_cpu_stat_us(),
        rss_bytes: mem.0,
        commit_bytes: mem.1,
        thread_alloc_bytes: None,
        thread_alloc_gross_bytes: None,
        page_faults: mem.2,
        major_page_faults: mem.3,
        io_read_bytes,
        io_write_bytes,
        io_read_ops,
        io_write_ops,
        energy_uj,
        energy_scope,
    })
}

#[cfg(target_os = "macos")]
fn capture_external_pid(pid: u32) -> Option<ProcessSnap> {
    let info = macos_rusage_v4_pid(pid as libc::c_int)?;
    let (sys_cpu_ticks, sys_steal_ticks) = sys_cpu_and_steal_ticks();
    let cpu_ns = Some(info.ri_user_time.saturating_add(info.ri_system_time));
    let (energy_uj, energy_scope) = if info.ri_billed_energy > 0 {
        (Some(info.ri_billed_energy / 1_000), EnergyScope::Process)
    } else {
        (None, EnergyScope::Unavailable)
    };
    Some(ProcessSnap {
        wall: Instant::now(),
        cpu_ns,
        thread_cpu_ns: None,
        run_delay_ns: None,
        thread_run_delay_ns: None,
        cycles: (info.ri_cycles > 0).then_some(info.ri_cycles),
        thread_cycles: None,
        sys_cpu_ticks,
        sys_steal_ticks,
        cgroup_cpu_us: None,
        rss_bytes: Some(info.ri_resident_size),
        commit_bytes: Some(info.ri_phys_footprint),
        thread_alloc_bytes: None,
        thread_alloc_gross_bytes: None,
        page_faults: None,
        major_page_faults: None,
        io_read_bytes: Some(info.ri_diskio_bytesread),
        io_write_bytes: Some(info.ri_diskio_byteswritten),
        io_read_ops: None,
        io_write_ops: None,
        energy_uj,
        energy_scope,
    })
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn capture_external_pid(_pid: u32) -> Option<ProcessSnap> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_linux_proc_stat_schedstat_io_and_rapl_wrap() {
        let sample = "cpu  100 20 80 700 100 0 0 50 0 0\ncpu0 50 10 40 350 50 0 0 25 0 0\n";
        let (busy, steal) = parse_proc_stat_cpu_and_steal(sample);
        assert_eq!(busy, Some((250, 1050)));
        assert_eq!(steal, Some((50, 1050)));

        assert_eq!(
            parse_schedstat_run_delay_ns("1234567 89012 42\n"),
            Some(89012)
        );
        let io = parse_linux_proc_io("syscr: 12\nsyscw: 34\nread_bytes: 4096\nwrite_bytes: 8192\n");
        assert_eq!(io, (Some(4096), Some(8192), Some(12), Some(34)));

        assert_eq!(wrap_energy_delta(900, 100, 1000), 200);
        assert_eq!(wrap_energy_delta(100, 350, 1000), 250);
    }

    #[test]
    fn estimated_energy_fallback_uses_dvfs_cubic_scaling() {
        let d = ProcessDelta {
            wall_ns: 1_000_000_000.0,
            cpu_ns: Some(1_000_000_000),
            ..ProcessDelta::default()
        };
        let (uj, scope) = d.energy_uj_or_estimated(64.0, 3.0e9).expect("estimated");
        assert_eq!(scope, EnergyScope::Estimated);
        assert!(uj > 0);
    }
}
