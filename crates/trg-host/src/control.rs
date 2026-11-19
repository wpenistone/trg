use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::task::Waker;
use std::time::{Duration, Instant};

use crate::async_rt::{AcquireFuture, YieldFuture};
use crate::dispatch::effort_release;
use crate::peer::{PeerMesh, PeerSummary};

const PEER_POLL_STRIDE: u64 = 64;

#[derive(Debug, Default)]
pub(crate) struct ControlState {
    interactive_active: AtomicU64,
    memory_critical: AtomicBool,
    peer_busy: AtomicBool,
    epoch: AtomicU64,
    reclaimable_bytes: AtomicU64,
    thread_demand: AtomicUsize,
    memory_demand_bytes: AtomicU64,
    peer_poll_tick: AtomicU64,
    has_yield_wakers: AtomicBool,
    yield_wakers: Mutex<Vec<Waker>>,
    peer: Option<Arc<PeerMesh>>,
}

impl ControlState {
    pub(crate) fn with_peer(peer: Option<Arc<PeerMesh>>) -> Arc<Self> {
        Arc::new(Self {
            peer,
            ..Self::default()
        })
    }

    pub(crate) fn enter_focus(self: &Arc<Self>) -> FocusGuard {
        let prev = self.interactive_active.fetch_add(1, Ordering::AcqRel);
        if prev == 0 {
            self.publish_peer();
            self.wake_yielders();
        }
        FocusGuard {
            state: Arc::clone(self),
        }
    }

    pub(crate) fn set_memory_critical(&self, critical: bool) {
        let prev = self.memory_critical.swap(critical, Ordering::AcqRel);
        if prev != critical {
            self.publish_peer();
            if critical {
                self.wake_yielders();
            }
        }
    }

    pub(crate) fn update_advertised_memory(
        &self,
        reclaimable_bytes: u64,
        memory_demand_bytes: u64,
    ) {
        let prev_rec = self
            .reclaimable_bytes
            .swap(reclaimable_bytes, Ordering::AcqRel);
        let prev_mem = self
            .memory_demand_bytes
            .swap(memory_demand_bytes, Ordering::AcqRel);
        if prev_rec != reclaimable_bytes || prev_mem != memory_demand_bytes {
            self.publish_peer();
        }
    }

    pub(crate) fn add_thread_demand(&self, threads: usize) {
        self.thread_demand.fetch_add(threads, Ordering::AcqRel);
        self.publish_peer();
    }

    pub(crate) fn sub_thread_demand(&self, threads: usize) {
        let _ = self
            .thread_demand
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |cur| {
                Some(cur.saturating_sub(threads))
            });
        self.publish_peer();
    }

    pub(crate) fn publish_peer(&self) {
        let Some(ref peer) = self.peer else {
            return;
        };
        let focus = self.interactive_active.load(Ordering::Relaxed) > 0;
        let crit = self.memory_critical.load(Ordering::Relaxed);
        let rec = self.reclaimable_bytes.load(Ordering::Relaxed);
        let threads = self
            .thread_demand
            .load(Ordering::Relaxed)
            .min(u32::MAX as usize) as u32;
        let mem_demand = self.memory_demand_bytes.load(Ordering::Relaxed);
        peer.publish_demand(focus, crit, rec, threads, mem_demand);
    }

    pub(crate) fn refresh_peer_status(&self) -> Option<PeerSummary> {
        let peer = self.peer.as_ref()?;
        self.publish_peer();
        let summary = peer.summary();
        let busy = summary.peer_focus_active || summary.peer_memory_critical;
        self.peer_busy.store(busy, Ordering::Release);
        Some(summary)
    }

    pub(crate) fn poll_peer_lightweight(&self) -> bool {
        let Some(ref peer) = self.peer else {
            return false;
        };
        let tick = self.peer_poll_tick.fetch_add(1, Ordering::Relaxed);
        if tick.is_multiple_of(PEER_POLL_STRIDE) {
            let summary = peer.summary();
            let busy = summary.peer_focus_active || summary.peer_memory_critical;
            self.peer_busy.store(busy, Ordering::Release);
            return busy;
        }
        self.peer_busy.load(Ordering::Relaxed)
    }

    pub(crate) fn peer(&self) -> Option<&Arc<PeerMesh>> {
        self.peer.as_ref()
    }

    pub(crate) fn preempt_background(&self) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
        self.wake_yielders();
    }

    fn wake_yielders(&self) {
        if !self.has_yield_wakers.load(Ordering::Acquire) {
            return;
        }
        let wakers: Vec<Waker> = {
            let mut guard = self.yield_wakers.lock().unwrap_or_else(|e| e.into_inner());
            self.has_yield_wakers.store(false, Ordering::Release);
            std::mem::take(&mut *guard)
        };
        for w in wakers {
            w.wake();
        }
    }

    pub(crate) fn register_yield_waker(&self, waker: &Waker) {
        let mut guard = self.yield_wakers.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.iter().any(|existing| existing.will_wake(waker)) {
            guard.push(waker.clone());
        }
        self.has_yield_wakers.store(true, Ordering::Release);
    }

    pub(crate) fn token(self: &Arc<Self>) -> YieldToken {
        YieldToken {
            state: Arc::clone(self),
            seen_epoch: self.epoch.load(Ordering::Acquire),
        }
    }
}

/// Lock-free cooperative yield handle (~1ns atomic check) passed into background work.
#[derive(Clone, Debug)]
pub struct YieldToken {
    state: Arc<ControlState>,
    seen_epoch: u64,
}

impl YieldToken {
    /// Returns `true` when interactive focus (local or peer) is active, memory is critical, or preemption fired.
    #[inline]
    pub fn should_yield(&self) -> bool {
        self.state.interactive_active.load(Ordering::Relaxed) > 0
            || self.state.memory_critical.load(Ordering::Relaxed)
            || self.state.poll_peer_lightweight()
            || self.state.epoch.load(Ordering::Relaxed) != self.seen_epoch
    }

    /// Returns `true` when any interactive focus task is currently executing locally or on a peer.
    #[inline]
    pub fn focus_active(&self) -> bool {
        self.state.interactive_active.load(Ordering::Relaxed) > 0
            || self.state.poll_peer_lightweight()
    }

    /// Returns `true` when the host flagged critical memory pressure.
    #[inline]
    pub fn memory_critical(&self) -> bool {
        self.state.memory_critical.load(Ordering::Relaxed)
    }

    /// Return a runtime-agnostic `Future` that resolves as soon as `should_yield()` becomes true.
    pub fn yielded(&self) -> YieldFuture {
        YieldFuture::new(self.clone())
    }

    pub(crate) fn register_waker(&self, waker: &Waker) {
        self.state.register_yield_waker(waker);
    }
}

/// RAII guard marking an interactive focus period; immediately signals background `YieldToken`s.
#[derive(Debug)]
pub struct FocusGuard {
    state: Arc<ControlState>,
}

impl Drop for FocusGuard {
    fn drop(&mut self) {
        let prev = self.state.interactive_active.fetch_sub(1, Ordering::AcqRel);
        if prev == 1 {
            self.state.publish_peer();
        }
    }
}

/// Resident cache or memory pool that can shed memory on command ahead of pressure cliffs.
pub trait Reclaimable: Send + Sync {
    /// Stable name matching an actuator or cache identifier.
    fn id(&self) -> &str;
    /// Current bytes held resident by this structure.
    fn resident_bytes(&self) -> usize;
    /// Trim resident memory toward `target_bytes`, returning bytes reclaimed.
    fn trim_to(&self, target_bytes: usize) -> usize;
}

/// Interruptible adaptive pacer translating continuous `effort` into cooldown sleeps.
#[derive(Clone, Debug)]
pub struct Pacer {
    token: YieldToken,
}

impl Pacer {
    /// Create a pacer bound to `token`.
    pub fn new(token: YieldToken) -> Self {
        Self { token }
    }

    /// Compute scaled delay `base_interval / effort` (`Duration::MAX` when `effort <= 0`).
    pub fn delay(&self, base_interval: Duration, effort: f64) -> Duration {
        effort_release(effort).cooldown(base_interval)
    }

    /// Sleep for the effort-scaled delay, waking early and returning `false` if `YieldToken` triggers.
    pub fn sleep(&self, base_interval: Duration, effort: f64) -> bool {
        let total = self.delay(base_interval, effort);
        if total == Duration::MAX {
            return false;
        }
        let Some(deadline) = Instant::now().checked_add(total) else {
            return false;
        };
        let slice = Duration::from_millis(5);
        loop {
            if self.token.should_yield() {
                return false;
            }
            let now = Instant::now();
            if now >= deadline {
                return true;
            }
            std::thread::sleep((deadline - now).min(slice));
        }
    }
}

/// Dynamic concurrency limiter whose permit cap tracks `Release::threads` without pool recreation.
#[derive(Debug)]
pub struct ConcurrencyGate {
    limit: AtomicUsize,
    state: Mutex<usize>,
    ready: Condvar,
    has_async_wakers: AtomicBool,
    async_wakers: Mutex<Vec<Waker>>,
}

impl ConcurrencyGate {
    /// Create a gate allowing at most `initial_limit` concurrent permits (clamped to `>= 1`).
    pub fn new(initial_limit: usize) -> Arc<Self> {
        Arc::new(Self {
            limit: AtomicUsize::new(initial_limit.max(1)),
            state: Mutex::new(0),
            ready: Condvar::new(),
            has_async_wakers: AtomicBool::new(false),
            async_wakers: Mutex::new(Vec::new()),
        })
    }

    /// Current concurrency ceiling.
    pub fn limit(&self) -> usize {
        self.limit.load(Ordering::Acquire)
    }

    /// Update the concurrency ceiling and wake waiters if capacity grew (synchronized with `state`).
    pub fn set_limit(&self, limit: usize) {
        let clamped = limit.max(1);
        let grew = {
            let _guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let prev = self.limit.swap(clamped, Ordering::AcqRel);
            if clamped > prev {
                self.ready.notify_all();
                true
            } else {
                false
            }
        };
        if grew {
            self.wake_async_all();
        }
    }

    /// Acquire a permit asynchronously without blocking the executor thread.
    pub fn acquire_async(self: &Arc<Self>) -> AcquireFuture {
        AcquireFuture::new(Arc::clone(self))
    }

    pub(crate) fn register_waker(&self, waker: &Waker) {
        let mut guard = self.async_wakers.lock().unwrap_or_else(|e| e.into_inner());
        if !guard.iter().any(|existing| existing.will_wake(waker)) {
            guard.push(waker.clone());
        }
        self.has_async_wakers.store(true, Ordering::Release);
    }

    fn wake_async_all(&self) {
        if !self.has_async_wakers.load(Ordering::Acquire) {
            return;
        }
        let wakers: Vec<Waker> = {
            let mut guard = self.async_wakers.lock().unwrap_or_else(|e| e.into_inner());
            self.has_async_wakers.store(false, Ordering::Release);
            std::mem::take(&mut *guard)
        };
        for w in wakers {
            w.wake();
        }
    }

    /// Block until an in-flight slot is available under the current ceiling.
    pub fn acquire(self: &Arc<Self>) -> GatePermit {
        let mut active = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while *active >= self.limit.load(Ordering::Acquire) {
            active = self.ready.wait(active).unwrap_or_else(|e| e.into_inner());
        }
        *active += 1;
        GatePermit {
            gate: Arc::clone(self),
        }
    }

    /// Wait up to `timeout` for a permit, returning `None` if the deadline expires.
    pub fn acquire_timeout(self: &Arc<Self>, timeout: Duration) -> Option<GatePermit> {
        let deadline = Instant::now().checked_add(timeout)?;
        let mut active = self.state.lock().unwrap_or_else(|e| e.into_inner());
        while *active >= self.limit.load(Ordering::Acquire) {
            let rem = deadline.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                return None;
            }
            let (guard, _) = self
                .ready
                .wait_timeout(active, rem)
                .unwrap_or_else(|e| e.into_inner());
            active = guard;
        }
        *active += 1;
        Some(GatePermit {
            gate: Arc::clone(self),
        })
    }

    /// Try to acquire a permit immediately without blocking.
    pub fn try_acquire(self: &Arc<Self>) -> Option<GatePermit> {
        let mut active = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if *active >= self.limit.load(Ordering::Acquire) {
            return None;
        }
        *active += 1;
        Some(GatePermit {
            gate: Arc::clone(self),
        })
    }
}

/// RAII permit released back to [`ConcurrencyGate`] on drop.
#[derive(Debug)]
pub struct GatePermit {
    gate: Arc<ConcurrencyGate>,
}

impl Drop for GatePermit {
    fn drop(&mut self) {
        {
            let mut active = self.gate.state.lock().unwrap_or_else(|e| e.into_inner());
            *active = active.saturating_sub(1);
            self.gate.ready.notify_one();
        }
        self.gate.wake_async_all();
    }
}
