use std::collections::BTreeMap;

use crate::belief::{Belief, MAD_TO_SIGMA};
use crate::cache::CacheStats;
use crate::quantity::Quantity;
use crate::tail::TailTracker;
use crate::trajectory::Trajectory;
use crate::world::{Claim, Focus, Observation};

/// Running duration, tail-latency, arrival interval, and dirty-backlog tracker for one operation.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Cadence {
    interval_ns: Belief,
    duration_ns: Belief,
    tail: TailTracker,
    last_duration_ns: Option<f64>,
    dirty: usize,
    age_ns: Option<f64>,
    dirty_observed: bool,
}

impl Cadence {
    /// Create an empty cadence tracker with all series absent.
    pub fn new() -> Self {
        Self::default()
    }

    /// Fold one observed execution duration in nanoseconds into both robust center and tail trackers.
    pub fn record_duration(&mut self, duration_ns: f64) {
        if duration_ns.is_finite() && duration_ns >= 0.0 {
            self.duration_ns.fold(duration_ns, None);
            self.tail.observe(duration_ns);
            self.last_duration_ns = Some(duration_ns);
        }
    }

    /// Fold one observed inter-arrival interval in nanoseconds.
    pub fn record_interval(&mut self, interval_ns: f64) {
        if interval_ns.is_finite() && interval_ns >= 0.0 {
            self.interval_ns.fold(interval_ns, None);
        }
    }

    /// Record the current dirty item count and optional staleness age.
    pub fn record_dirty(&mut self, dirty: usize, age_ns: Option<f64>) {
        self.dirty = dirty;
        self.age_ns = age_ns.filter(|age| age.is_finite() && *age >= 0.0);
        self.dirty_observed = true;
    }

    /// Reset dirty backlog count to zero after a catch-up pass completes.
    pub fn clear_dirty(&mut self) {
        self.dirty = 0;
        self.age_ns = None;
        self.dirty_observed = true;
    }

    /// Filtered center of execution duration, or `None` if unobserved.
    pub fn duration_center(&self) -> Option<f64> {
        (self.duration_ns.mass > 0.0).then_some(self.duration_ns.center)
    }

    /// Most recent observed duration, or `None` if unobserved.
    pub fn last_duration(&self) -> Option<f64> {
        self.last_duration_ns
    }

    /// Filtered center of inter-arrival interval, or `None` if unobserved.
    pub fn interval_center(&self) -> Option<f64> {
        (self.interval_ns.mass > 0.0).then_some(self.interval_ns.center)
    }

    /// Volatility spread of execution duration, or `None` if fewer than two samples.
    pub fn duration_spread(&self) -> Option<f64> {
        self.duration_ns.spread
    }

    /// Volatility spread of inter-arrival interval, or `None` if fewer than two samples.
    pub fn interval_spread(&self) -> Option<f64> {
        self.interval_ns.spread
    }

    /// Online 95th-percentile duration estimate in nanoseconds.
    pub fn p95_ns(&self) -> Option<f64> {
        self.tail.p95()
    }

    /// Online 99th-percentile duration estimate in nanoseconds.
    pub fn p99_ns(&self) -> Option<f64> {
        self.tail.p99()
    }

    /// Online Conditional Value at Risk `E[duration | duration >= p95]` in nanoseconds.
    pub fn cvar95_ns(&self) -> Option<f64> {
        self.tail.cvar95()
    }

    /// Convex CVaR chance-constraint excess `max(cvar95 - budget_ns, 0) / budget_ns`.
    pub fn slo_pressure(&self, budget_ns: f64) -> Quantity {
        if !budget_ns.is_finite() || budget_ns <= 0.0 {
            return Quantity::absent();
        }
        let Some(cvar) = self.cvar95_ns() else {
            return Quantity::absent();
        };
        Quantity::derived((cvar - budget_ns).max(0.0) / budget_ns)
    }

    /// Kingman dispersion index `(Cv_interval^2 + Cv_duration^2) / 2` using exact sigma.
    pub fn burstiness(&self) -> Quantity {
        let cv_int = match (self.interval_center(), self.interval_ns.sigma()) {
            (Some(c), Some(s)) if c > 0.0 => Some(s / c),
            _ => None,
        };
        let cv_dur = match (self.duration_center(), self.duration_ns.sigma()) {
            (Some(c), Some(s)) if c > 0.0 => Some(s / c),
            _ => None,
        };
        match (cv_int, cv_dur) {
            (Some(ci), Some(cd)) => Quantity::derived(0.5 * (ci * ci + cd * cd)),
            (Some(ci), None) => Quantity::derived(0.5 * ci * ci),
            (None, Some(cd)) => Quantity::derived(0.5 * cd * cd),
            (None, None) => Quantity::absent(),
        }
    }

    /// Current dirty item count recorded for this operation.
    pub fn dirty_count(&self) -> usize {
        self.dirty
    }

    /// Ratio of duration center over interval center when both are observed.
    pub fn duty_cycle(&self) -> Quantity {
        match (self.duration_center(), self.interval_center()) {
            (Some(dur), Some(int)) if int > 0.0 => Quantity::derived(dur / int),
            _ => Quantity::absent(),
        }
    }

    /// Renewal hazard-rate urgency peaking near expected arrival and decaying smoothly when overdue.
    pub fn imminence(&self, elapsed_since_last_ns: f64, prep_ns: f64) -> Quantity {
        if !elapsed_since_last_ns.is_finite()
            || elapsed_since_last_ns < 0.0
            || !prep_ns.is_finite()
            || prep_ns <= 0.0
        {
            return Quantity::absent();
        }
        let Some(interval) = self.interval_center().filter(|&i| i > 0.0) else {
            return Quantity::absent();
        };
        let min_rem = prep_ns * 0.25;
        if elapsed_since_last_ns <= interval {
            let remaining = (interval - elapsed_since_last_ns).max(min_rem);
            Quantity::derived(prep_ns / remaining)
        } else {
            // Smooth survival decay once the expected arrival window has passed without a trigger.
            let sigma = self
                .interval_spread()
                .map(|s| s * MAD_TO_SIGMA)
                .unwrap_or(interval * 0.25)
                .max(interval * 0.25);
            let overdue = elapsed_since_last_ns - interval;
            let z = overdue / sigma;
            let peak = prep_ns / min_rem;
            let decayed = peak * (-0.5 * z * z).exp();
            Quantity::derived(decayed)
        }
    }

    /// Decay accumulated duration, tail, and interval belief masses by `retention`.
    pub fn decay(&mut self, retention: f64) {
        self.interval_ns.decay(retention);
        self.duration_ns.decay(retention);
        self.tail.decay(retention);
    }
}

/// Named operation telemetry that synthesizes physically grounded claims and focus.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Meter {
    cadences: BTreeMap<String, Cadence>,
    trajectories: BTreeMap<String, Trajectory>,
}

impl Meter {
    /// Create an empty telemetry meter.
    pub fn new() -> Self {
        Self::default()
    }

    /// Inspect recorded cadence for `name`.
    pub fn get(&self, name: &str) -> Option<&Cadence> {
        self.cadences.get(name)
    }

    /// Inspect recorded stock trajectory for `resource`.
    pub fn trajectory(&self, resource: &str) -> Option<&Trajectory> {
        self.trajectories.get(resource)
    }

    /// Record one stock usage sample and optional elapsed `dt_ns` for `resource`.
    pub fn observe_stock(&mut self, resource: impl Into<String>, used: f64, dt_ns: Option<f64>) {
        self.trajectories
            .entry(resource.into())
            .or_default()
            .observe(used, dt_ns);
    }

    /// Build a trajectory-aware `Observation` for `resource` with scale-invariant + braking reserve.
    pub fn stock_observation(
        &self,
        resource: impl Into<String>,
        total: f64,
        available: f64,
        quantum: f64,
        horizon_ns: f64,
    ) -> Observation {
        let resource = resource.into();
        match self.trajectories.get(&resource) {
            Some(t) => t.observation(resource, total, available, quantum, horizon_ns),
            None => Trajectory::new().observation(resource, total, available, quantum, horizon_ns),
        }
    }

    /// Record one run's duration and optional inter-arrival interval for `name`.
    pub fn observe_run(
        &mut self,
        name: impl Into<String>,
        duration_ns: f64,
        interval_ns: Option<f64>,
    ) {
        let cadence = self.cadences.entry(name.into()).or_default();
        cadence.record_duration(duration_ns);
        if let Some(interval) = interval_ns {
            cadence.record_interval(interval);
        }
    }

    /// Record dirty backlog state for `name`.
    pub fn observe_dirty(&mut self, name: impl Into<String>, dirty: usize, age_ns: Option<f64>) {
        self.cadences
            .entry(name.into())
            .or_default()
            .record_dirty(dirty, age_ns);
    }

    /// Mark dirty backlog for `name` as caught up.
    pub fn clear_dirty(&mut self, name: &str) {
        if let Some(cadence) = self.cadences.get_mut(name) {
            cadence.clear_dirty();
        }
    }

    /// Decay accumulated duration and interval belief masses by wall-clock `dt_secs` and `half_life_secs`.
    pub fn decay_elapsed(&mut self, dt_secs: f64, half_life_secs: f64) {
        if let Some(retention) = crate::physics::retention_for_elapsed(dt_secs, half_life_secs) {
            self.decay(retention);
        }
    }

    /// Decay accumulated duration and interval belief masses across all operations.
    pub fn decay(&mut self, retention: f64) {
        for cadence in self.cadences.values_mut() {
            cadence.decay(retention);
        }
        for trajectory in self.trajectories.values_mut() {
            trajectory.decay(retention);
        }
    }

    /// Synthesize a cache/index claim from observed cold, warm, and build cadences.
    #[allow(clippy::too_many_arguments)]
    pub fn claim_cache(
        &self,
        id: impl Into<String>,
        actuator: impl Into<String>,
        cold_op: &str,
        warm_op: &str,
        build_op: &str,
        total_items: usize,
        affected_items: usize,
    ) -> Claim {
        let mut claim = Claim::named(id).on(actuator);
        let cold = self.cadences.get(cold_op);
        let warm = self.cadences.get(warm_op);
        let build = self.cadences.get(build_op);

        // `future_saving` is already `(cold - warm) / build`, so `cost` stays absent to avoid 1/build^2 penalty.
        if let (Some(cold_ns), Some(warm_ns), Some(build_ns)) = (
            cold.and_then(Cadence::duration_center),
            warm.and_then(Cadence::duration_center),
            build.and_then(Cadence::duration_center),
        ) {
            claim = claim.saving_from_durations(cold_ns, warm_ns, build_ns);
        }

        let query_interval = warm
            .and_then(Cadence::interval_center)
            .or_else(|| cold.and_then(Cadence::interval_center));
        let inv_interval = build.and_then(Cadence::interval_center);

        if let (Some(q_int), Some(i_int)) = (query_interval, inv_interval) {
            claim = claim.reusability_from_cadence(q_int, i_int);
        }

        if total_items > 0 {
            claim = claim.breadth_from_coverage(affected_items, total_items);
        }

        if let Some(b) = build {
            if b.dirty_observed && total_items > 0 && b.dirty > 0 {
                claim = claim.freshness_from_lag(b.dirty, total_items);
            } else if let (Some(age), Some(interval)) = (b.age_ns, query_interval.or(inv_interval))
            {
                claim = claim.freshness_from_age(age, interval);
            } else if b.dirty_observed && total_items > 0 {
                claim = claim.freshness_from_lag(b.dirty, total_items);
            }
        }

        claim
    }

    /// Synthesize a speculative pre-work claim whose urgency peaks near the next expected arrival.
    #[allow(clippy::too_many_arguments)]
    pub fn claim_anticipatory(
        &self,
        id: impl Into<String>,
        actuator: impl Into<String>,
        cold_op: &str,
        warm_op: &str,
        prep_op: &str,
        elapsed_since_last_ns: f64,
        cancelability: f64,
    ) -> Claim {
        let mut claim = Claim::named(id)
            .on(actuator)
            .cancelability(Quantity::derived(cancelability.clamp(0.0, 1.0)));
        let cold = self.cadences.get(cold_op);
        let warm = self.cadences.get(warm_op);
        let prep = self.cadences.get(prep_op);

        if let (Some(cold_ns), Some(warm_ns), Some(prep_ns)) = (
            cold.and_then(Cadence::duration_center),
            warm.and_then(Cadence::duration_center),
            prep.and_then(Cadence::duration_center),
        ) {
            claim = claim.saving_from_durations(cold_ns, warm_ns, prep_ns);
            if let Some(target_cad) = warm.or(cold) {
                let imm = target_cad.imminence(elapsed_since_last_ns, prep_ns);
                if imm.is_present() {
                    claim = claim.freshness_risk(imm);
                }
            }
        }
        if let (Some(q_int), Some(p_int)) = (
            warm.or(cold).and_then(Cadence::interval_center),
            prep.and_then(Cadence::interval_center),
        ) {
            claim = claim.reusability_from_cadence(q_int, p_int);
        }
        claim
    }

    /// Synthesize an SLO-backed claim from `op`'s CVaR95 latency against `budget_ns`.
    pub fn claim_slo(
        &self,
        id: impl Into<String>,
        actuator: impl Into<String>,
        op: &str,
        budget_ns: f64,
    ) -> Claim {
        let mut claim = Claim::named(id).on(actuator).slo(budget_ns);
        if let Some(cad) = self.cadences.get(op) {
            let pressure = cad.slo_pressure(budget_ns);
            if pressure.get().is_some_and(|p| p > 0.0) {
                claim = claim.deadline(pressure);
            }
        }
        claim
    }

    /// Synthesize a `Focus` from `op`'s latest/center duration against `budget_ns`.
    pub fn focus_on(&self, actuator: impl Into<String>, op: &str, budget_ns: f64) -> Focus {
        let actuator = actuator.into();
        let elapsed = self
            .cadences
            .get(op)
            .and_then(|c| c.last_duration().or_else(|| c.duration_center()));
        match elapsed {
            Some(elapsed_ns) => Focus::from_latency(Some(actuator), elapsed_ns, budget_ns),
            None => Focus::on(actuator, Quantity::absent()),
        }
    }

    /// Compute realized cache saving from `stats` and recorded `cold_op`, `warm_op`, `build_op` cadences.
    pub fn realized_cache_saving(
        &self,
        stats: &CacheStats,
        cold_op: &str,
        warm_op: &str,
        build_op: &str,
    ) -> Option<f64> {
        let cold_ns = self.cadences.get(cold_op)?.duration_center()?;
        let warm_ns = self.cadences.get(warm_op)?.duration_center()?;
        let build_ns = self.cadences.get(build_op)?.duration_center()?;
        stats.realized_saving(cold_ns, warm_ns, build_ns)
    }
}
