use std::alloc::{GlobalAlloc, Layout};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};

static TRACKING_INSTALLED: AtomicBool = AtomicBool::new(false);

thread_local! {
    static THREAD_ALLOC_BYTES: Cell<u64> = const { Cell::new(0) };
    static THREAD_DEALLOC_BYTES: Cell<u64> = const { Cell::new(0) };
    static IN_TRACKER: Cell<bool> = const { Cell::new(false) };
}

/// Optional `GlobalAlloc` wrapper that records exact per-thread allocations for concurrent spans.
pub struct TrackingAlloc<A> {
    inner: A,
}

impl<A> TrackingAlloc<A> {
    /// Wrap an inner allocator to enable lock-free per-thread allocation attribution.
    pub const fn new(inner: A) -> Self {
        Self { inner }
    }
}

unsafe impl<A: GlobalAlloc> GlobalAlloc for TrackingAlloc<A> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { self.inner.alloc(layout) };
        if !ptr.is_null() {
            record_alloc(layout.size() as u64);
        }
        ptr
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        record_dealloc(layout.size() as u64);
        unsafe { self.inner.dealloc(ptr, layout) };
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        let ptr = unsafe { self.inner.alloc_zeroed(layout) };
        if !ptr.is_null() {
            record_alloc(layout.size() as u64);
        }
        ptr
    }

    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let out = unsafe { self.inner.realloc(ptr, layout, new_size) };
        if !out.is_null() {
            if new_size >= layout.size() {
                record_alloc((new_size - layout.size()) as u64);
            } else {
                record_dealloc((layout.size() - new_size) as u64);
            }
        }
        out
    }
}

/// Net bytes allocated minus freed on the calling thread, or `None` if `TrackingAlloc` is inactive.
pub fn thread_alloc_net_bytes() -> Option<i64> {
    if !TRACKING_INSTALLED.load(Ordering::Relaxed) {
        return None;
    }
    let alloc = THREAD_ALLOC_BYTES.with(Cell::get);
    let dealloc = THREAD_DEALLOC_BYTES.with(Cell::get);
    Some((alloc as i128 - dealloc as i128).clamp(i64::MIN as i128, i64::MAX as i128) as i64)
}

/// Cumulative gross bytes allocated on the calling thread, or `None` if `TrackingAlloc` is inactive.
pub fn thread_alloc_gross_bytes() -> Option<u64> {
    if !TRACKING_INSTALLED.load(Ordering::Relaxed) {
        return None;
    }
    Some(THREAD_ALLOC_BYTES.with(Cell::get))
}

#[inline]
fn record_alloc(bytes: u64) {
    if !TRACKING_INSTALLED.load(Ordering::Relaxed) {
        TRACKING_INSTALLED.store(true, Ordering::Relaxed);
    }
    let _ = IN_TRACKER.try_with(|busy| {
        if busy.get() {
            return;
        }
        busy.set(true);
        let _ = THREAD_ALLOC_BYTES.try_with(|c| c.set(c.get().wrapping_add(bytes)));
        busy.set(false);
    });
}

#[inline]
fn record_dealloc(bytes: u64) {
    let _ = IN_TRACKER.try_with(|busy| {
        if busy.get() {
            return;
        }
        busy.set(true);
        let _ = THREAD_DEALLOC_BYTES.try_with(|c| c.set(c.get().wrapping_add(bytes)));
        busy.set(false);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gross_tracks_total_allocated_even_when_net_returns_to_zero() {
        let prev = TRACKING_INSTALLED.load(Ordering::Relaxed);
        let h = std::thread::spawn(|| {
            record_alloc(4096);
            record_dealloc(4096);
            assert_eq!(thread_alloc_net_bytes(), Some(0));
            assert_eq!(thread_alloc_gross_bytes(), Some(4096));
            record_alloc(1024);
            assert_eq!(thread_alloc_net_bytes(), Some(1024));
            assert_eq!(thread_alloc_gross_bytes(), Some(5120));
        });
        h.join().unwrap();
        TRACKING_INSTALLED.store(prev, Ordering::Relaxed);
    }
}
