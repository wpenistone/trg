use crate::quantity::Quantity;
use crate::world::{Claim, Focus, Observation};

/// Dimensionless upper ceiling on scarcity ratios when free headroom reaches zero.
pub const MAX_SCARCITY_PRESSURE: f64 = 64.0;

impl Claim {
    /// Derive `future_saving` as saved query time divided by build work.
    pub fn saving_from_durations(mut self, cold_ns: f64, warm_ns: f64, build_ns: f64) -> Self {
        self.future_saving =
            if cold_ns.is_finite() && warm_ns.is_finite() && build_ns.is_finite() && build_ns > 0.0
            {
                Quantity::derived((cold_ns - warm_ns) / build_ns)
            } else {
                Quantity::absent()
            };
        self
    }

    /// Derive `reusability` as expected invalidation interval over query interval.
    pub fn reusability_from_cadence(
        mut self,
        query_interval_ns: f64,
        invalidation_interval_ns: f64,
    ) -> Self {
        self.reusability = if query_interval_ns.is_finite()
            && invalidation_interval_ns.is_finite()
            && query_interval_ns > 0.0
            && invalidation_interval_ns >= 0.0
        {
            Quantity::derived(invalidation_interval_ns / query_interval_ns)
        } else {
            Quantity::absent()
        };
        self
    }

    /// Derive `breadth` as the fraction of indexed items affected.
    pub fn breadth_from_coverage(mut self, affected: usize, total: usize) -> Self {
        self.breadth = if total > 0 {
            Quantity::derived(affected as f64 / total as f64)
        } else {
            Quantity::absent()
        };
        self
    }

    /// Derive `freshness_risk` from dirty items over total indexed items.
    pub fn freshness_from_lag(mut self, dirty: usize, total: usize) -> Self {
        self.freshness_risk = if total > 0 {
            Quantity::derived(dirty as f64 / total as f64)
        } else {
            Quantity::absent()
        };
        self
    }

    /// Derive `freshness_risk` from staleness age over expected update interval.
    pub fn freshness_from_age(mut self, age_ns: f64, interval_ns: f64) -> Self {
        self.freshness_risk = if age_ns.is_finite()
            && interval_ns.is_finite()
            && interval_ns > 0.0
            && age_ns >= 0.0
        {
            Quantity::derived(age_ns / interval_ns)
        } else {
            Quantity::absent()
        };
        self
    }

    /// Derive `cost` as predicted work over a baseline work unit.
    pub fn cost_from_work(mut self, work_ns: f64, baseline_ns: f64) -> Self {
        self.cost = if work_ns.is_finite()
            && baseline_ns.is_finite()
            && baseline_ns > 0.0
            && work_ns >= 0.0
        {
            Quantity::derived(work_ns / baseline_ns)
        } else {
            Quantity::absent()
        };
        self
    }

    /// Derive `deadline` as predicted completion time over remaining budget.
    pub fn deadline_from_budget(mut self, predicted_ns: f64, budget_ns: f64) -> Self {
        self.deadline = if predicted_ns.is_finite()
            && budget_ns.is_finite()
            && budget_ns > 0.0
            && predicted_ns >= 0.0
        {
            Quantity::derived(predicted_ns / budget_ns)
        } else {
            Quantity::absent()
        };
        self
    }

    /// Derive `cancelability` from remaining fraction `(total - completed) / total`.
    pub fn cancelability_from_progress(mut self, completed: usize, total: usize) -> Self {
        self.cancelability = if total > 0 {
            let remaining = total.saturating_sub(completed) as f64;
            Quantity::derived(remaining / (total as f64))
        } else {
            Quantity::absent()
        };
        self
    }
}

impl Focus {
    /// Derive focus debt from observed latency relative to target budget.
    pub fn from_latency(
        actuator: Option<impl Into<String>>,
        elapsed_ns: f64,
        budget_ns: f64,
    ) -> Self {
        let debt = if elapsed_ns.is_finite()
            && budget_ns.is_finite()
            && budget_ns > 0.0
            && elapsed_ns >= 0.0
        {
            Quantity::derived((elapsed_ns - budget_ns).max(0.0) / budget_ns)
        } else {
            Quantity::absent()
        };
        Self {
            actuator: actuator.map(Into::into),
            debt,
        }
    }
}

impl Observation {
    /// Derive CPU contention pressure from scheduler steal during parallel work.
    pub fn from_stall(
        resource: impl Into<String>,
        threads: usize,
        wall_ns: f64,
        cpu_ns: f64,
    ) -> Self {
        let pressure = if wall_ns.is_finite() && cpu_ns.is_finite() && wall_ns > 0.0 && cpu_ns > 0.0
        {
            let ideal = (threads.max(1) as f64) * wall_ns;
            Quantity::derived(((ideal - cpu_ns).max(0.0) / cpu_ns).min(MAX_SCARCITY_PRESSURE))
        } else {
            Quantity::absent()
        };
        Self::of(resource, pressure)
    }

    /// Derive dimensionless scarcity pressure and stock capacity from used vs available resource.
    pub fn from_headroom(resource: impl Into<String>, used: f64, available: f64) -> Self {
        if used.is_finite() && available.is_finite() && available > 0.0 {
            let ratio = (used.max(0.0) / available).min(MAX_SCARCITY_PRESSURE);
            Self::of(resource, Quantity::derived(ratio)).capacity(available)
        } else {
            Self::of(resource, Quantity::absent())
        }
    }

    /// Derive dimensionless backpressure and remaining slot stock from a bounded queue `(queued, limit)`.
    pub fn from_queue(resource: impl Into<String>, queued: usize, limit: usize) -> Self {
        if limit == 0 {
            return Self::of(resource, Quantity::absent());
        }
        let free = limit.saturating_sub(queued);
        if free > 0 {
            Self::from_headroom(resource, queued as f64, free as f64)
        } else {
            Self::of(resource, Quantity::derived(MAX_SCARCITY_PRESSURE)).capacity(0.0)
        }
    }

    /// Derive dimensionless scarcity pressure and stock capacity after protecting `reserve`.
    pub fn from_headroom_with_reserve(
        resource: impl Into<String>,
        used: f64,
        available: f64,
        reserve: f64,
    ) -> Self {
        if !used.is_finite() || !available.is_finite() || available < 0.0 {
            return Self::of(resource, Quantity::absent());
        }
        let clean_res = if reserve.is_finite() && reserve > 0.0 {
            reserve
        } else {
            0.0
        };
        let eff_avail = (available - clean_res).max(0.0);
        let eff_used = used.max(0.0) + clean_res.min(available);
        if eff_avail > 0.0 {
            Self::from_headroom(resource, eff_used, eff_avail)
        } else {
            Self::of(resource, Quantity::derived(MAX_SCARCITY_PRESSURE)).capacity(0.0)
        }
    }
}

/// Convert a bounded stall/utilization fraction `rho in [0, 1]` into M/G/1 odds pressure `rho/(1-rho)`.
pub fn psi_to_pressure(fraction: f64) -> f64 {
    if !fraction.is_finite() || fraction <= 0.0 {
        return 0.0;
    }
    let rho = fraction.clamp(0.0, 1.0);
    let min_slack = 1.0 / (1.0 + MAX_SCARCITY_PRESSURE);
    (rho / (1.0 - rho).max(min_slack)).min(MAX_SCARCITY_PRESSURE)
}

/// Scale-invariant safety reserve `sqrt(total * quantum)` bounded to `[0.0, total]`.
pub fn reserve_geometric(total: f64, quantum: f64) -> f64 {
    if !total.is_finite() || total <= 0.0 || !quantum.is_finite() || quantum <= 0.0 {
        return 0.0;
    }
    (total * quantum.min(total)).sqrt().min(total)
}

/// Exponential retention factor `2^(-dt_secs / half_life_secs)` in `[0.0, 1.0]`.
pub fn retention_for_elapsed(dt_secs: f64, half_life_secs: f64) -> Option<f64> {
    if !dt_secs.is_finite() || dt_secs < 0.0 || !half_life_secs.is_finite() || half_life_secs <= 0.0
    {
        return None;
    }
    let retention = 0.5_f64.powf(dt_secs / half_life_secs);
    retention.is_finite().then_some(retention.clamp(0.0, 1.0))
}

/// Exact M/G/1 Pigouvian marginal congestion externality `B * (2p + p^2)` from Pollaczek-Khinchine.
pub fn pigouvian_congestion(pressure: f64, burstiness: f64) -> f64 {
    if !pressure.is_finite() || pressure <= 0.0 || !burstiness.is_finite() || burstiness <= 0.0 {
        return 0.0;
    }
    let toll = burstiness * (2.0 * pressure + pressure * pressure);
    if toll.is_finite() {
        toll
    } else {
        f64::INFINITY
    }
}

/// Risk-averse Jensen-propagated M/G/1 toll `B * (2(p+s) + (p+s)^2)` for pressure `p` and sigma `s`.
pub fn pigouvian_with_spread(pressure: f64, sigma: f64, burstiness: f64) -> f64 {
    let p = if pressure.is_finite() && pressure > 0.0 {
        pressure
    } else {
        0.0
    };
    let s = if sigma.is_finite() && sigma > 0.0 {
        sigma
    } else {
        0.0
    };
    pigouvian_congestion(p + s, burstiness)
}

/// Nyquist phase-margin minimum actuator churn `(2 / pi) * loop_gain * lag_ticks` preventing oscillation.
pub fn min_stable_churn(loop_gain: f64, lag_ticks: f64) -> f64 {
    if !loop_gain.is_finite() || loop_gain <= 0.0 || !lag_ticks.is_finite() || lag_ticks <= 0.0 {
        return 0.0;
    }
    let min_c = (2.0 / std::f64::consts::PI) * loop_gain * lag_ticks;
    if min_c.is_finite() { min_c } else { 0.0 }
}

/// Generalized Energy-Delay-k exponent `k = urgency / power_price` governing dynamic core/QoS routing.
pub fn edk_exponent(urgency: f64, power_price: f64) -> f64 {
    if !urgency.is_finite() || urgency <= 0.0 {
        return 0.0;
    }
    if !power_price.is_finite() || power_price <= 1e-9 {
        return f64::INFINITY;
    }
    urgency / power_price
}
