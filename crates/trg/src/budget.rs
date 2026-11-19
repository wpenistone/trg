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

/// Declarative latency, memory, power, thermal, and energy limits.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Budget {
    /// Target p95 latency ceiling in nanoseconds.
    pub p95_ns: Option<f64>,
    /// Target p99 latency ceiling in nanoseconds.
    pub p99_ns: Option<f64>,
    /// Hard resident memory ceiling in bytes.
    pub max_memory_bytes: Option<usize>,
    /// Sustained package power budget in watts.
    pub max_power_watts: Option<f64>,
    /// Thermal ceiling in degrees Celsius.
    pub thermal_ceiling_c: Option<f64>,
    /// Target energy ceiling per completed operation in joules.
    pub max_joules_per_op: Option<f64>,
}

impl Budget {
    /// Create an unbounded budget with all limits absent.
    pub fn new() -> Self {
        Self::default()
    }

    /// Set the p95 latency ceiling in nanoseconds.
    pub fn p95_ns(mut self, ns: f64) -> Self {
        self.p95_ns = positive_finite(ns);
        self
    }

    /// Set the p99 latency ceiling in nanoseconds.
    pub fn p99_ns(mut self, ns: f64) -> Self {
        self.p99_ns = positive_finite(ns);
        self
    }

    /// Set the resident memory ceiling in bytes.
    pub fn max_memory_bytes(mut self, bytes: usize) -> Self {
        self.max_memory_bytes = Some(bytes);
        self
    }

    /// Set the sustained power budget in watts.
    pub fn max_power_watts(mut self, watts: f64) -> Self {
        self.max_power_watts = positive_finite(watts);
        self
    }

    /// Set the thermal ceiling in degrees Celsius.
    pub fn thermal_ceiling_c(mut self, celsius: f64) -> Self {
        self.thermal_ceiling_c = positive_finite(celsius);
        self
    }

    /// Set the energy ceiling per completed operation in joules.
    pub fn max_joules_per_op(mut self, joules: f64) -> Self {
        self.max_joules_per_op = positive_finite(joules);
        self
    }

    /// Effective latency SLO ceiling, preferring `p99_ns` when stricter or `p95_ns` when set.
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
