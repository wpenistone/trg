use crate::budget::{Budget, Resource};

/// Weight presets for governor urgency and resource pricing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PolicyPreset {
    /// High urgency and tail-risk weights; low power weight.
    Interactive,
    /// Unit weights across urgency, power, memory, and tail risk.
    Balanced,
    /// High power weight (3x) and lower urgency (0.5x).
    Efficiency,
    /// Low urgency (0.25x); elevated power (2x) and memory (1.5x) weights.
    Background,
    /// Elevated urgency (1.5x) with low power (0.5x) and tail-risk (0.25x) weights.
    Batch,
}

/// Runtime weight vector and explicit [`Budget`] limits.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Policy {
    pub preset: PolicyPreset,
    pub budget: Budget,
    pub urgency_weight: f64,
    pub power_weight: f64,
    pub memory_weight: f64,
    pub tail_risk_weight: f64,
}

impl Default for Policy {
    fn default() -> Self {
        Self::from_preset(PolicyPreset::Balanced)
    }
}

impl Policy {
    pub fn from_preset(preset: PolicyPreset) -> Self {
        let (urgency_weight, power_weight, memory_weight, tail_risk_weight) = match preset {
            PolicyPreset::Interactive => (4.0, 0.25, 1.0, 2.0),
            PolicyPreset::Balanced => (1.0, 1.0, 1.0, 1.0),
            PolicyPreset::Efficiency => (0.5, 3.0, 1.0, 0.5),
            PolicyPreset::Background => (0.25, 2.0, 1.5, 0.5),
            PolicyPreset::Batch => (1.5, 0.5, 1.0, 0.25),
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

    pub fn with_budget(mut self, budget: Budget) -> Self {
        self.budget = budget;
        self
    }

    /// Ignored if negative or non-finite.
    pub fn urgency_weight(mut self, weight: f64) -> Self {
        self.urgency_weight = non_neg_finite(self.urgency_weight, weight);
        self
    }

    /// Ignored if negative or non-finite.
    pub fn power_weight(mut self, weight: f64) -> Self {
        self.power_weight = non_neg_finite(self.power_weight, weight);
        self
    }

    /// Ignored if negative or non-finite.
    pub fn memory_weight(mut self, weight: f64) -> Self {
        self.memory_weight = non_neg_finite(self.memory_weight, weight);
        self
    }

    /// Ignored if negative or non-finite.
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
