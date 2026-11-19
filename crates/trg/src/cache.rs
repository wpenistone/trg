/// Online sliding-window hit-rate and realized-ROI tracker for a resident cache or index.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct CacheStats {
    /// Cumulative cache hits.
    pub hits: u64,
    /// Cumulative cache misses.
    pub misses: u64,
    /// Currently resident items in the cache.
    pub resident_items: usize,
    /// Total indexable items in the domain.
    pub total_items: usize,
    window_hits: f64,
    window_misses: f64,
}

impl CacheStats {
    /// Create a cache tracker for a domain of `total_items`.
    pub fn new(total_items: usize) -> Self {
        Self {
            hits: 0,
            misses: 0,
            resident_items: 0,
            total_items,
            window_hits: 0.0,
            window_misses: 0.0,
        }
    }

    /// Record one cache hit.
    pub fn record_hit(&mut self) {
        self.hits = self.hits.saturating_add(1);
        self.window_hits = self.window_hits * WINDOW_DECAY + 1.0;
        self.window_misses *= WINDOW_DECAY;
    }

    /// Record one cache miss.
    pub fn record_miss(&mut self) {
        self.misses = self.misses.saturating_add(1);
        self.window_hits *= WINDOW_DECAY;
        self.window_misses = self.window_misses * WINDOW_DECAY + 1.0;
    }

    /// Update resident and total item counts.
    pub fn set_coverage(&mut self, resident_items: usize, total_items: usize) {
        self.resident_items = resident_items;
        self.total_items = total_items;
    }

    /// Decay windowed hit/miss inertia by `retention`.
    pub fn decay(&mut self, retention: f64) {
        if retention.is_finite() && (0.0..=1.0).contains(&retention) {
            self.window_hits *= retention;
            self.window_misses *= retention;
        }
    }

    /// Sliding-window hit ratio, falling back to cumulative counts when window mass is empty.
    pub fn hit_rate(&self) -> Option<f64> {
        let w_total = self.window_hits + self.window_misses;
        if w_total > 0.0 && w_total.is_finite() {
            return Some((self.window_hits / w_total).clamp(0.0, 1.0));
        }
        let total = self.hits.saturating_add(self.misses);
        (total > 0).then(|| self.hits as f64 / total as f64)
    }

    /// Realized saving `hit_rate * (cold_ns - warm_ns) / build_ns` for [`crate::Governor::settle`].
    pub fn realized_saving(&self, cold_ns: f64, warm_ns: f64, build_ns: f64) -> Option<f64> {
        let hr = self.hit_rate()?;
        if !cold_ns.is_finite() || !warm_ns.is_finite() || !build_ns.is_finite() || build_ns <= 0.0
        {
            return None;
        }
        let saving = hr * (cold_ns - warm_ns) / build_ns;
        saving.is_finite().then_some(saving)
    }
}

// Effective sliding window of ~50 recent lookups.
const WINDOW_DECAY: f64 = 0.98;
