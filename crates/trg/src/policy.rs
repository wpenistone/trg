use crate::budget::{Budget, Resource};

/// High-level operating intent presets mapping into governor and router weights.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PolicyPreset {
    /// Minimize interactive tail latency; tolerate higher power draw.
    Interactive,
    /// Balance responsiveness, throughput, memory, and battery evenly.
    Balanced,
    /// Prioritize energy efficiency and E-core placement over peak speed.
    BatterySaver,
    /// Yield aggressively to foreground peers and minimize footprint.
    QuietBackground,
    /// Maximize sustained aggregate throughput over single-op latency.
    BatchThroughput,
}

/// Composable runtime intent combining a preset, resource weights, and explicit budgets.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Policy {
    /// Base intent profile.
    pub preset: PolicyPreset,
    /// Explicit quantitative SLO and resource ceilings.
    pub budget: Budget,
    /// Multiplier applied to time urgency during routing and scheduling.
    pub urgency_weight: f64,
    /// Multiplier applied to power and thermal price terms.
    pub power_weight: f64,
    /// Multiplier applied to memory pressure price terms.
    pub memory_weight: f64,
    /// Weight applied to tail-latency risk (CVaR over mean) in routing.
    pub tail_risk_weight: f64,
}

impl Default for Policy {
    fn default() -> Self {
        Self::from_preset(PolicyPreset::Balanced)
    }
}

impl Policy {
    /// Build a policy from a named [`PolicyPreset`].
    pub fn from_preset(preset: PolicyPreset) -> Self {
        let (urgency_weight, power_weight, memory_weight, tail_risk_weight) = match preset {
            PolicyPreset::Interactive => (4.0, 0.25, 1.0, 2.0),
            PolicyPreset::Balanced => (1.0, 1.0, 1.0, 1.0),
            PolicyPreset::BatterySaver => (0.5, 3.0, 1.0, 0.5),
            PolicyPreset::QuietBackground => (0.25, 2.0, 1.5, 0.5),
            PolicyPreset::BatchThroughput => (1.5, 0.5, 1.0, 0.25),
        };
        Self {
            preset,
            budget: Budget::new(),
            urgency_weight,
            power_weight,
            memory_weight,
            tail_risk_weight,
        }
    }

    /// Attach explicit latency, memory, power, and thermal [`Budget`] limits.
    pub fn with_budget(mut self, budget: Budget) -> Self {
        self.budget = budget;
        self
    }

    /// Override the time-urgency weight (`>= 0.0`).
    pub fn urgency_weight(mut self, weight: f64) -> Self {
        self.urgency_weight = non_neg_finite(self.urgency_weight, weight);
        self
    }

    /// Override the power/thermal price weight (`>= 0.0`).
    pub fn power_weight(mut self, weight: f64) -> Self {
        self.power_weight = non_neg_finite(self.power_weight, weight);
        self
    }

    /// Override the memory price weight (`>= 0.0`).
    pub fn memory_weight(mut self, weight: f64) -> Self {
        self.memory_weight = non_neg_finite(self.memory_weight, weight);
        self
    }

    /// Override the tail-risk weight (`>= 0.0`).
    pub fn tail_risk_weight(mut self, weight: f64) -> Self {
        self.tail_risk_weight = non_neg_finite(self.tail_risk_weight, weight);
        self
    }

    /// Scale a base urgency value by this policy's urgency weight.
    pub fn effective_urgency(&self, base_urgency: f64) -> f64 {
        if base_urgency.is_infinite() && base_urgency.is_sign_positive() {
            return f64::INFINITY;
        }
        if !base_urgency.is_finite() || base_urgency <= 0.0 {
            return 0.0;
        }
        base_urgency * self.urgency_weight
    }

    /// Resource price multiplier implied by this policy.
    pub fn resource_weight(&self, resource: &str) -> f64 {
        match resource {
            Resource::POWER => self.power_weight,
            Resource::MEMORY => self.memory_weight,
            _ => 1.0,
        }
    }
}

fn non_neg_finite(current: f64, value: f64) -> f64 {
    if value.is_finite() && value >= 0.0 {
        value
    } else {
        current
    }
}
