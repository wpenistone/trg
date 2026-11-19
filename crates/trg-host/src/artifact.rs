use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::shared::Host;

/// Self-settling container for a speculatively pre-computed value `T`.
/// Consuming a ready value settles a positive saving; discarding or dropping unused settles zero.
pub struct ArtifactSlot<T> {
    host: Host,
    claim_id: String,
    expected_saving: f64,
    value: Mutex<Option<T>>,
    hits: AtomicU64,
    misses: AtomicU64,
}

impl<T> ArtifactSlot<T> {
    /// Create a self-settling slot tied to `claim_id` on `host`.
    pub fn new(host: Host, claim_id: impl Into<String>, expected_saving: f64) -> Arc<Self> {
        let saving = if expected_saving.is_finite() && expected_saving > 0.0 {
            expected_saving
        } else {
            1.0
        };
        Arc::new(Self {
            host,
            claim_id: claim_id.into(),
            expected_saving: saving,
            value: Mutex::new(None),
            hits: AtomicU64::new(0),
            misses: AtomicU64::new(0),
        })
    }

    /// Store a newly pre-computed artifact; replacing an unconsumed value records a miss.
    pub fn store(&self, artifact: T) {
        let replaced = {
            let mut slot = self.value.lock().unwrap_or_else(|e| e.into_inner());
            slot.replace(artifact).is_some()
        };
        if replaced {
            self.misses.fetch_add(1, Ordering::Relaxed);
            self.host.settle(&self.claim_id, 0.0);
        }
    }

    /// Consume the pre-computed artifact if ready, automatically settling a positive hit.
    pub fn take(&self) -> Option<T> {
        let taken = {
            let mut slot = self.value.lock().unwrap_or_else(|e| e.into_inner());
            slot.take()
        };
        if taken.is_some() {
            self.hits.fetch_add(1, Ordering::Relaxed);
            self.host.settle(&self.claim_id, self.expected_saving);
        }
        taken
    }

    /// Discard any unconsumed artifact (e.g. after source invalidation), settling a miss.
    pub fn invalidate(&self) {
        let had = {
            let mut slot = self.value.lock().unwrap_or_else(|e| e.into_inner());
            slot.take().is_some()
        };
        if had {
            self.misses.fetch_add(1, Ordering::Relaxed);
            self.host.settle(&self.claim_id, 0.0);
        }
    }

    /// Returns `true` if a pre-computed artifact is currently ready for consumption.
    pub fn is_ready(&self) -> bool {
        self.value.lock().map(|s| s.is_some()).unwrap_or(false)
    }

    /// Cumulative `(hits, misses)` settled by this slot.
    pub fn stats(&self) -> (u64, u64) {
        (
            self.hits.load(Ordering::Relaxed),
            self.misses.load(Ordering::Relaxed),
        )
    }
}

impl<T> Drop for ArtifactSlot<T> {
    fn drop(&mut self) {
        let had = self
            .value
            .lock()
            .map(|mut s| s.take().is_some())
            .unwrap_or(false);
        if had {
            self.misses.fetch_add(1, Ordering::Relaxed);
            self.host.settle(&self.claim_id, 0.0);
        }
    }
}
