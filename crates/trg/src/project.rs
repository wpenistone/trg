use std::collections::BTreeSet;
use std::time::Duration;

use crate::decide::{ChangeHint, Decision, Release};
use crate::usl::UslModel;

impl Release {
    /// Quantize continuous effort to integer workers in `1..=max_threads` with deadband hysteresis.
    pub fn threads(&self, max_threads: usize) -> usize {
        let cap = max_threads.max(1);
        if !self.effort.is_finite() {
            return 1;
        }
        if self.previous.is_finite()
            && self.previous >= 1.0
            && (self.effort - self.previous.round()).abs() < 0.15
        {
            return (self.previous.round() as usize).clamp(1, cap);
        }
        self.effort.round().clamp(1.0, cap as f64) as usize
    }

    /// Quantize effort to threads bounded by Amdahl's square-root ceiling `sqrt(work_ns / fork_join_ns)`.
    pub fn threads_for_work(&self, max_threads: usize, work_ns: f64, fork_join_ns: f64) -> usize {
        if !work_ns.is_finite() || work_ns <= 0.0 {
            return 1;
        }
        let amdahl_cap = if fork_join_ns.is_finite() && fork_join_ns > 0.0 {
            (work_ns / fork_join_ns).sqrt().floor().max(1.0) as usize
        } else {
            max_threads.max(1)
        };
        self.threads(max_threads.max(1).min(amdahl_cap))
    }

    /// Quantize effort to threads bounded by both Amdahl's fork-join law and USL coherency peak.
    pub fn threads_for_work_usl(
        &self,
        max_threads: usize,
        work_ns: f64,
        fork_join_ns: f64,
        usl: &UslModel,
    ) -> usize {
        let cap = max_threads.max(1).min(usl.optimal_threads(max_threads));
        self.threads_for_work(cap, work_ns, fork_join_ns)
    }

    /// Project continuous effort onto a byte budget of `unit_bytes` per unit.
    pub fn budget_bytes(&self, unit_bytes: usize) -> usize {
        if !self.effort.is_finite() || self.effort <= 0.0 || unit_bytes == 0 {
            return 0;
        }
        let scaled = (self.effort * (unit_bytes as f64)).round();
        if !scaled.is_finite() || scaled <= 0.0 {
            0
        } else if scaled >= (usize::MAX as f64) {
            usize::MAX
        } else {
            scaled as usize
        }
    }

    /// Scale a base cooldown interval inversely by effort (`Duration::MAX` when effort <= 0).
    pub fn cooldown(&self, base_interval: Duration) -> Duration {
        if !self.effort.is_finite() || self.effort <= 0.0 {
            return Duration::MAX;
        }
        let scale = 1.0 / self.effort.max(1e-6);
        Duration::try_from_secs_f64(base_interval.as_secs_f64() * scale).unwrap_or(Duration::MAX)
    }
}

impl Decision {
    /// Proposed effort for `actuator`.
    pub fn effort_of(&self, actuator: &str) -> Option<f64> {
        self.efforts
            .iter()
            .find(|(id, _)| id == actuator)
            .map(|(_, value)| *value)
    }

    /// Stored release breakdown for `actuator`.
    pub fn release_of(&self, actuator: &str) -> Option<&Release> {
        self.releases.iter().find(|item| item.actuator == actuator)
    }

    /// Explain `actuator`, inferring its spent resource when unambiguous on this decision.
    pub fn explain_actuator(&self, actuator: &str) -> String {
        let spends = self.infer_spends(actuator).unwrap_or("");
        self.explain(actuator, spends)
    }

    fn infer_spends(&self, actuator: &str) -> Option<&str> {
        let coupled: BTreeSet<&str> = self
            .couplings
            .iter()
            .filter(|c| c.actuator == actuator)
            .map(|c| c.resource.as_str())
            .collect();

        if let Some(release_price) = self.release_of(actuator).and_then(|r| r.price) {
            let matching: Vec<&str> = self
                .prices
                .iter()
                .filter(|(res, q)| {
                    !coupled.contains(res.as_str()) && q.get() == Some(release_price)
                })
                .map(|(res, _)| res.as_str())
                .collect();
            if matching.len() == 1 {
                return Some(matching[0]);
            }
        }

        let mut candidates = BTreeSet::new();
        for res in self
            .prices
            .keys()
            .chain(self.pressure_center.keys())
            .chain(self.cost_center.keys())
            .chain(self.scales.keys())
        {
            if !coupled.contains(res.as_str()) {
                candidates.insert(res.as_str());
            }
        }
        for hint in &self.would_change_if {
            if let ChangeHint::ObservePressure { resource } = hint
                && !coupled.contains(resource.as_str())
            {
                candidates.insert(resource.as_str());
            }
        }

        if candidates.len() == 1 {
            candidates.into_iter().next()
        } else {
            None
        }
    }
}
