/// O(1) online Robbins-Monro quantile and Rockafellar-Uryasev CVaR tail tracker.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TailTracker {
    count: f64,
    log_q95: f64,
    log_q99: f64,
    tail_excess95: f64,
    tail_hits: f64,
}

impl TailTracker {
    /// Create an empty tail tracker.
    pub fn new() -> Self {
        Self::default()
    }

    /// Fold one positive latency or cost observation in O(1) time and memory.
    pub fn observe(&mut self, value: f64) {
        if !value.is_finite() || value < 0.0 {
            return;
        }
        let x = value.max(MIN_POS);
        let lx = x.ln();
        if self.count == 0.0 {
            self.count = 1.0;
            self.log_q95 = lx;
            self.log_q99 = lx;
            self.tail_excess95 = 0.0;
            self.tail_hits = 0.0;
            return;
        }
        self.count += 1.0;
        let eta95 = (1.5 / self.count.sqrt()).clamp(0.06, 0.35);
        let eta99 = (2.0 / self.count.sqrt()).clamp(0.08, 0.45);

        let q95_before = self.log_q95.exp();
        if x > q95_before {
            let excess = x - q95_before;
            self.tail_hits += 1.0;
            let beta = (1.0 / self.tail_hits).max(0.2);
            self.tail_excess95 += (excess - self.tail_excess95) * beta;
            self.log_q95 += eta95 * 0.95;
        } else {
            self.log_q95 -= eta95 * 0.05;
        }

        let q99_before = self.log_q99.exp();
        if x > q99_before {
            self.log_q99 += eta99 * 0.99;
        } else {
            self.log_q99 -= eta99 * 0.01;
        }
        if self.log_q99 < self.log_q95 {
            self.log_q99 = self.log_q95;
        }
        let q95_after = self.log_q95.exp();
        if self.tail_excess95 > 0.0 {
            let shifted = (q95_before + self.tail_excess95 - q95_after).max(0.0);
            self.tail_excess95 = shifted;
        }
    }

    /// Effective sample count folded into this tracker.
    pub fn count(&self) -> f64 {
        self.count
    }

    /// Estimated 95th percentile, or `None` if unobserved.
    pub fn p95(&self) -> Option<f64> {
        (self.count > 0.0).then(|| self.log_q95.exp())
    }

    /// Estimated 99th percentile, or `None` if unobserved.
    pub fn p99(&self) -> Option<f64> {
        (self.count > 0.0).then(|| self.log_q99.exp().max(self.log_q95.exp()))
    }

    /// Estimated Conditional Value at Risk `E[X | X >= p95]`, or `None` if unobserved.
    pub fn cvar95(&self) -> Option<f64> {
        let q95 = self.p95()?;
        Some(q95 + self.tail_excess95.max(0.0))
    }

    /// Decay sample inertia by `retention` without shrinking quantile estimates toward zero.
    pub fn decay(&mut self, retention: f64) {
        if !retention.is_finite() || !(0.0..=1.0).contains(&retention) || self.count == 0.0 {
            return;
        }
        if retention == 0.0 {
            *self = Self::default();
            return;
        }
        self.count *= retention;
        self.tail_hits *= retention;
    }
}

const MIN_POS: f64 = 1e-9;

#[cfg(test)]
mod tests {
    use super::TailTracker;

    #[test]
    fn tail_tracker_separates_heavy_tail_from_median_and_preserves_ordering() {
        let mut tracker = TailTracker::new();
        for i in 0..400 {
            let sample = if i % 20 == 0 { 100.0 } else { 1.0 };
            tracker.observe(sample);
        }
        let p95 = tracker.p95().unwrap();
        let p99 = tracker.p99().unwrap();
        let cvar = tracker.cvar95().unwrap();
        assert!(p95 > 1.5, "p95={p95}");
        assert!(p99 >= p95, "p99={p99} p95={p95}");
        assert!(cvar >= p95, "cvar={cvar} p95={p95}");
        assert!(cvar > 10.0, "cvar should reflect 100.0 tail spikes: {cvar}");
    }

    #[test]
    fn decay_keeps_quantile_estimates_intact() {
        let mut tracker = TailTracker::new();
        for i in 0..50 {
            tracker.observe(if i % 10 == 0 { 50.0 } else { 5.0 });
        }
        let before = tracker.cvar95().unwrap();
        tracker.decay(0.5);
        assert_eq!(tracker.cvar95().unwrap(), before);
        assert!(tracker.count() < 50.0);
    }
}
