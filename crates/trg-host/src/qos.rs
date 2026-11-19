use std::cell::Cell;

/// Four-tier OS execution priority class mapped onto hybrid P/E cores without memory page-purging cliffs.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum PriorityClass {
    /// Latency-sensitive user-facing work targeting performance cores.
    Interactive,
    /// Standard balanced throughput work using default OS scheduling.
    #[default]
    Normal,
    /// Energy-efficient work steered to efficiency cores (EcoQoS / QOS_CLASS_UTILITY / nice +6) without page-purge.
    Efficient,
    /// Opportunistic lowest-priority work (EcoQoS + lowest thread priority / QOS_CLASS_BACKGROUND / nice 19 + idle IO).
    Idle,
}

impl PriorityClass {
    /// Canonical lowercase identifier used by dynamic QoS routers and telemetry.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Interactive => "interactive",
            Self::Normal => "normal",
            Self::Efficient => "efficient",
            Self::Idle => "idle",
        }
    }

    /// Parse a canonical QoS tier identifier.
    pub fn parse(name: &str) -> Option<Self> {
        match name {
            "interactive" => Some(Self::Interactive),
            "normal" => Some(Self::Normal),
            "efficient" => Some(Self::Efficient),
            "idle" => Some(Self::Idle),
            _ => None,
        }
    }
}

thread_local! {
    static CURRENT_QOS: Cell<PriorityClass> = const { Cell::new(PriorityClass::Normal) };
}

/// Return the [`PriorityClass`] currently applied to the calling thread.
pub fn current_thread_qos() -> PriorityClass {
    CURRENT_QOS.with(Cell::get)
}

/// Apply OS-native thread QoS / EcoQoS scheduling hints to the calling thread.
pub fn apply_thread_qos(class: PriorityClass) -> bool {
    let ok = apply_platform_qos(class);
    if ok {
        CURRENT_QOS.with(|cell| cell.set(class));
    }
    ok
}

/// RAII scope guard that applies a [`PriorityClass`] on enter and restores the prior class on drop.
#[derive(Debug)]
pub struct QosGuard {
    prev: PriorityClass,
    changed: bool,
}

impl QosGuard {
    /// Switch the calling thread to `class` for the lifetime of this guard.
    pub fn enter(class: PriorityClass) -> Self {
        let prev = current_thread_qos();
        if prev == class {
            return Self {
                prev,
                changed: false,
            };
        }
        let changed = apply_thread_qos(class);
        Self { prev, changed }
    }
}

impl Drop for QosGuard {
    fn drop(&mut self) {
        if self.changed {
            let _ = apply_thread_qos(self.prev);
        }
    }
}

#[cfg(windows)]
fn apply_platform_qos(class: PriorityClass) -> bool {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentThread() -> *mut core::ffi::c_void;
        fn SetThreadPriority(h: *mut core::ffi::c_void, priority: i32) -> i32;
        fn SetThreadInformation(
            h: *mut core::ffi::c_void,
            info_class: u32,
            info: *const core::ffi::c_void,
            size: u32,
        ) -> i32;
    }
    #[repr(C)]
    struct PowerThrottlingState {
        version: u32,
        control_mask: u32,
        state_mask: u32,
    }
    const THREAD_POWER_THROTTLING: u32 = 3;
    const EXECUTION_SPEED: u32 = 1;
    const THREAD_PRIORITY_LOWEST: i32 = -2;
    const THREAD_PRIORITY_BELOW_NORMAL: i32 = -1;
    const THREAD_PRIORITY_NORMAL: i32 = 0;
    const THREAD_PRIORITY_ABOVE_NORMAL: i32 = 1;

    // Never use THREAD_MODE_BACKGROUND_BEGIN: it sets MEMORY_PRIORITY_VERY_LOW and evicts working-set pages.
    unsafe {
        let h = GetCurrentThread();
        match class {
            PriorityClass::Idle => {
                let state = PowerThrottlingState {
                    version: 1,
                    control_mask: EXECUTION_SPEED,
                    state_mask: EXECUTION_SPEED,
                };
                let qos_ok = SetThreadInformation(
                    h,
                    THREAD_POWER_THROTTLING,
                    (&state as *const PowerThrottlingState).cast(),
                    std::mem::size_of::<PowerThrottlingState>() as u32,
                ) != 0;
                let prio_ok = SetThreadPriority(h, THREAD_PRIORITY_LOWEST) != 0
                    || SetThreadPriority(h, THREAD_PRIORITY_BELOW_NORMAL) != 0;
                qos_ok || prio_ok
            }
            PriorityClass::Efficient => {
                let state = PowerThrottlingState {
                    version: 1,
                    control_mask: EXECUTION_SPEED,
                    state_mask: EXECUTION_SPEED,
                };
                let qos_ok = SetThreadInformation(
                    h,
                    THREAD_POWER_THROTTLING,
                    (&state as *const PowerThrottlingState).cast(),
                    std::mem::size_of::<PowerThrottlingState>() as u32,
                ) != 0;
                let prio_ok = SetThreadPriority(h, THREAD_PRIORITY_BELOW_NORMAL) != 0;
                qos_ok || prio_ok
            }
            PriorityClass::Normal => {
                let state = PowerThrottlingState {
                    version: 1,
                    control_mask: 0,
                    state_mask: 0,
                };
                let _ = SetThreadInformation(
                    h,
                    THREAD_POWER_THROTTLING,
                    (&state as *const PowerThrottlingState).cast(),
                    std::mem::size_of::<PowerThrottlingState>() as u32,
                );
                SetThreadPriority(h, THREAD_PRIORITY_NORMAL) != 0
            }
            PriorityClass::Interactive => {
                let state = PowerThrottlingState {
                    version: 1,
                    control_mask: EXECUTION_SPEED,
                    state_mask: 0,
                };
                let _ = SetThreadInformation(
                    h,
                    THREAD_POWER_THROTTLING,
                    (&state as *const PowerThrottlingState).cast(),
                    std::mem::size_of::<PowerThrottlingState>() as u32,
                );
                SetThreadPriority(h, THREAD_PRIORITY_ABOVE_NORMAL) != 0
                    || SetThreadPriority(h, THREAD_PRIORITY_NORMAL) != 0
            }
        }
    }
}

#[cfg(target_os = "macos")]
fn apply_platform_qos(class: PriorityClass) -> bool {
    let qos = match class {
        PriorityClass::Interactive => libc::qos_class_t::QOS_CLASS_USER_INTERACTIVE,
        PriorityClass::Normal => libc::qos_class_t::QOS_CLASS_DEFAULT,
        PriorityClass::Efficient => libc::qos_class_t::QOS_CLASS_UTILITY,
        PriorityClass::Idle => libc::qos_class_t::QOS_CLASS_BACKGROUND,
    };
    unsafe { libc::pthread_set_qos_class_self_np(qos, 0) == 0 }
}

#[cfg(target_os = "linux")]
fn apply_platform_qos(class: PriorityClass) -> bool {
    const IOPRIO_WHO_PROCESS: libc::c_long = 1;
    const IOPRIO_CLASS_BE: libc::c_long = 2;
    const IOPRIO_CLASS_IDLE: libc::c_long = 3;
    const IOPRIO_CLASS_SHIFT: libc::c_long = 13;

    let (uclamp_max, nice, ioprio) = match class {
        PriorityClass::Interactive => (1024u32, -2i32, IOPRIO_CLASS_BE << IOPRIO_CLASS_SHIFT),
        PriorityClass::Normal => (1024u32, 0i32, (IOPRIO_CLASS_BE << IOPRIO_CLASS_SHIFT) | 4),
        PriorityClass::Efficient => (384u32, 6i32, (IOPRIO_CLASS_BE << IOPRIO_CLASS_SHIFT) | 6),
        PriorityClass::Idle => (128u32, 19i32, (IOPRIO_CLASS_BE << IOPRIO_CLASS_SHIFT) | 7),
    };

    let uclamp_ok = apply_linux_uclamp(uclamp_max);
    let reversible_nice = linux_can_restore_nice_zero();
    let prio_ok = if reversible_nice {
        unsafe {
            libc::setpriority(libc::PRIO_PROCESS, 0, nice) == 0
                || (nice < 0 && libc::setpriority(libc::PRIO_PROCESS, 0, 0) == 0)
        }
    } else {
        false
    };
    let io_val = if class == PriorityClass::Idle && reversible_nice {
        IOPRIO_CLASS_IDLE << IOPRIO_CLASS_SHIFT
    } else {
        ioprio
    };
    let ioprio_ok = unsafe {
        libc::syscall(
            libc::SYS_ioprio_set,
            IOPRIO_WHO_PROCESS,
            0 as libc::c_long,
            io_val,
        ) == 0
    };
    uclamp_ok || prio_ok || ioprio_ok
}

#[cfg(target_os = "linux")]
fn apply_linux_uclamp(util_max: u32) -> bool {
    #[repr(C)]
    struct SchedAttr {
        size: u32,
        sched_policy: u32,
        sched_flags: u64,
        sched_nice: i32,
        sched_priority: u32,
        sched_runtime: u64,
        sched_deadline: u64,
        sched_period: u64,
        sched_util_min: u32,
        sched_util_max: u32,
    }
    const SCHED_FLAG_KEEP_POLICY: u64 = 0x08;
    const SCHED_FLAG_KEEP_PARAMS: u64 = 0x10;
    const SCHED_FLAG_UTIL_CLAMP_MAX: u64 = 0x40;

    let attr = SchedAttr {
        size: std::mem::size_of::<SchedAttr>() as u32,
        sched_policy: 0,
        sched_flags: SCHED_FLAG_KEEP_POLICY | SCHED_FLAG_KEEP_PARAMS | SCHED_FLAG_UTIL_CLAMP_MAX,
        sched_nice: 0,
        sched_priority: 0,
        sched_runtime: 0,
        sched_deadline: 0,
        sched_period: 0,
        sched_util_min: 0,
        sched_util_max: util_max.min(1024),
    };
    unsafe {
        libc::syscall(
            libc::SYS_sched_setattr,
            0 as libc::pid_t,
            std::ptr::from_ref(&attr),
            0u32,
        ) == 0
    }
}

#[cfg(target_os = "linux")]
fn linux_can_restore_nice_zero() -> bool {
    unsafe {
        if libc::geteuid() == 0 {
            return true;
        }
        let mut lim: libc::rlimit = std::mem::zeroed();
        libc::getrlimit(libc::RLIMIT_NICE, &mut lim) == 0 && lim.rlim_cur >= 20
    }
}

#[cfg(all(not(windows), not(target_os = "macos"), not(target_os = "linux")))]
fn apply_platform_qos(_class: PriorityClass) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qos_guard_switches_and_restores_across_all_four_tiers() {
        let h = std::thread::spawn(|| {
            assert_eq!(current_thread_qos(), PriorityClass::Normal);
            {
                let _g1 = QosGuard::enter(PriorityClass::Efficient);
                assert_eq!(current_thread_qos(), PriorityClass::Efficient);
                {
                    let _g2 = QosGuard::enter(PriorityClass::Interactive);
                    assert_eq!(current_thread_qos(), PriorityClass::Interactive);
                }
                assert_eq!(current_thread_qos(), PriorityClass::Efficient);
                {
                    let _g3 = QosGuard::enter(PriorityClass::Idle);
                    assert_eq!(current_thread_qos(), PriorityClass::Idle);
                }
                assert_eq!(current_thread_qos(), PriorityClass::Efficient);
            }
            assert_eq!(current_thread_qos(), PriorityClass::Normal);
        });
        h.join().unwrap();
    }
}
