use std::ffi::{CStr, c_char};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::time::Duration;

use trg::{Policy, PolicyPreset};
use trg_host::{FocusGuard, Host, HostConfig, PriorityClass, Span, Task, apply_thread_qos};

/// Opaque handle to a thread-safe [`Host`] instance.
pub struct TrgHost {
    inner: Host,
}

/// Opaque RAII handle marking an interactive focus window.
pub struct TrgFocus {
    _guard: FocusGuard,
}

/// Opaque handle to an active work span.
pub struct TrgSpan {
    inner: Span,
}

/// Create a new [`TrgHost`]; when `fast` is true, starts in `<1ms` without hardware microbenchmarks.
#[unsafe(no_mangle)]
pub extern "C" fn trg_host_new(fast: bool) -> *mut TrgHost {
    catch_unwind(|| {
        let host = if fast {
            HostConfig::new().fast_startup().build([])
        } else {
            HostConfig::new().build([])
        };
        Box::into_raw(Box::new(TrgHost { inner: host }))
    })
    .unwrap_or(std::ptr::null_mut())
}

/// Destroy a [`TrgHost`] created by [`trg_host_new`].
///
/// # Safety
/// `host` must be null or a valid pointer returned by `trg_host_new` not previously freed.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trg_host_free(host: *mut TrgHost) {
    if !host.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
            drop(Box::from_raw(host));
        }));
    }
}

/// Switch operating policy preset (`0=Interactive, 1=Balanced, 2=BatterySaver, 3=QuietBackground, 4=BatchThroughput`).
///
/// # Safety
/// `host` must be null or a live pointer returned by `trg_host_new`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trg_host_set_policy(host: *mut TrgHost, preset: u8) -> bool {
    let Some(host) = (unsafe { host.as_ref() }) else {
        return false;
    };
    let Some(p) = decode_preset(preset) else {
        return false;
    };
    catch_unwind(AssertUnwindSafe(|| {
        host.inner.set_policy(Policy::from_preset(p));
        true
    }))
    .unwrap_or(false)
}

/// Enter an interactive focus window; free with [`trg_focus_drop`] when interactive work ends.
///
/// # Safety
/// `host` must be null or a live pointer returned by `trg_host_new`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trg_host_enter_focus(host: *mut TrgHost) -> *mut TrgFocus {
    let Some(host) = (unsafe { host.as_ref() }) else {
        return std::ptr::null_mut();
    };
    catch_unwind(AssertUnwindSafe(|| {
        Box::into_raw(Box::new(TrgFocus {
            _guard: host.inner.enter_focus(),
        }))
    }))
    .unwrap_or(std::ptr::null_mut())
}

/// End an interactive focus window created by [`trg_host_enter_focus`].
///
/// # Safety
/// `focus` must be null or a valid pointer returned by `trg_host_enter_focus` not previously dropped.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trg_focus_drop(focus: *mut TrgFocus) {
    if !focus.is_null() {
        let _ = catch_unwind(AssertUnwindSafe(|| unsafe {
            drop(Box::from_raw(focus));
        }));
    }
}

/// Returns `true` when background work should yield immediately (interactive focus, memory cliff, or peer busy).
///
/// # Safety
/// `host` must be null or a live pointer returned by `trg_host_new`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trg_host_should_yield(host: *mut TrgHost) -> bool {
    let Some(host) = (unsafe { host.as_ref() }) else {
        return false;
    };
    catch_unwind(AssertUnwindSafe(|| host.inner.yield_token().should_yield())).unwrap_or(false)
}

/// Preempt all currently active background yield tokens immediately.
///
/// # Safety
/// `host` must be null or a live pointer returned by `trg_host_new`.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trg_host_preempt_background(host: *mut TrgHost) {
    if let Some(host) = unsafe { host.as_ref() } {
        let _ = catch_unwind(AssertUnwindSafe(|| {
            host.inner.preempt_background();
        }));
    }
}

/// Decide the optimal worker thread count for `(actuator, op, units, slo_ms)` under live host pressure.
///
/// # Safety
/// `host` must be null or live; `actuator` and `op` must be null or NUL-terminated UTF-8 strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trg_host_decide_threads(
    host: *mut TrgHost,
    actuator: *const c_char,
    op: *const c_char,
    interactive: bool,
    units: usize,
    slo_ms: f64,
) -> usize {
    let Some(host) = (unsafe { host.as_ref() }) else {
        return 1;
    };
    let act = unsafe { cstr_or(actuator, "default") };
    let op_s = unsafe { cstr_or(op, "work") };
    catch_unwind(AssertUnwindSafe(|| {
        let mut task = if interactive {
            Task::interactive(act, op_s, units.max(1))
        } else {
            Task::background(act, op_s, units.max(1))
        };
        if slo_ms.is_finite() && slo_ms > 0.0 {
            task = task.slo(Duration::from_secs_f64(slo_ms * 1e-3));
        }
        host.inner.run(task, |ctx| ctx.threads)
    }))
    .unwrap_or(1)
}

/// Begin an instrumented work span; finish with [`trg_span_finish`].
///
/// # Safety
/// `host` must be null or live; `actuator` and `op` must be null or NUL-terminated UTF-8 strings.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trg_span_begin(
    host: *mut TrgHost,
    actuator: *const c_char,
    op: *const c_char,
    threads: usize,
) -> *mut TrgSpan {
    let Some(host) = (unsafe { host.as_ref() }) else {
        return std::ptr::null_mut();
    };
    let act = unsafe { cstr_or(actuator, "default") };
    let op_s = unsafe { cstr_or(op, "work") };
    catch_unwind(AssertUnwindSafe(|| {
        Box::into_raw(Box::new(TrgSpan {
            inner: host.inner.start_span(act, op_s, threads.max(1)),
        }))
    }))
    .unwrap_or(std::ptr::null_mut())
}

/// Finish a span created by [`trg_span_begin`], fold telemetry, and return elapsed wall nanoseconds.
///
/// # Safety
/// `span` must be null or a valid pointer returned by `trg_span_begin` not previously finished.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn trg_span_finish(span: *mut TrgSpan, completed_units: usize) -> f64 {
    if span.is_null() {
        return 0.0;
    }
    catch_unwind(AssertUnwindSafe(|| {
        let boxed = unsafe { Box::from_raw(span) };
        boxed.inner.finish(completed_units.max(1)).wall_ns
    }))
    .unwrap_or(0.0)
}

/// Apply OS-native thread QoS (`0=Interactive, 1=Normal, 2=Efficient, 3=Idle`) to the calling thread.
#[unsafe(no_mangle)]
pub extern "C" fn trg_apply_thread_qos(tier: u8) -> bool {
    let Some(class) = decode_qos(tier) else {
        return false;
    };
    catch_unwind(|| apply_thread_qos(class)).unwrap_or(false)
}

fn decode_preset(preset: u8) -> Option<PolicyPreset> {
    match preset {
        0 => Some(PolicyPreset::Interactive),
        1 => Some(PolicyPreset::Balanced),
        2 => Some(PolicyPreset::BatterySaver),
        3 => Some(PolicyPreset::QuietBackground),
        4 => Some(PolicyPreset::BatchThroughput),
        _ => None,
    }
}

fn decode_qos(tier: u8) -> Option<PriorityClass> {
    match tier {
        0 => Some(PriorityClass::Interactive),
        1 => Some(PriorityClass::Normal),
        2 => Some(PriorityClass::Efficient),
        3 => Some(PriorityClass::Idle),
        _ => None,
    }
}

unsafe fn cstr_or(ptr: *const c_char, fallback: &str) -> String {
    if ptr.is_null() {
        return fallback.to_owned();
    }
    unsafe { CStr::from_ptr(ptr) }
        .to_str()
        .map(ToOwned::to_owned)
        .unwrap_or_else(|_| fallback.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn c_abi_lifecycle_focus_policy_and_spans_work() {
        let host = trg_host_new(true);
        assert!(!host.is_null());
        unsafe {
            assert!(trg_host_set_policy(host, 2));
            assert!(!trg_host_set_policy(host, 99));
            assert!(!trg_host_should_yield(host));
            let focus = trg_host_enter_focus(host);
            assert!(!focus.is_null());
            assert!(trg_host_should_yield(host));
            trg_focus_drop(focus);
            assert!(!trg_host_should_yield(host));

            let threads = trg_host_decide_threads(
                host,
                c"search".as_ptr(),
                c"query".as_ptr(),
                true,
                1000,
                16.0,
            );
            assert!(threads >= 1);

            let span = trg_span_begin(host, c"search".as_ptr(), c"query".as_ptr(), threads);
            assert!(!span.is_null());
            let wall_ns = trg_span_finish(span, 1000);
            assert!(wall_ns >= 0.0);

            trg_host_free(host);
        }
    }
}
