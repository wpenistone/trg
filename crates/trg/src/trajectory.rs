use crate::belief::Belief;
use crate::physics::reserve_geometric;
use crate::world::Observation;

/// Critically-damped alpha-beta-gamma state-space kinematic tracker for proactive stock braking.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Trajectory {
    pos: f64,
    vel: f64,
    acc: f64,
    samples: u64,
    vel_belief: Belief,
    acc_belief: Belief,
}

impl Trajectory {
    /// Create an empty second-order kinematic tracker.
    pub fn new() -> Self {
        Self::default()
    }

    /// Observe current `used` stock after `dt_ns` elapsed nanoseconds since the prior sample.
    pub fn observe(&mut self, used: f64, dt_ns: Option<f64>) {
        if !used.is_finite() || used < 0.0 {
            return;
        }
        if self.samples == 0 {
            self.pos = used;
            self.vel = 0.0;
            self.acc = 0.0;
            self.samples = 1;
            return;
        }
        let Some(dt) = dt_ns.filter(|&d| d.is_finite() && d > 0.0) else {
            self.pos = used;
            return;
        };
        if self.samples == 1 {
            let v = (used - self.pos) / dt;
            if v.is_finite() {
                self.pos = used;
                self.vel = v;
                self.acc = 0.0;
                self.samples = 2;
                self.vel_belief.fold(v, None);
            }
            return;
        }
        // Critically-damped triple-pole (z = 0.5) alpha-beta-gamma update attenuates 1/dt^2 noise.
        let pred_pos = self.pos + self.vel * dt + 0.5 * self.acc * dt * dt;
        let pred_vel = self.vel + self.acc * dt;
        let residual = used - pred_pos;
        if !residual.is_finite() {
            self.pos = used;
            return;
        }
        let next_pos = pred_pos + ABG_ALPHA * residual;
        let next_vel = pred_vel + (ABG_BETA / dt) * residual;
        let next_acc = self.acc + (2.0 * ABG_GAMMA / (dt * dt)) * residual;
        if next_pos.is_finite() && next_vel.is_finite() && next_acc.is_finite() {
            self.pos = next_pos.max(0.0);
            self.vel = next_vel;
            self.acc = next_acc;
            self.samples = self.samples.saturating_add(1);
            self.vel_belief.fold(next_vel, None);
            self.acc_belief.fold(next_acc, None);
        }
    }

    /// Filtered stock intake velocity in units per nanosecond.
    pub fn velocity_center(&self) -> Option<f64> {
        (self.samples >= 2).then_some(self.vel)
    }

    /// Volatility spread of stock intake velocity in units per nanosecond.
    pub fn velocity_spread(&self) -> Option<f64> {
        self.vel_belief.spread
    }

    /// Filtered stock intake acceleration in units per ns^2.
    pub fn acceleration_center(&self) -> Option<f64> {
        (self.samples >= 3).then_some(self.acc)
    }

    /// Upper-envelope intake velocity `max(vel + spread, 0.0)` in units per nanosecond.
    pub fn upper_velocity(&self) -> f64 {
        let Some(v) = self.velocity_center() else {
            return 0.0;
        };
        let s = self.velocity_spread().unwrap_or(0.0);
        (v + s).max(0.0)
    }

    /// Upper-envelope positive intake acceleration `max(acc + spread, 0.0)` in units per ns^2.
    pub fn upper_acceleration(&self) -> f64 {
        let Some(a) = self.acceleration_center() else {
            return 0.0;
        };
        let s = self.acc_belief.spread.unwrap_or(0.0);
        (a + s).max(0.0)
    }

    /// Second-order kinematic stopping distance `v+ * H + 0.5 * a+ * H^2`.
    pub fn braking_distance(&self, horizon_ns: f64) -> f64 {
        if !horizon_ns.is_finite() || horizon_ns <= 0.0 {
            return 0.0;
        }
        let v = self.upper_velocity();
        let a = self.upper_acceleration();
        let d = v * horizon_ns + 0.5 * a * horizon_ns * horizon_ns;
        if d.is_finite() { d.max(0.0) } else { 0.0 }
    }

    /// Exact quadratic nanoseconds until `available` stock reaches zero under `(v+, a+)`.
    pub fn time_to_exhaustion_ns(&self, available: f64) -> Option<f64> {
        if !available.is_finite() || available < 0.0 {
            return None;
        }
        let v = self.upper_velocity();
        let a = self.upper_acceleration();
        if a > 0.0 {
            let disc = v * v + 2.0 * a * available;
            if !disc.is_finite() || disc < 0.0 {
                return None;
            }
            let tte = (-v + disc.sqrt()) / a;
            return (tte.is_finite() && tte >= 0.0).then_some(tte);
        }
        if v <= 0.0 {
            return None;
        }
        let tte = available / v;
        tte.is_finite().then_some(tte)
    }

    /// Build a stock `Observation` reserving both `sqrt(total * quantum)` and 2nd-order `braking_distance`.
    pub fn observation(
        &self,
        resource: impl Into<String>,
        total: f64,
        available: f64,
        quantum: f64,
        horizon_ns: f64,
    ) -> Observation {
        let used = (total - available).max(0.0);
        let reserve = reserve_geometric(total, quantum) + self.braking_distance(horizon_ns);
        Observation::from_headroom_with_reserve(resource, used, available, reserve)
    }

    /// Decay accumulated velocity and acceleration state and belief masses by `retention`.
    pub fn decay(&mut self, retention: f64) {
        if !retention.is_finite() || !(0.0..=1.0).contains(&retention) {
            return;
        }
        self.vel *= retention;
        self.acc *= retention;
        self.vel_belief.decay(retention);
        self.acc_belief.decay(retention);
    }
}

// Critically-damped triple real pole at z = 0.5: alpha = 1-z^3, beta = 1.5*(1-z)^2*(1+z), gamma = 0.5*(1-z)^3.
const ABG_ALPHA: f64 = 0.875;
const ABG_BETA: f64 = 0.5625;
const ABG_GAMMA: f64 = 0.0625;
