/// Canonical resource names shared across governor, sensors, and routers.
pub struct Resource;

impl Resource {
    /// Compute concurrency / CPU time resource.
    pub const CPU: &'static str = "cpu";
    /// Resident / committed memory byte stock.
    pub const MEMORY: &'static str = "memory";
    /// Storage I/O bandwidth / queue resource.
    pub const IO: &'static str = "io";
    /// Package power, battery, and thermal headroom resource.
    pub const POWER: &'static str = "power";

    /// Returns `true` when `resource` follows M/G/1 queueing congestion pricing.
    pub fn is_queueing(resource: &str) -> bool {
        resource != Self::POWER
    }
}

/// Latency, memory, power, thermal, and energy ceilings.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Budget {
    pub p95_ns: Option<f64>,
    pub p99_ns: Option<f64>,
    pub max_memory_bytes: Option<usize>,
    pub max_power_watts: Option<f64>,
    pub thermal_ceiling_c: Option<f64>,
    pub max_joules_per_op: Option<f64>,
}

impl Budget {
    pub fn new() -> Self {
        Self::default()
    }

    /// Values `<= 0.0` or non-finite clear the bound to `None`.
    pub fn p95_ns(mut self, ns: f64) -> Self {
        self.p95_ns = positive_finite(ns);
        self
    }

    /// Values `<= 0.0` or non-finite clear the bound to `None`.
    pub fn p99_ns(mut self, ns: f64) -> Self {
        self.p99_ns = positive_finite(ns);
        self
    }

    pub fn max_memory_bytes(mut self, bytes: usize) -> Self {
        self.max_memory_bytes = Some(bytes);
        self
    }

    /// Values `<= 0.0` or non-finite clear the bound to `None`.
    pub fn max_power_watts(mut self, watts: f64) -> Self {
        self.max_power_watts = positive_finite(watts);
        self
    }

    /// Values `<= 0.0` or non-finite clear the bound to `None`.
    pub fn thermal_ceiling_c(mut self, celsius: f64) -> Self {
        self.thermal_ceiling_c = positive_finite(celsius);
        self
    }

    /// Values `<= 0.0` or non-finite clear the bound to `None`.
    pub fn max_joules_per_op(mut self, joules: f64) -> Self {
        self.max_joules_per_op = positive_finite(joules);
        self
    }

    /// Returns `min(p95_ns, p99_ns)` when both are set, or whichever is present.
    pub fn latency_slo_ns(&self) -> Option<f64> {
        match (self.p95_ns, self.p99_ns) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (Some(a), None) => Some(a),
            (None, Some(b)) => Some(b),
            (None, None) => None,
        }
    }
}

fn positive_finite(v: f64) -> Option<f64> {
    (v.is_finite() && v > 0.0).then_some(v)
}
