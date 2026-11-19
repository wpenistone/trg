use std::collections::BTreeMap;

use crate::belief::{Belief, MAD_TO_SIGMA};
use crate::tail::TailTracker;

/// One execution path among interchangeable implementations of the same work.
#[derive(Clone, Debug, PartialEq)]
pub struct Variant {
    /// Name of this execution path (e.g. `"simd_mmap"`, `"streaming_read"`, `"efficient"`).
    pub id: String,
    /// Dimensionless transition resistance incurred when switching into this path.
    pub switch_cost: f64,
    /// Minimum available resource stock required for this path to be feasible.
    pub min_stock: BTreeMap<String, f64>,
    wall_per_unit: Belief,
    wall_tail: TailTracker,
    pub(crate) loads_per_unit: BTreeMap<String, Belief>,
    fault_penalty: Belief,
    // 3-parameter RLS contextual latency model T(N) = theta0 + theta1*N + theta2*N*ln(max(N, 1)).
    rls_theta: [f64; 3],
    rls_p: [[f64; 3]; 3],
    rls_samples: u64,
    rls_min_n: f64,
    rls_max_n: f64,
    rls_tail_ratio: TailTracker,
    pub(crate) last_seen: u64,
}

impl Variant {
    /// Create a path variant named `id` with zero switch cost and no prior observations.
    pub fn new(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            switch_cost: 0.0,
            min_stock: BTreeMap::new(),
            wall_per_unit: Belief::default(),
            wall_tail: TailTracker::new(),
            loads_per_unit: BTreeMap::new(),
            fault_penalty: Belief::default(),
            rls_theta: [0.0; 3],
            rls_p: [
                [RLS_INIT_VAR, 0.0, 0.0],
                [0.0, RLS_INIT_VAR, 0.0],
                [0.0, 0.0, RLS_INIT_VAR],
            ],
            rls_samples: 0,
            rls_min_n: f64::INFINITY,
            rls_max_n: 0.0,
            rls_tail_ratio: TailTracker::new(),
            last_seen: 0,
        }
    }

    /// Set the transition penalty paid when switching from another active variant.
    pub fn switch_cost(mut self, cost: f64) -> Self {
        if cost.is_finite() && cost >= 0.0 {
            self.switch_cost = cost;
        }
        self
    }

    /// Seed an initial wall-clock duration per unit of work (weak prior weight `0.25`).
    pub fn seed_wall(mut self, wall_per_unit: f64) -> Self {
        if wall_per_unit.is_finite() && wall_per_unit > 0.0 {
            self.wall_per_unit.fold(wall_per_unit, Some(0.25));
        }
        self
    }

    /// Seed an initial resource load per unit of work (weak prior weight `0.25`).
    pub fn seed_load(mut self, resource: impl Into<String>, load_per_unit: f64) -> Self {
        if load_per_unit.is_finite() && load_per_unit >= 0.0 {
            let mut b = Belief::default();
            b.fold(load_per_unit, Some(0.25));
            self.loads_per_unit.insert(resource.into(), b);
        }
        self
    }

    /// Require at least `min_stock` of `resource` for this variant to be eligible.
    pub fn require_stock(mut self, resource: impl Into<String>, min_stock: f64) -> Self {
        if min_stock.is_finite() && min_stock >= 0.0 {
            self.min_stock.insert(resource.into(), min_stock);
        }
        self
    }

    /// Record an observed execution's wall time per unit and resource loads per unit.
    pub fn observe(&mut self, wall_per_unit: f64, loads: &[(&str, f64)]) {
        self.observe_with_faults(wall_per_unit, loads, 0.0);
    }

    /// Record execution telemetry including dimensionless spillover/page-fault penalty `fault_penalty`.
    pub fn observe_with_faults(
        &mut self,
        wall_per_unit: f64,
        loads: &[(&str, f64)],
        fault_penalty: f64,
    ) {
        if wall_per_unit.is_finite() && wall_per_unit > 0.0 {
            self.wall_per_unit.fold(wall_per_unit, None);
            self.wall_tail.observe(wall_per_unit);
        }
        if fault_penalty.is_finite() && fault_penalty >= 0.0 {
            self.fault_penalty.fold(fault_penalty, None);
        }
        for &(resource, amount) in loads {
            if amount.is_finite() && amount >= 0.0 {
                self.loads_per_unit
                    .entry(resource.to_owned())
                    .or_default()
                    .fold(amount, None);
            }
        }
    }

    /// Record total execution telemetry for input size `size`, updating the online contextual RLS model.
    pub fn observe_for_size(
        &mut self,
        size: f64,
        total_wall_ns: f64,
        total_loads: &[(&str, f64)],
        fault_penalty: f64,
    ) {
        if !size.is_finite() || size <= 0.0 || !total_wall_ns.is_finite() || total_wall_ns <= 0.0 {
            return;
        }
        let unit_wall = total_wall_ns / size;
        let unit_loads: Vec<(&str, f64)> = total_loads
            .iter()
            .filter_map(|&(res, amt)| (amt.is_finite() && amt >= 0.0).then_some((res, amt / size)))
            .collect();
        self.observe_with_faults(unit_wall, &unit_loads, fault_penalty);

        let phi = size_features(size);
        let pred = dot3(self.rls_theta, phi);
        if self.rls_samples >= 3 && pred.is_finite() && pred > 0.0 {
            let ratio = (total_wall_ns / pred).clamp(0.1, 100.0);
            self.rls_tail_ratio.observe(ratio);
        }
        rls_update(&mut self.rls_theta, &mut self.rls_p, phi, total_wall_ns);
        self.rls_samples = self.rls_samples.saturating_add(1);
        self.rls_min_n = self.rls_min_n.min(size);
        self.rls_max_n = self.rls_max_n.max(size);
    }

    /// Filtered center of wall-clock latency per unit, or `None` if unobserved.
    pub fn wall_center(&self) -> Option<f64> {
        (self.wall_per_unit.mass > 0.0).then_some(self.wall_per_unit.center)
    }

    /// Tail-aware CVaR95 latency per unit, falling back to `wall_center` if tail is unobserved.
    pub fn wall_cvar95(&self) -> Option<f64> {
        let center = self.wall_center()?;
        Some(self.wall_tail.cvar95().map_or(center, |c| c.max(center)))
    }

    /// Filtered volatility spread of wall-clock latency per unit.
    pub fn wall_spread(&self) -> Option<f64> {
        self.wall_per_unit.spread
    }

    /// Effective sample mass accumulated on this variant's latency belief.
    pub fn wall_mass(&self) -> f64 {
        self.wall_per_unit.mass
    }

    /// Predicted CVaR-adjusted total wall time for input size `size`, or `None` if unobserved.
    pub fn predict_wall(&self, size: f64, tail_risk_weight: f64) -> Option<f64> {
        let n = if size.is_finite() && size > 0.0 {
            size
        } else {
            1.0
        };
        let has_context = self.rls_samples >= 3 && self.rls_max_n > self.rls_min_n * 1.05;
        if has_context {
            let pred = dot3(self.rls_theta, size_features(n));
            if pred.is_finite() && pred > 0.0 {
                let tail_mult = self
                    .rls_tail_ratio
                    .cvar95()
                    .map(|r| 1.0 + (r - 1.0).max(0.0) * tail_risk_weight.clamp(0.0, 2.0))
                    .unwrap_or(1.0);
                return Some((pred * tail_mult).max(MIN_POS));
            }
        }
        let center = self.wall_center()?;
        let base = if tail_risk_weight > 0.0
            && let Some(cvar) = self.wall_tail.cvar95()
            && self.wall_tail.count() >= 4.0
        {
            center + (cvar - center).max(0.0) * tail_risk_weight.clamp(0.0, 2.0)
        } else {
            center
        };
        Some((base * n).max(MIN_POS))
    }

    /// Filtered spillover/fault penalty center (0.0 when unobserved).
    pub fn fault_center(&self) -> f64 {
        if self.fault_penalty.mass > 0.0 {
            self.fault_penalty.center.max(0.0)
        } else {
            0.0
        }
    }

    /// Filtered center of `resource` load per unit, or `None` if unobserved.
    pub fn load_center(&self, resource: &str) -> Option<f64> {
        self.loads_per_unit
            .get(resource)
            .filter(|b| b.mass > 0.0)
            .map(|b| b.center)
    }

    /// Iterate over all observed `(resource, center)` loads per unit.
    pub fn load_centers(&self) -> impl Iterator<Item = (&str, f64)> + '_ {
        self.loads_per_unit
            .iter()
            .filter(|(_, b)| b.mass > 0.0)
            .map(|(k, b)| (k.as_str(), b.center))
    }

    /// Decay accumulated latency, tail, load, and fault belief masses by `retention`.
    pub fn decay(&mut self, retention: f64) {
        self.wall_per_unit.decay(retention);
        self.wall_tail.decay(retention);
        self.rls_tail_ratio.decay(retention);
        self.fault_penalty.decay(retention);
        for b in self.loads_per_unit.values_mut() {
            b.decay(retention);
        }
        if retention.is_finite() && retention > 0.0 && retention < 1.0 {
            let inv = (1.0 / retention).min(1e3);
            for row in &mut self.rls_p {
                for cell in row {
                    *cell = (*cell * inv).min(RLS_INIT_VAR);
                }
            }
        }
    }

    pub(crate) fn lincb_sigma(&self, size: Option<f64>, pred_wall: f64) -> f64 {
        if let Some(n) = size.filter(|&n| n.is_finite() && n > 0.0)
            && self.rls_samples >= 3
            && self.rls_max_n > self.rls_min_n * 1.05
        {
            let phi = size_features(n);
            let quad = quad_form3(self.rls_p, phi).max(0.0);
            return (quad.sqrt() / pred_wall.max(MIN_POS)).clamp(0.05, 5.0);
        }
        let center = self.wall_center().unwrap_or(1.0).max(MIN_POS);
        let sigma_rel = (self.wall_spread().unwrap_or(0.0) * MAD_TO_SIGMA / center) + 0.05;
        let mass = self.wall_mass().max(1e-3);
        (sigma_rel / mass.sqrt()).clamp(0.0, 5.0)
    }
}

const MIN_POS: f64 = 1e-9;
const RLS_FORGET: f64 = 0.98;
const RLS_INIT_VAR: f64 = 1e6;

fn size_features(n: f64) -> [f64; 3] {
    let n = n.max(1e-6);
    [1.0, n, n * n.max(1.0).ln()]
}

fn dot3(a: [f64; 3], b: [f64; 3]) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn quad_form3(p: [[f64; 3]; 3], x: [f64; 3]) -> f64 {
    let mut sum = 0.0;
    for i in 0..3 {
        let mut row = 0.0;
        for j in 0..3 {
            row += p[i][j] * x[j];
        }
        sum += x[i] * row;
    }
    sum
}

fn rls_update(theta: &mut [f64; 3], p: &mut [[f64; 3]; 3], phi: [f64; 3], y: f64) {
    let mut p_phi = [0.0; 3];
    for i in 0..3 {
        p_phi[i] = p[i][0] * phi[0] + p[i][1] * phi[1] + p[i][2] * phi[2];
    }
    let denom = RLS_FORGET + dot3(phi, p_phi);
    if !denom.is_finite() || denom <= 1e-12 {
        return;
    }
    let k = [p_phi[0] / denom, p_phi[1] / denom, p_phi[2] / denom];
    let err = y - dot3(*theta, phi);
    if !err.is_finite() {
        return;
    }
    for i in 0..3 {
        let next = theta[i] + k[i] * err;
        if next.is_finite() {
            theta[i] = next;
        }
    }
    let mut next_p = *p;
    for i in 0..3 {
        for j in 0..3 {
            let val = (p[i][j] - k[i] * p_phi[j]) / RLS_FORGET;
            if !val.is_finite() {
                return;
            }
            next_p[i][j] = val;
        }
    }
    for (i, j) in [(0, 1), (0, 2), (1, 2)] {
        let avg = 0.5 * (next_p[i][j] + next_p[j][i]);
        next_p[i][j] = avg;
        next_p[j][i] = avg;
    }
    *p = next_p;
}
