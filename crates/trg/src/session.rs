use std::collections::{BTreeMap, BTreeSet};

use crate::belief::Belief;
use crate::decide::{self, Decision, Inputs};
use crate::quantity::{Provenance, Quantity};
use crate::world::{Actuator, Cap, Claim, Focus, Observation, Outcome};

/// Remembered effort, and one belief each for pressure, unit cost, and
/// claim fidelity. Each declared coupling keeps its belief on the actuator.
///
/// The governor proposes effort. It does not run actuators. Absent pressure
/// is not stored as zero. A level that stays is followed. One outlier does
/// not replace the center. Fidelity is realized saving over the assertion,
/// and it is unknown until a settlement is accepted. Retiring the claim name
/// drops that belief and the assertion it was divided by. A coupling's center
/// starts at the builder coefficient.
#[derive(Clone, Debug)]
pub struct Governor {
    actuators: Vec<Actuator>,
    last_effort: BTreeMap<String, f64>,
    pressure: BTreeMap<String, Belief>,
    costs: BTreeMap<String, Belief>,
    fidelity: BTreeMap<String, Belief>,
    asserted: BTreeMap<String, Quantity>,
}

impl Governor {
    /// No remembered effort, pressure, unit cost, or claim fidelity.
    ///
    /// Baselines belong to the actuators. They are not a history of decisions.
    /// A coupling belief is already seeded from the coefficient stored on its edge.
    pub fn new(actuators: impl IntoIterator<Item = Actuator>) -> Self {
        let mut seen = BTreeSet::new();
        let actuators = actuators
            .into_iter()
            .filter(|a| seen.insert(a.id.clone()))
            .collect();
        Self {
            actuators,
            last_effort: BTreeMap::new(),
            pressure: BTreeMap::new(),
            costs: BTreeMap::new(),
            fidelity: BTreeMap::new(),
            asserted: BTreeMap::new(),
        }
    }

    /// Register `actuator` if no actuator with the same ID is registered yet.
    pub fn ensure_actuator(&mut self, actuator: Actuator) {
        if !self.actuators.iter().any(|a| a.id == actuator.id) {
            self.actuators.push(actuator);
        }
    }

    /// Look up the registration index of `id` for use with [`Governor::decide_efforts`].
    pub fn actuator_index(&self, id: &str) -> Option<usize> {
        self.actuators.iter().position(|a| a.id == id)
    }

    /// Slice of registered actuators in registration order.
    pub fn actuators(&self) -> &[Actuator] {
        &self.actuators
    }

    /// Last remembered effort for `id`, or `None` if not yet decided.
    pub fn remembered_effort(&self, id: &str) -> Option<f64> {
        self.last_effort.get(id).copied()
    }

    /// Restore or clear the remembered effort for `id` (used to keep idle caps from erasing warm history).
    pub fn restore_effort(&mut self, id: &str, effort: Option<f64>) {
        match effort {
            Some(v) if v.is_finite() && v >= 0.0 => {
                self.last_effort.insert(id.to_owned(), v);
            }
            _ => {
                self.last_effort.remove(id);
            }
        }
    }

    /// Propose effort, then remember that effort, the observed pressure, and
    /// each claim's asserted future saving.
    ///
    /// The stored effort is what a later [`Governor::measure`] divides by.
    ///
    /// Later prices use the pressure belief. Its spread stays unknown until a
    /// second present reading, and a spread of zero adds nothing. Absent
    /// pressure is not written as zero, and a cap is not a price. A claim
    /// with no fidelity belief keeps its asserted future saving. A claim with
    /// a belief uses that assertion times the fidelity center. The stored
    /// assertion is what a later [`Governor::settle`] compares against.
    /// [`Governor::retire`] drops the name's belief and that assertion.
    pub fn decide(
        &mut self,
        observations: &[Observation],
        claims: &[Claim],
        caps: &[Cap],
    ) -> Decision {
        self.decide_focus(observations, claims, caps, None)
    }

    /// [`Governor::decide`] with the lateness of the thing a person is in.
    ///
    /// `focus` absent is not a debt of zero. The debt is not stored. A later
    /// decide without it does not keep the previous lateness.
    pub fn decide_focus(
        &mut self,
        observations: &[Observation],
        claims: &[Claim],
        caps: &[Cap],
        focus: Option<&Focus>,
    ) -> Decision {
        self.decide_inner(observations, claims, caps, focus, None)
    }

    /// Rate-invariant [`Governor::decide_focus`] scaled by elapsed `dt_secs` relative to `ref_tick_secs`.
    pub fn decide_dt(
        &mut self,
        dt_secs: f64,
        ref_tick_secs: f64,
        observations: &[Observation],
        claims: &[Claim],
        caps: &[Cap],
        focus: Option<&Focus>,
    ) -> Decision {
        let ratio = if dt_secs.is_finite()
            && ref_tick_secs.is_finite()
            && dt_secs >= 0.0
            && ref_tick_secs > 0.0
        {
            Some(dt_secs / ref_tick_secs)
        } else {
            None
        };
        self.decide_inner(observations, claims, caps, focus, ratio)
    }

    /// Write proposed efforts into `out` in actuator registration order, reusing `out`'s buffer.
    pub fn decide_efforts(
        &mut self,
        observations: &[Observation],
        claims: &[Claim],
        caps: &[Cap],
        focus: Option<&Focus>,
        out: &mut Vec<f64>,
    ) {
        let decision = self.decide_inner(observations, claims, caps, focus, None);
        out.clear();
        out.reserve(self.actuators.len());
        for actuator in &self.actuators {
            let effort = decision.effort_of(&actuator.id).unwrap_or(0.0);
            out.push(effort);
        }
    }

    fn decide_inner(
        &mut self,
        observations: &[Observation],
        claims: &[Claim],
        caps: &[Cap],
        focus: Option<&Focus>,
        dt_scale: Option<f64>,
    ) -> Decision {
        let (priced, pressure_spread, updated) =
            fold_present(&self.pressure, observations, dt_scale);
        let decision = self.evaluate(&priced, &pressure_spread, claims, caps, focus, dt_scale);
        // Keep transient focus cuts out of remembered `last_effort` for non-focused actuators;
        // the focused actuator itself keeps its actual issued effort so it can ramp cleanly.
        let remembered = if decision.focus_debt.is_some() {
            let shadow = self
                .evaluate(&priced, &pressure_spread, claims, caps, None, dt_scale)
                .efforts;
            let focused_id = focus.and_then(|f| f.actuator.as_deref());
            shadow
                .into_iter()
                .map(|(id, sh)| {
                    if focused_id == Some(id.as_str()) {
                        let actual = decision.effort_of(&id).unwrap_or(sh);
                        (id, actual)
                    } else {
                        (id, sh)
                    }
                })
                .collect()
        } else {
            decision.efforts.clone()
        };
        self.pressure.extend(updated);
        for (id, effort) in remembered {
            self.last_effort.insert(id, effort);
        }
        self.remember_assertions(claims);
        decision
    }

    /// Remember a measured unit cost for the resource that actuator spends.
    ///
    /// The price uses that cost's center. Once two costs are present, their
    /// spread is added in the same units. A derived or absent outcome is not
    /// a sample. A finite cost is folded, and a negative cost is that reading.
    /// It is not stored as zero. A non-finite cost is not a sample and is not
    /// folded. This call does not decide effort.
    pub fn report(&mut self, outcome: Outcome) {
        if outcome.unit_cost.provenance() != Provenance::Measured {
            return;
        }
        // A non-finite cost stays absent. It is not folded and not stored as zero.
        let Some(cost) = outcome.unit_cost.get().filter(|cost| cost.is_finite()) else {
            return;
        };
        // A non-finite or negative weight is not a sample and is not stored as zero.
        if outcome
            .weight
            .is_some_and(|weight| !weight.is_finite() || weight < 0.0)
        {
            return;
        }
        let Some(spent) = self
            .actuators
            .iter()
            .find(|actuator| actuator.id == outcome.actuator)
            .map(|actuator| actuator.spends.clone())
        else {
            return;
        };
        let mut belief = self.costs.get(&spent).cloned().unwrap_or_default();
        // A finite negative cost is a reading. It is not stored as zero.
        belief.fold(cost, outcome.weight);
        if belief.mass > 0.0 {
            self.costs.insert(spent, belief);
        }
    }

    /// Remember how much of a named claim's promised saving actually arrived.
    ///
    /// `claim` is the name passed to [`Claim::named`]. `realized` is that
    /// saving. The assertion is the future saving from the most recent
    /// [`Governor::decide`] that included the name. A missing claim, an
    /// absent future saving, a measured zero, or a non-finite `realized` is
    /// not a sample and is not stored as zero. The reading is realized over
    /// asserted, and it uses the same belief update as pressure. This call
    /// does not decide effort. `weight` absent is one vote.
    pub fn settle(&mut self, claim: impl Into<String>, realized: f64) {
        self.settle_weighted(claim, realized, None);
    }

    /// [`Governor::settle`] with a host weight. Absent weight is one.
    ///
    /// A non-finite or negative weight ignores the reading. A weight of zero
    /// accepts it and does not move the fidelity belief.
    pub fn settle_weighted(
        &mut self,
        claim: impl Into<String>,
        realized: f64,
        weight: Option<f64>,
    ) {
        if !realized.is_finite() {
            return;
        }
        if weight.is_some_and(|weight| !weight.is_finite() || weight < 0.0) {
            return;
        }
        let claim = claim.into();
        let Some(asserted) = self.asserted.get(&claim).copied() else {
            return;
        };
        let Some(saving) = asserted.get() else {
            return;
        };
        // A measured zero is not a saving to form a ratio against.
        if asserted.provenance() == Provenance::Measured && saving == 0.0 {
            return;
        }
        let ratio = realized / saving;
        if !ratio.is_finite() {
            return;
        }
        let mut belief = self.fidelity.get(&claim).cloned().unwrap_or_default();
        belief.fold(ratio, weight);
        if belief.mass > 0.0 {
            self.fidelity.insert(claim, belief);
        }
    }

    /// Drop the fidelity belief and stored assertion for one claim name.
    ///
    /// `claim` is the name passed to [`Claim::named`]. The center, spread,
    /// mass, and residual go with the belief, and so does the future saving
    /// a later [`Governor::settle`] would divide by. Actuators, coupling
    /// beliefs, pressure, unit cost, remembered effort, and every other claim
    /// stay. A name that is not stored is left as it was. Nothing is written
    /// in its place. This call does not decide effort.
    pub fn retire(&mut self, claim: impl Into<String>) {
        let claim = claim.into();
        self.fidelity.remove(&claim);
        self.asserted.remove(&claim);
    }

    /// Decay belief masses continuously using wall-clock `dt_secs` and `half_life_secs`.
    pub fn decay_elapsed(&mut self, dt_secs: f64, half_life_secs: f64) {
        if let Some(retention) = crate::physics::retention_for_elapsed(dt_secs, half_life_secs) {
            self.decay(retention);
        }
    }

    /// Decay accumulated belief mass across pressure, unit cost, fidelity, and couplings.
    pub fn decay(&mut self, retention: f64) {
        if !retention.is_finite() || !(0.0..=1.0).contains(&retention) {
            return;
        }
        for belief in self.pressure.values_mut() {
            belief.decay(retention);
        }
        self.pressure.retain(|_, b| b.mass > 0.0);
        for belief in self.costs.values_mut() {
            belief.decay(retention);
        }
        self.costs.retain(|_, b| b.mass > 0.0);
        for belief in self.fidelity.values_mut() {
            belief.decay_toward(retention, 1.0);
        }
        self.fidelity.retain(|_, b| b.mass > 0.0);
        for actuator in &mut self.actuators {
            actuator.decay_couplings(retention);
        }
    }

    /// Remember the induced load measured on a declared coupling.
    ///
    /// `actuator` is the one that ran. `resource` is the coupled resource.
    /// `induced` is the load measured there after the most recent
    /// [`Governor::decide`]. The reading is that load divided by the effort
    /// that decide stored. An edge that was never declared is not created.
    /// Absent effort, zero effort, and a non-finite load are not samples. A
    /// measured zero is a ratio of zero. The builder coefficient was the
    /// first reading, so the first accepted measurement moves the center
    /// halfway toward the ratio. Later measurements use that same update.
    /// This call does not decide effort. `weight` absent is one vote.
    pub fn measure(
        &mut self,
        actuator: impl Into<String>,
        resource: impl Into<String>,
        induced: f64,
    ) {
        self.measure_weighted(actuator, resource, induced, None);
    }

    /// [`Governor::measure`] with a host weight. Absent weight is one.
    ///
    /// A non-finite or negative weight ignores the reading. A weight of zero
    /// accepts it and does not move the coupling belief.
    pub fn measure_weighted(
        &mut self,
        actuator: impl Into<String>,
        resource: impl Into<String>,
        induced: f64,
        weight: Option<f64>,
    ) {
        if !induced.is_finite() {
            return;
        }
        if weight.is_some_and(|weight| !weight.is_finite() || weight < 0.0) {
            return;
        }
        let actuator_id = actuator.into();
        let resource = resource.into();
        let declared = self.actuators.iter().any(|actuator| {
            actuator.id == actuator_id && actuator.couplings.contains_key(&resource)
        });
        if !declared {
            return;
        }
        let Some(effort) = self.last_effort.get(&actuator_id).copied() else {
            return;
        };
        if !effort.is_finite() || effort == 0.0 {
            return;
        }
        let ratio = induced / effort;
        if !ratio.is_finite() {
            return;
        }
        let Some(actuator) = self
            .actuators
            .iter_mut()
            .find(|actuator| actuator.id == actuator_id)
        else {
            return;
        };
        actuator.revise_coupling(&resource, ratio, weight);
    }

    /// The decision the current memory would make.
    ///
    /// Counterfactual does not write pressure, fidelity, a coupling belief,
    /// or a claim's asserted future saving. It does not retire a claim name.
    /// It does not replace the effort a later measurement divides by. Effort,
    /// pressure, unit costs, fidelity, and coupling centers stay as they were.
    pub fn counterfactual(
        &self,
        observations: &[Observation],
        claims: &[Claim],
        caps: &[Cap],
    ) -> Decision {
        self.counterfactual_focus(observations, claims, caps, None)
    }

    /// [`Governor::counterfactual`] with the same focus input as [`Governor::decide_focus`].
    ///
    /// It still does not write. The debt is not remembered.
    pub fn counterfactual_focus(
        &self,
        observations: &[Observation],
        claims: &[Claim],
        caps: &[Cap],
        focus: Option<&Focus>,
    ) -> Decision {
        let (priced, pressure_spread, _) = fold_present(&self.pressure, observations, None);
        self.evaluate(&priced, &pressure_spread, claims, caps, focus, None)
    }

    fn evaluate(
        &self,
        observations: &[Observation],
        pressure_spread: &BTreeMap<String, f64>,
        claims: &[Claim],
        caps: &[Cap],
        focus: Option<&Focus>,
        dt_scale: Option<f64>,
    ) -> Decision {
        let (beliefs, cost_spread) = belief_parts(&self.costs);
        let fidelity = fidelity_centers(&self.fidelity);
        decide::decide(Inputs {
            actuators: &self.actuators,
            observations,
            claims,
            caps,
            beliefs: &beliefs,
            pressure_spread,
            cost_spread: &cost_spread,
            last_effort: &self.last_effort,
            fidelity: &fidelity,
            focus,
            dt_scale,
        })
    }

    fn remember_assertions(&mut self, claims: &[Claim]) {
        for claim in claims {
            self.asserted.insert(claim.id.clone(), claim.future_saving);
        }
    }
}

fn samples(observations: &[Observation]) -> BTreeMap<String, (f64, Option<f64>)> {
    let mut latest = BTreeMap::new();
    for observation in observations {
        let Some(pressure) = observation.pressure.get() else {
            continue;
        };
        latest.insert(
            observation.resource.clone(),
            (pressure.max(0.0), observation.weight),
        );
    }
    latest
}

fn fold_present(
    stored: &BTreeMap<String, Belief>,
    observations: &[Observation],
    dt_scale: Option<f64>,
) -> (
    Vec<Observation>,
    BTreeMap<String, f64>,
    BTreeMap<String, Belief>,
) {
    let sampled = samples(observations);
    let mut out = observations.to_vec();
    let mut last = BTreeMap::new();
    for (index, observation) in out.iter().enumerate() {
        if observation.pressure.get().is_some() {
            last.insert(observation.resource.clone(), index);
        }
    }
    let mut spreads = BTreeMap::new();
    let mut updated = BTreeMap::new();
    for (resource, (sample, weight)) in sampled {
        let Some(index) = last.get(&resource).copied() else {
            continue;
        };
        if weight.is_some_and(|weight| !weight.is_finite() || weight < 0.0) {
            restore_pressure(&mut out[index], stored.get(&resource), &mut spreads);
            continue;
        }
        // Scale observation folding weight by `dt_scale` so high-rate polling stays rate-invariant.
        let eff_weight = match dt_scale {
            Some(scale) if scale.is_finite() && scale >= 0.0 => Some(weight.unwrap_or(1.0) * scale),
            _ => weight,
        };
        let mut belief = stored.get(&resource).cloned().unwrap_or_default();
        belief.fold(sample, eff_weight);
        if belief.mass == 0.0 {
            out[index].pressure = Quantity::absent();
            continue;
        }
        out[index].pressure = Quantity::derived(belief.center);
        if let Some(spread) = belief.spread {
            spreads.insert(resource.clone(), spread);
        }
        updated.insert(resource, belief);
    }
    (out, spreads, updated)
}

fn restore_pressure(
    observation: &mut Observation,
    stored: Option<&Belief>,
    spreads: &mut BTreeMap<String, f64>,
) {
    let Some(belief) = stored else {
        observation.pressure = Quantity::absent();
        return;
    };
    if belief.mass == 0.0 {
        observation.pressure = Quantity::absent();
        return;
    }
    observation.pressure = Quantity::derived(belief.center);
    if let Some(spread) = belief.spread {
        spreads.insert(observation.resource.clone(), spread);
    }
}

fn fidelity_centers(beliefs: &BTreeMap<String, Belief>) -> BTreeMap<String, f64> {
    beliefs
        .iter()
        .filter(|(_, belief)| belief.mass > 0.0)
        .map(|(claim, belief)| (claim.clone(), belief.center))
        .collect()
}

fn belief_parts(
    beliefs: &BTreeMap<String, Belief>,
) -> (BTreeMap<String, Quantity>, BTreeMap<String, f64>) {
    let mut centers = BTreeMap::new();
    let mut spreads = BTreeMap::new();
    for (resource, belief) in beliefs {
        if belief.mass == 0.0 {
            continue;
        }
        centers.insert(resource.clone(), Quantity::derived(belief.center));
        if let Some(spread) = belief.spread {
            spreads.insert(resource.clone(), spread);
        }
    }
    (centers, spreads)
}

#[cfg(test)]
mod tests {
    use crate::belief::Belief;

    fn fold_all(readings: impl IntoIterator<Item = f64>) -> Belief {
        let mut belief = Belief::default();
        for reading in readings {
            belief.fold(reading, None);
        }
        belief
    }

    #[test]
    fn the_first_reading_leaves_spread_unknown_and_the_second_splits_the_pair() {
        let once = fold_all([4.0]);
        assert_eq!(once.center, 4.0);
        assert_eq!(once.mass, 1.0);
        assert_eq!(once.residual, 0.0);
        assert!(once.spread.is_none());

        let flat = fold_all([4.0, 4.0]);
        assert_eq!(flat.center, 4.0);
        assert_eq!(flat.mass, 2.0);
        assert_eq!(flat.residual, 0.0);
        assert_eq!(flat.spread, Some(0.0));

        let wide = fold_all([0.0, 0.5]);
        assert_eq!(wide.center, 0.0_f64.midpoint(0.5));
        assert_eq!(wide.spread, Some((0.5 - 0.0) / 2.0));
        assert_eq!(wide.mass, 2.0);
        assert_eq!(wide.residual, 0.5 - wide.center);
    }

    #[test]
    fn a_non_finite_mass_sum_replaces_the_center_with_the_reading() {
        use super::Governor;
        use crate::decide::Decision;
        use crate::world::{Actuator, Claim, Observation};

        let weight = 1e308;
        let mut belief = Belief::default();
        belief.fold(5.0, Some(weight));
        assert_eq!(belief.center, 5.0);
        assert_eq!(belief.mass, weight);
        assert!(belief.spread.is_none());
        assert!(!(belief.mass + weight).is_finite());

        belief.fold(1.0, Some(weight));
        assert_eq!(belief.center, 1.0);
        assert!(belief.center.is_finite());
        assert_eq!(belief.mass, weight);
        assert!(belief.mass.is_finite());
        assert_eq!(belief.spread, Some((5.0_f64 - 1.0).abs()));
        assert!(belief.spread.is_some_and(|spread| spread.is_finite()));
        assert_eq!(belief.residual, 0.0);

        let mut level = Belief::default();
        level.fold(3.0, Some(1.0));
        assert_eq!(level.center, 3.0);
        level.fold(3.0, Some(1.0));
        assert_eq!(level.center, 3.0);
        assert_eq!(level.mass, 2.0);
        assert_eq!(level.spread, Some(0.0));

        let first = 3.0;
        let second = 5.0;
        let mut apart = Belief::default();
        apart.fold(first, Some(1.0));
        apart.fold(second, Some(1.0));
        assert_eq!(apart.center, first.midpoint(second));
        assert_eq!(apart.spread, Some((second - first).abs() / 2.0));
        assert_eq!(apart.mass, 2.0);

        let seen =
            |pressure: f64, weight: f64| [Observation::measured("cpu", pressure).weight(weight)];
        let claims = [Claim::named("open").visibility(4.0).on("worker")];
        let effort = |decision: &Decision| {
            decision
                .efforts
                .iter()
                .find(|(id, _)| id == "worker")
                .map(|(_, effort)| *effort)
                .expect("worker")
        };
        let mut governor = Governor::new([Actuator::new("worker", "cpu", 1.0, 0.0)]);
        let mut plain = Governor::new([Actuator::new("worker", "cpu", 1.0, 0.0)]);
        let opened = governor.decide(&seen(5.0, weight), &claims, &[]);
        let ordinary = plain.decide(&seen(5.0, 1.0), &claims, &[]);
        assert_eq!(opened.pressure_center.get("cpu"), Some(&5.0));
        assert_eq!(opened.pressure_center, ordinary.pressure_center);
        assert!(effort(&opened).is_finite());
        assert_eq!(opened.efforts, ordinary.efforts);

        let later = governor.decide(&seen(5.0, -1.0), &claims, &[]);
        let later_plain = plain.decide(&seen(5.0, -1.0), &claims, &[]);
        assert_eq!(later.pressure_center.get("cpu"), Some(&5.0));
        assert!(effort(&later).is_finite());
        assert_eq!(later.efforts, later_plain.efforts);

        let replaced = governor.decide(&seen(1.0, weight), &claims, &[]);
        assert_eq!(replaced.pressure_center.get("cpu"), Some(&1.0));
        assert!(
            replaced
                .pressure_center
                .get("cpu")
                .is_some_and(|center| center.is_finite())
        );
        let spread = replaced
            .pressure_spread
            .get("cpu")
            .copied()
            .expect("spread");
        assert_eq!(spread, (5.0_f64 - 1.0).abs());
        assert!(spread.is_finite());
        assert!(effort(&replaced).is_finite());

        let mut pair = Governor::new([Actuator::new("worker", "cpu", 1.0, 0.0)]);
        pair.decide(&seen(3.0, 1.0), &[], &[]);
        let flat = pair.decide(&seen(3.0, 1.0), &[], &[]);
        assert_eq!(flat.pressure_center.get("cpu"), Some(&3.0));
        assert_eq!(flat.pressure_spread.get("cpu"), Some(&0.0));

        let mut wide = Governor::new([Actuator::new("worker", "cpu", 1.0, 0.0)]);
        wide.decide(&seen(first, 1.0), &[], &[]);
        let moved = wide.decide(&seen(second, 1.0), &[], &[]);
        assert_eq!(
            moved.pressure_center.get("cpu"),
            Some(&first.midpoint(second))
        );
        assert_eq!(
            moved.pressure_spread.get("cpu"),
            Some(&((second - first).abs() / 2.0))
        );
    }

    #[test]
    fn a_shift_at_huge_weight_moves_the_center_to_the_reading() {
        use super::Governor;
        use crate::decide::Decision;
        use crate::world::{Actuator, Claim, Observation};

        let weight = 1e308;
        let mut belief = Belief::default();
        belief.fold(0.0, Some(1.0));
        belief.fold(1.0, Some(1.0));
        assert_eq!(belief.center, 0.0_f64.midpoint(1.0));
        assert_eq!(belief.mass, 2.0);
        assert_eq!(belief.residual, 1.0 - belief.center);
        assert_eq!(belief.spread, Some((1.0 - 0.0) / 2.0));
        let dev = (2.0 - belief.center).abs();
        assert!(belief.residual * (2.0 - belief.center) > 0.0);
        assert!((weight * dev).is_finite());
        let held = belief.center;
        belief.fold(2.0, Some(weight));
        assert_eq!(belief.center, 2.0);
        assert!(belief.center.is_finite());
        assert_ne!(belief.center, held);
        assert!(belief.mass.is_finite() && belief.mass >= weight);
        assert_eq!(belief.spread, Some(dev));
        assert!(belief.spread.is_some_and(|spread| spread.is_finite()));
        assert_eq!(belief.residual, 0.0);

        let reading = 100.0;
        let mut far = Belief::default();
        far.fold(0.0, Some(1.0));
        assert_eq!(far.center, 0.0);
        far.fold(1.0, Some(1.0));
        assert_eq!(far.center, 0.0_f64.midpoint(1.0));
        assert_eq!(far.mass, 2.0);
        let dev = (reading - far.center).abs();
        assert!(far.residual * (reading - far.center) > 0.0);
        assert!(!(weight * dev).is_finite());
        let held = far.center;
        far.fold(reading, Some(weight));
        assert_eq!(far.center, reading);
        assert!(!far.center.is_nan());
        assert!(far.center.is_finite());
        assert_ne!(far.center, held);
        assert!(far.mass.is_finite() && far.mass >= weight);
        assert_eq!(far.spread, Some(dev));
        assert!(far.spread.is_some_and(|spread| spread.is_finite()));
        assert_eq!(far.residual, 0.0);

        let mut replaced = Belief::default();
        replaced.fold(5.0, Some(weight));
        replaced.fold(1.0, Some(weight));
        assert_eq!(replaced.center, 1.0);
        assert!(replaced.center.is_finite());
        assert_eq!(replaced.mass, weight);
        assert!(replaced.spread.is_some_and(|spread| spread.is_finite()));

        let mut level = Belief::default();
        level.fold(3.0, Some(1.0));
        level.fold(3.0, Some(1.0));
        assert_eq!(level.center, 3.0);
        assert_eq!(level.spread, Some(0.0));

        let seen =
            |pressure: f64, weight: f64| [Observation::measured("cpu", pressure).weight(weight)];
        let claims = [Claim::named("open").visibility(4.0).on("worker")];
        let effort = |decision: &Decision| {
            decision
                .efforts
                .iter()
                .find(|(id, _)| id == "worker")
                .map(|(_, effort)| *effort)
                .expect("worker")
        };
        let mut governor = Governor::new([Actuator::new("worker", "cpu", 1.0, 0.0)]);
        let opened = governor.decide(&seen(0.0, 1.0), &claims, &[]);
        assert_eq!(opened.pressure_center.get("cpu"), Some(&0.0));
        assert!(!opened.pressure_spread.contains_key("cpu"));
        let halfway = governor.decide(&seen(1.0, 1.0), &claims, &[]);
        assert_eq!(halfway.pressure_center.get("cpu"), Some(&0.5));
        let shifted = governor.decide(&seen(2.0, weight), &claims, &[]);
        assert_eq!(shifted.pressure_center.get("cpu"), Some(&2.0));
        assert!(
            shifted
                .pressure_center
                .get("cpu")
                .is_some_and(|center| center.is_finite())
        );
        let spread = shifted.pressure_spread.get("cpu").copied().expect("spread");
        assert_eq!(spread, (2.0_f64 - 0.5).abs());
        assert!(spread.is_finite());
        assert!(effort(&shifted).is_finite());

        let mut overflow = Governor::new([Actuator::new("worker", "cpu", 1.0, 0.0)]);
        let rested = overflow.decide(&seen(0.0, 1.0), &claims, &[]);
        assert_eq!(rested.pressure_center.get("cpu"), Some(&0.0));
        let split = overflow.decide(&seen(1.0, 1.0), &claims, &[]);
        assert_eq!(split.pressure_center.get("cpu"), Some(&0.5));
        let moved = overflow.decide(&seen(reading, weight), &claims, &[]);
        assert_eq!(moved.pressure_center.get("cpu"), Some(&reading));
        assert!(
            moved
                .pressure_center
                .get("cpu")
                .is_some_and(|center| !center.is_nan() && center.is_finite())
        );
        let spread = moved.pressure_spread.get("cpu").copied().expect("spread");
        assert_eq!(spread, (reading - 0.5).abs());
        assert!(spread.is_finite());
        assert!(effort(&moved).is_finite());
    }

    #[test]
    fn one_outlier_after_equal_readings_moves_less_than_halfway() {
        let calm = 1.0;
        let outlier = 5.0;
        let pair = fold_all([calm, outlier]);
        assert_eq!(pair.center, calm.midpoint(outlier));

        let mut belief = fold_all([calm, calm, calm]);
        assert_eq!(belief.spread, Some(0.0));
        assert_eq!(belief.residual, 0.0);
        let mass = belief.mass;
        belief.fold(outlier, None);
        assert_eq!(belief.mass, mass + 1.0);
        assert!(belief.center > calm && belief.center < outlier);
        assert!((belief.center - calm).abs() < (pair.center - calm).abs());

        let mass = belief.mass;
        belief.fold(outlier, None);
        assert!(belief.mass < mass);
        assert!((belief.center - outlier).abs() <= (belief.center - calm).abs());
    }

    #[test]
    fn a_level_that_stays_is_followed_and_a_flip_takes_one_vote() {
        let calm = 1.0;
        let next = 5.0;
        let mut belief = fold_all(std::iter::repeat_n(calm, 30));
        assert_eq!(belief.center, calm);
        assert_eq!(belief.spread, Some(0.0));
        assert_eq!(belief.residual, 0.0);

        belief.fold(next, None);
        assert!((belief.center - calm).abs() < (belief.center - next).abs());
        for _ in 0..4 {
            belief.fold(next, None);
        }
        assert!((belief.center - next).abs() < (belief.center - calm).abs());

        let center = belief.center;
        belief.fold(calm, None);
        assert!(belief.center < center);
        assert!(belief.center > calm);
        let after_one = belief.center;
        belief.fold(calm, None);
        assert!(belief.center < after_one);
    }

    #[test]
    fn settlement_follows_the_same_update_as_pressure() {
        use super::Governor;
        use crate::world::{Actuator, Claim, Observation};

        let asserted = 4.0;
        let expected = fold_all([0.0, 0.0, 1.0, 1.0]);
        let mut governor = Governor::new([Actuator::new("worker", "cpu", 1.0, 0.0)]);
        let seen = [Observation::measured("cpu", 0.0)];
        let claims = [Claim::named("later").future_saving(asserted).on("worker")];
        governor.decide(&seen, &claims, &[]);
        governor.settle("later", 0.0);
        governor.settle("later", 0.0);
        governor.settle("later", asserted);
        governor.settle("later", asserted);
        let decision = governor.decide(&seen, &claims, &[]);
        assert_eq!(decision.fidelity.get("later"), Some(&expected.center));
    }

    #[test]
    fn retire_drops_that_claim_and_leaves_every_other_belief() {
        use super::Governor;
        use crate::world::{Actuator, Claim, Observation, Outcome};

        let mut governor =
            Governor::new([Actuator::new("worker", "cpu", 1.0, 0.0).couples("power", 0.5)]);
        let seen = [
            Observation::measured("cpu", 0.2),
            Observation::measured("power", 0.0),
        ];
        let claims = [
            Claim::named("later").future_saving(4.0).on("worker"),
            Claim::named("keep").future_saving(2.0).on("worker"),
        ];
        governor.decide(&seen, &claims, &[]);
        governor.settle("later", 0.0);
        governor.settle("later", 4.0);
        governor.settle("keep", 2.0);
        governor.report(Outcome::measured("worker", 3.0));
        let spent = governor.last_effort.get("worker").copied().unwrap();
        governor.measure("worker", "power", spent);

        let prior = governor.fidelity.get("later").cloned().unwrap();
        assert_eq!(prior.mass, 2.0);
        assert!(prior.spread.is_some());
        assert!(governor.asserted.contains_key("later"));
        let keep = governor.fidelity.get("keep").cloned().unwrap();
        let keep_asserted = governor.asserted.get("keep").copied().unwrap();
        let pressure = governor.pressure.clone();
        let costs = governor.costs.clone();
        let last_effort = governor.last_effort.clone();
        let actuators = governor.actuators.clone();

        governor.retire("later");
        assert!(!governor.fidelity.contains_key("later"));
        assert!(!governor.asserted.contains_key("later"));
        assert_eq!(governor.fidelity.get("keep"), Some(&keep));
        assert_eq!(governor.asserted.get("keep").copied(), Some(keep_asserted));
        assert_eq!(governor.pressure, pressure);
        assert_eq!(governor.costs, costs);
        assert_eq!(governor.last_effort, last_effort);
        assert_eq!(governor.actuators, actuators);

        governor.settle("later", 4.0);
        assert!(!governor.fidelity.contains_key("later"));
        assert_eq!(governor.fidelity.get("keep"), Some(&keep));

        governor.retire("missing");
        assert!(!governor.fidelity.contains_key("missing"));
        assert!(!governor.asserted.contains_key("missing"));
        assert_eq!(governor.fidelity.len(), 1);
        assert_eq!(governor.pressure, pressure);
        assert_eq!(governor.actuators, actuators);
    }

    #[test]
    fn counterfactual_returns_the_decide_and_leaves_the_belief_maps() {
        use super::Governor;
        use crate::world::{Actuator, Cap, Claim, Observation, Outcome};

        let mut governor =
            Governor::new([Actuator::new("worker", "cpu", 1.0, 2.0).couples("power", 0.5)]);
        let seen = [
            Observation::measured("cpu", 0.4),
            Observation::measured("power", 0.1),
        ];
        let claims = [Claim::named("later").future_saving(4.0).on("worker")];
        governor.decide(&seen, &claims, &[]);
        governor.report(Outcome::measured("worker", 2.0));
        governor.settle("later", 1.0);
        let spent = governor.last_effort.get("worker").copied().unwrap();
        governor.measure("worker", "power", spent + spent);
        assert_ne!(governor.actuators[0].coupling_center("power"), Some(0.5));
        assert!(governor.fidelity.contains_key("later"));

        let fidelity = governor.fidelity.clone();
        let pressure = governor.pressure.clone();
        let costs = governor.costs.clone();
        let asserted = governor.asserted.clone();
        let last_effort = governor.last_effort.clone();
        let actuators = governor.actuators.clone();

        let other_seen = [
            Observation::measured("cpu", 9.0),
            Observation::measured("power", 3.0).capacity(0.2),
        ];
        let other_claims = [Claim::named("other")
            .future_saving(20.0)
            .visibility(5.0)
            .on("worker")];
        let caps = [Cap::new("lid", "worker", 0.3)];
        let mut twin = governor.clone();
        let probed = governor.counterfactual(&other_seen, &other_claims, &caps);
        let decided = twin.decide(&other_seen, &other_claims, &caps);
        assert_eq!(probed, decided);
        assert_eq!(governor.fidelity, fidelity);
        assert_eq!(governor.pressure, pressure);
        assert_eq!(governor.costs, costs);
        assert_eq!(governor.asserted, asserted);
        assert_eq!(governor.last_effort, last_effort);
        assert_eq!(governor.actuators, actuators);
        assert_ne!(twin.pressure, pressure);
        assert_ne!(twin.asserted, asserted);
        assert_ne!(twin.last_effort, last_effort);
        assert_eq!(twin.fidelity, fidelity);
        assert_eq!(twin.costs, costs);
        assert_eq!(twin.actuators, actuators);
    }

    #[test]
    fn a_slow_step_moves_down_toward_a_lower_target() {
        use super::Governor;
        use crate::world::{Actuator, Claim, Observation};

        let baseline = 1.0;
        let seen = [Observation::measured("cpu", 0.0)];
        let mut governor = Governor::new([Actuator::new("worker", "cpu", baseline, 0.0)]);
        let raised = governor.decide(
            &seen,
            &[Claim::named("later").future_saving(4.0).on("worker")],
            &[],
        );
        let first = raised
            .releases
            .iter()
            .find(|item| item.actuator == "worker")
            .expect("worker");
        assert_eq!(
            raised.prices.get("cpu").and_then(|price| price.get()),
            Some(0.0)
        );
        assert_eq!(first.baseline, baseline);
        assert_eq!(first.churn, 0.0);
        assert_eq!(first.previous, baseline);
        assert_eq!(first.target, 1.0 + 4.0 / 5.0);
        assert_eq!(first.effort, 1.0 + 4.0 / 5.0);
        assert!(first.bound_by.is_empty());
        assert!(raised.bound_by.is_empty());

        governor.actuators[0] = governor.actuators[0].clone().churn(9.0);
        let lowered = governor.decide(
            &seen,
            &[Claim::named("later").future_saving(-4.0).on("worker")],
            &[],
        );
        let second = lowered
            .releases
            .iter()
            .find(|item| item.actuator == "worker")
            .expect("worker");
        let target = 1.0 + (1.0 * -4.0) / 5.0;
        assert_eq!(
            lowered.prices.get("cpu").and_then(|price| price.get()),
            Some(0.0)
        );
        assert_eq!(second.baseline, baseline);
        assert_eq!(second.churn, 9.0);
        assert_eq!(second.previous, first.effort);
        assert_eq!(second.target, target);
        let issued = second.previous + (second.target - second.previous) / (1.0 + second.churn);
        assert_eq!(
            issued,
            second.previous + (second.target - second.previous) / 10.0
        );
        assert_eq!(second.effort, issued);
        assert!(second.effort < first.effort);
        assert!(second.effort > second.target);
        assert_ne!(second.effort, baseline);
        assert!(second.bound_by.is_empty());
        assert!(lowered.bound_by.is_empty());

        let mut fresh = Governor::new([Actuator::new("worker", "cpu", baseline, 0.0)]);
        let once = fresh.decide(
            &seen,
            &[Claim::named("later").future_saving(-4.0).on("worker")],
            &[],
        );
        let open = once
            .releases
            .iter()
            .find(|item| item.actuator == "worker")
            .expect("worker");
        assert_eq!(open.churn, 0.0);
        assert_eq!(open.previous, baseline);
        assert_eq!(open.target, target);
        assert_eq!(open.target, 1.0 + (1.0 * -4.0) / 5.0);
        assert_eq!(open.effort, open.target);
        assert!(open.effort < open.baseline);
        assert!(open.bound_by.is_empty());
    }

    #[test]
    fn a_pole_price_with_no_stock_keeps_the_raised_effort() {
        use super::Governor;
        use crate::world::{Actuator, Claim, Observation, Outcome};

        let baseline = 1.0;
        let saving = 4.0;
        let seen = [Observation::measured("cpu", 0.0)];
        let claims = [Claim::named("later").future_saving(saving).on("worker")];
        let mut governor = Governor::new([Actuator::new("worker", "cpu", baseline, 0.0)]);
        governor.report(Outcome::measured("worker", -0.5));
        let raised = governor.decide(&seen, &claims, &[]);
        let first = raised
            .releases
            .iter()
            .find(|item| item.actuator == "worker")
            .expect("worker");
        let seen_price = raised
            .prices
            .get("cpu")
            .and_then(|price| price.get())
            .expect("price");
        assert_eq!(seen_price, -0.5);
        let headroom = 1.0 / (1.0 + seen_price);
        assert_eq!(headroom, 2.0);
        let appetite = saving / (1.0 + saving.abs());
        assert_eq!(appetite, 4.0 / 5.0);
        // No stock, so the span is the baseline. Headroom 2 times appetite 4/5.
        let issued = baseline + baseline * appetite * headroom;
        assert_eq!(issued, 1.0 + (4.0 / 5.0) * 2.0);
        assert_eq!(first.baseline, baseline);
        assert_eq!(first.churn, 0.0);
        assert_eq!(first.previous, baseline);
        assert_eq!(first.target, issued);
        assert_eq!(first.effort, issued);
        assert!(first.effort > baseline);
        assert!(first.bound_by.is_empty());

        // Churn 9 would take one step toward the baseline if that were the
        // destination. One reading of -1 is the price: 1 + price is not
        // strictly positive. There is no stock, so the destination is the
        // previous effort and that step is zero.
        governor.actuators[0] = governor.actuators[0].clone().churn(9.0);
        governor.costs.clear();
        governor.report(Outcome::measured("worker", -1.0));
        let held = governor.decide(&seen, &claims, &[]);
        let second = held
            .releases
            .iter()
            .find(|item| item.actuator == "worker")
            .expect("worker");
        assert_eq!(
            held.prices.get("cpu").and_then(|price| price.get()),
            Some(-1.0)
        );
        assert_eq!(second.baseline, baseline);
        assert_eq!(second.churn, 9.0);
        assert_eq!(second.previous, issued);
        assert_eq!(second.target, issued);
        assert_ne!(second.target, baseline);
        let stepped = second.previous + (second.target - second.previous) / (1.0 + second.churn);
        assert_eq!(stepped, second.previous);
        assert_eq!(second.effort, stepped);
        assert_eq!(second.effort, issued);
        assert!(second.bound_by.is_empty());
        assert!(held.bound_by.is_empty());
    }

    #[test]
    fn an_absent_pressure_takes_one_step_toward_the_baseline() {
        use super::Governor;
        use crate::decide::ChangeHint;
        use crate::quantity::Quantity;
        use crate::world::{Actuator, Claim, Observation};

        let baseline = 1.0;
        let seen = [Observation::measured("cpu", 0.0)];
        let absent = [Observation::of("cpu", Quantity::absent())];
        let mut governor = Governor::new([Actuator::new("worker", "cpu", baseline, 0.0)]);
        let raised = governor.decide(
            &seen,
            &[Claim::named("later").future_saving(4.0).on("worker")],
            &[],
        );
        let first = raised
            .releases
            .iter()
            .find(|item| item.actuator == "worker")
            .expect("worker");
        assert_eq!(
            raised.prices.get("cpu").and_then(|price| price.get()),
            Some(0.0)
        );
        assert_eq!(first.baseline, baseline);
        assert_eq!(first.churn, 0.0);
        assert_eq!(first.previous, baseline);
        assert_eq!(first.effort, 1.0 + 4.0 / 5.0);
        assert!(first.effort > baseline);
        assert!(first.bound_by.is_empty());

        let mut home = governor.clone();
        let released = home.decide(
            &absent,
            &[Claim::named("later").future_saving(-4.0).on("worker")],
            &[],
        );
        let landed = released
            .releases
            .iter()
            .find(|item| item.actuator == "worker")
            .expect("worker");
        assert!(!released.prices.contains_key("cpu"));
        assert_eq!(landed.churn, 0.0);
        assert_eq!(landed.previous, first.effort);
        assert_eq!(landed.target, baseline);
        assert_ne!(landed.target, 1.0 + (1.0 * -4.0) / 5.0);
        assert_eq!(
            landed.effort,
            landed.previous + (landed.baseline - landed.previous) / (1.0 + landed.churn)
        );
        assert_eq!(landed.effort, baseline);
        assert_eq!(
            released.would_change_if,
            vec![ChangeHint::ObservePressure {
                resource: "cpu".to_owned(),
            }]
        );
        assert!(landed.bound_by.is_empty());

        governor.actuators[0] = governor.actuators[0].clone().churn(9.0);
        let lowered = governor.decide(
            &absent,
            &[Claim::named("later").future_saving(-4.0).on("worker")],
            &[],
        );
        let second = lowered
            .releases
            .iter()
            .find(|item| item.actuator == "worker")
            .expect("worker");
        let negative = 1.0 + (1.0 * -4.0) / 5.0;
        assert!(!lowered.prices.contains_key("cpu"));
        assert!(!lowered.pressure_center.contains_key("cpu"));
        assert_eq!(second.baseline, baseline);
        assert_eq!(second.churn, 9.0);
        assert_eq!(second.previous, first.effort);
        assert_eq!(second.target, baseline);
        assert_ne!(second.target, negative);
        let issued = second.previous + (second.baseline - second.previous) / (1.0 + second.churn);
        assert_eq!(
            issued,
            second.previous + (baseline - second.previous) / 10.0
        );
        assert_eq!(second.effort, issued);
        assert!(second.effort < first.effort);
        assert!(second.effort > baseline);
        assert_ne!(
            second.effort,
            second.previous + (negative - second.previous) / 10.0
        );
        assert!(second.bound_by.is_empty());
        assert!(lowered.bound_by.is_empty());
        assert_eq!(
            lowered.would_change_if,
            vec![ChangeHint::ObservePressure {
                resource: "cpu".to_owned(),
            }]
        );

        let followed = governor.decide(
            &seen,
            &[Claim::named("later").future_saving(-4.0).on("worker")],
            &[],
        );
        let third = followed
            .releases
            .iter()
            .find(|item| item.actuator == "worker")
            .expect("worker");
        assert_eq!(
            followed.prices.get("cpu").and_then(|price| price.get()),
            Some(0.0)
        );
        assert_eq!(third.baseline, baseline);
        assert_eq!(third.churn, 9.0);
        assert_eq!(third.previous, issued);
        assert_ne!(third.previous, baseline);
        assert_ne!(third.previous, first.effort);
        assert_eq!(third.target, negative);
        assert_eq!(third.target, 1.0 + (1.0 * -4.0) / 5.0);
        let stepped = third.previous + (third.target - third.previous) / (1.0 + third.churn);
        assert_eq!(stepped, issued + (negative - issued) / 10.0);
        assert_eq!(third.effort, stepped);
        assert!(third.bound_by.is_empty());
        assert!(followed.bound_by.is_empty());
    }

    #[test]
    fn a_counterfactual_absent_step_leaves_the_raised_effort() {
        use super::Governor;
        use crate::decide::ChangeHint;
        use crate::quantity::Quantity;
        use crate::world::{Actuator, Claim, Observation};

        let baseline = 1.0;
        let seen = [Observation::measured("cpu", 0.0)];
        let absent = [Observation::of("cpu", Quantity::absent())];
        let raise = [Claim::named("later").future_saving(4.0).on("worker")];
        let lower = [Claim::named("later").future_saving(-4.0).on("worker")];
        let mut governor = Governor::new([Actuator::new("worker", "cpu", baseline, 0.0)]);
        let raised = governor.decide(&seen, &raise, &[]);
        let first = raised
            .releases
            .iter()
            .find(|item| item.actuator == "worker")
            .expect("worker");
        let raised_effort = 1.0 + 4.0 / 5.0;
        assert_eq!(first.baseline, baseline);
        assert_eq!(first.churn, 0.0);
        assert_eq!(first.previous, baseline);
        assert_eq!(first.target, raised_effort);
        assert_eq!(first.effort, raised_effort);

        let pressure = governor.pressure.clone();
        let last_effort = governor.last_effort.clone();
        let costs = governor.costs.clone();
        let fidelity = governor.fidelity.clone();
        let asserted = governor.asserted.clone();
        let actuators = governor.actuators.clone();

        // Churn sits on the actuator for this preview. The call does not keep the step.
        governor.actuators[0] = governor.actuators[0].clone().churn(9.0);
        let churned = governor.actuators.clone();
        let mut twin = governor.clone();
        let preview = governor.counterfactual(&absent, &lower, &[]);
        let decided = twin.decide(&absent, &lower, &[]);
        assert_eq!(preview, decided);
        let released = preview
            .releases
            .iter()
            .find(|item| item.actuator == "worker")
            .expect("worker");
        let issued = raised_effort + (baseline - raised_effort) / (1.0 + released.churn);
        assert_eq!(issued, raised_effort + (1.0 - raised_effort) / 10.0);
        assert_eq!(released.previous, raised_effort);
        assert_eq!(released.churn, 9.0);
        assert_eq!(released.target, baseline);
        assert_eq!(released.effort, issued);
        assert!(!preview.prices.contains_key("cpu"));
        assert!(!preview.pressure_center.contains_key("cpu"));
        assert_eq!(
            preview.would_change_if,
            vec![ChangeHint::ObservePressure {
                resource: "cpu".to_owned(),
            }]
        );
        assert_eq!(governor.pressure, pressure);
        assert_eq!(governor.last_effort, last_effort);
        assert_eq!(governor.costs, costs);
        assert_eq!(governor.fidelity, fidelity);
        assert_eq!(governor.asserted, asserted);
        assert_eq!(governor.actuators, churned);
        assert_eq!(
            governor.last_effort.get("worker").copied(),
            Some(raised_effort)
        );
        assert_ne!(twin.last_effort, last_effort);
        assert_eq!(twin.last_effort.get("worker").copied(), Some(issued));
        assert_eq!(twin.pressure, pressure);

        governor.actuators = actuators;
        let again = governor.decide(&seen, &raise, &[]);
        let second = again
            .releases
            .iter()
            .find(|item| item.actuator == "worker")
            .expect("worker");
        assert_eq!(second.churn, 0.0);
        assert_eq!(second.previous, raised_effort);
        assert_ne!(second.previous, issued);
        assert_eq!(second.target, raised_effort);
        assert_eq!(second.effort, raised_effort);
        let from_q = issued + (raised_effort - issued) / 10.0;
        assert_ne!(second.effort, from_q);
        assert!(again.would_change_if.iter().all(|hint| {
            !matches!(hint, ChangeHint::ObservePressure { resource } if resource == "cpu")
        }));
        assert_eq!(
            again.prices.get("cpu").and_then(|price| price.get()),
            Some(0.0)
        );
        let mut plain = Governor::new([Actuator::new("worker", "cpu", baseline, 0.0)]);
        plain.decide(&seen, &raise, &[]);
        let repeated = plain.decide(&seen, &raise, &[]);
        assert_eq!(again, repeated);
        assert_eq!(governor.pressure, plain.pressure);
        assert_eq!(governor.last_effort, plain.last_effort);
        assert_eq!(
            governor.last_effort.get("worker").copied(),
            Some(raised_effort)
        );
    }

    #[test]
    fn a_log_of_absent_then_measured_zero_replays_the_same_efforts() {
        use super::Governor;
        use crate::decide::{ChangeHint, Decision, Release};
        use crate::log::Log;
        use crate::quantity::Quantity;
        use crate::world::{Actuator, Claim, Observation};

        fn worker(decision: &Decision) -> &Release {
            decision
                .releases
                .iter()
                .find(|item| item.actuator == "worker")
                .expect("worker")
        }

        let baseline = 1.0;
        let seen = [Observation::measured("cpu", 0.0)];
        let absent = [Observation::of("cpu", Quantity::absent())];
        let raise = [Claim::named("later").future_saving(4.0).on("worker")];
        let lower = [Claim::named("later").future_saving(-4.0).on("worker")];
        let actuator = Actuator::new("worker", "cpu", baseline, 0.0);

        // The log stores the three decides. Churn stays on the actuator, so
        // replay sets that same churn before the absent pressure.
        let mut log = Log::new();
        let mut live = Governor::new([actuator.clone()]);
        log.decide(&seen, &raise, &[]);
        let first = live.decide(&seen, &raise, &[]);
        let raised_effort = worker(&first).effort;
        assert_eq!(worker(&first).churn, 0.0);
        assert_eq!(raised_effort, 1.0 + 4.0 / 5.0);

        live.actuators[0] = live.actuators[0].clone().churn(9.0);
        log.decide(&absent, &lower, &[]);
        let second = live.decide(&absent, &lower, &[]);
        let released = worker(&second);
        let issued = raised_effort + (baseline - raised_effort) / (1.0 + released.churn);
        assert_eq!(issued, raised_effort + (1.0 - raised_effort) / 10.0);
        assert_eq!(released.target, baseline);
        assert_eq!(released.effort, issued);
        assert_eq!(
            second.would_change_if,
            vec![ChangeHint::ObservePressure {
                resource: "cpu".to_owned(),
            }]
        );
        let second_effort = released.effort;
        let second_target = released.target;

        log.decide(&seen, &lower, &[]);
        let third = live.decide(&seen, &lower, &[]);
        let followed = worker(&third);
        let target = 1.0 + (1.0 * -4.0) / 5.0;
        assert_eq!(followed.previous, issued);
        assert_eq!(followed.target, target);
        assert_eq!(followed.effort, issued + (target - issued) / 10.0);
        let third_effort = followed.effort;
        let third_target = followed.target;

        let text = log.encode();
        let lines: Vec<&str> = text.lines().collect();
        let measured_raise = "decide observations cpu=measured/0.0;claims later future_saving=measured/4.0 on=worker;caps";
        let absent_lower = "decide observations cpu=absent;claims later future_saving=measured/-4.0 on=worker;caps";
        let measured_lower = "decide observations cpu=measured/0.0;claims later future_saving=measured/-4.0 on=worker;caps";
        assert_eq!(lines, vec![measured_raise, absent_lower, measured_lower]);
        assert!(!absent_lower.contains("measured/0.0"));
        assert!(measured_lower.contains("measured/0.0"));
        assert!(!measured_lower.contains("cpu=absent"));
        let parsed = Log::parse(&text).expect("log");
        assert_eq!(parsed, log);
        assert_eq!(parsed.encode(), text);
        // An old measured/0.0 line is still a real zero, not a missing pressure.
        let old = Log::parse(&format!("{measured_raise}\n")).expect("old line");
        assert_eq!(old.encode(), format!("{measured_raise}\n"));

        let mut fresh = Governor::new([actuator]);
        let mut replayed = Vec::new();
        for (index, line) in lines.iter().enumerate() {
            if index == 1 {
                fresh.actuators[0] = fresh.actuators[0].clone().churn(9.0);
            }
            let step = Log::parse(&format!("{line}\n")).expect("line");
            replayed.extend(step.replay(&mut fresh));
        }
        let again = worker(&replayed[1]);
        let after = worker(&replayed[2]);
        assert_eq!(again.effort, second_effort);
        assert_eq!(again.target, second_target);
        assert_eq!(after.effort, third_effort);
        assert_eq!(after.target, third_target);
        assert_eq!(
            replayed[0].prices.get("cpu").and_then(|price| price.get()),
            Some(0.0)
        );
        assert!(!replayed[1].prices.contains_key("cpu"));
        assert_eq!(
            replayed[2].prices.get("cpu").and_then(|price| price.get()),
            Some(0.0)
        );
        assert_eq!(replayed, vec![first, second, third]);
    }
}
