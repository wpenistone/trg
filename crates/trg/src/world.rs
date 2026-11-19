use std::collections::BTreeMap;

use crate::belief::Belief;
use crate::quantity::Quantity;

/// Activation threshold and marginal contention slope for parallel scaling.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Overhead {
    /// Competing pull required to amortize activation above baseline.
    pub wake: f64,
    /// Marginal price added to positive expansion headroom.
    pub slope: f64,
}

/// Costs of keeping effort resident between decides.
/// `fill` prices growth, `hold` prices resident units, `destroy` slows drops.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Store {
    /// Added to the price when appetite is positive.
    pub fill: f64,
    /// Times previous effort, added to an existing resource price.
    pub hold: f64,
    /// Added to churn when target is below previous effort.
    pub destroy: f64,
}

/// A continuous spend of one resource.
#[derive(Clone, Debug, PartialEq)]
pub struct Actuator {
    /// Name of this actuator.
    pub id: String,
    /// Resource this actuator spends.
    pub spends: String,
    /// Resistance to moving away from previous effort.
    pub churn: f64,
    /// Destination when this resource's pressure was not observed.
    pub baseline: f64,
    /// Secondary resources loaded, seeded with prior coefficients.
    pub couplings: BTreeMap<String, f64>,
    weights: BTreeMap<String, Belief>,
    /// Resident costs; absent means flow.
    pub store: Option<Store>,
    /// Activation wake threshold and marginal contention slope.
    pub overhead: Option<Overhead>,
    /// Minimum viable effort quantum; sub-quantum stock shares shed to zero.
    pub quantum: f64,
    /// Price sensitivity of baseline effort (`0.0` keeps baseline rigid).
    pub elasticity: f64,
}

impl Actuator {
    /// Create an actuator named `id` spending `spends`.
    pub fn new(
        id: impl Into<String>,
        spends: impl Into<String>,
        baseline: f64,
        churn: f64,
    ) -> Self {
        Self {
            id: id.into(),
            spends: spends.into(),
            // Non-finite and negative inputs are ignored; initial fallback is zero.
            baseline: stored_level(0.0, baseline),
            churn: stored_level(0.0, churn),
            couplings: BTreeMap::new(),
            weights: BTreeMap::new(),
            store: None,
            overhead: None,
            quantum: 0.0,
            elasticity: 0.0,
        }
    }

    /// Store minimum viable effort quantum, ignoring negative or non-finite inputs.
    pub fn quantum(mut self, quantum: f64) -> Self {
        self.quantum = stored_level(self.quantum, quantum);
        self
    }

    /// Store baseline price elasticity, ignoring negative or non-finite inputs.
    pub fn elastic(mut self, elasticity: f64) -> Self {
        self.elasticity = stored_level(self.elasticity, elasticity);
        self
    }

    /// Characteristic dimensionless braking horizon `1 + churn + destroy` in decision ticks.
    pub fn braking_ticks(&self) -> f64 {
        let destroy = self.store.map_or(0.0, |s| s.destroy.max(0.0));
        1.0 + self.churn.max(0.0) + destroy
    }

    /// Store fill, hold, and destroy costs; negative or non-finite values are ignored.
    pub fn stores(mut self, fill: f64, hold: f64, destroy: f64) -> Self {
        if [fill, hold, destroy]
            .iter()
            .all(|value| value.is_finite() && *value >= 0.0)
        {
            self.store = Some(Store {
                fill,
                hold,
                destroy,
            });
        }
        self
    }

    /// Store wake threshold and marginal contention slope; invalid inputs are ignored.
    pub fn overhead(mut self, wake: f64, slope: f64) -> Self {
        if wake.is_finite() && wake >= 0.0 && slope.is_finite() && slope >= 0.0 {
            self.overhead = Some(Overhead { wake, slope });
        }
        self
    }

    /// Store baseline effort, ignoring negative or non-finite inputs.
    pub fn baseline(mut self, baseline: f64) -> Self {
        self.baseline = stored_level(self.baseline, baseline);
        self
    }

    /// Store churn resistance, ignoring negative or non-finite inputs.
    pub fn churn(mut self, churn: f64) -> Self {
        self.churn = stored_level(self.churn, churn);
        self
    }

    /// Load `resource` by `coefficient` times effort, seeding its coupling belief.
    pub fn couples(mut self, resource: impl Into<String>, coefficient: f64) -> Self {
        if coefficient.is_finite() {
            let resource = resource.into();
            let mut belief = Belief::default();
            belief.fold(coefficient, None);
            self.weights.insert(resource.clone(), belief);
            self.couplings.insert(resource, coefficient);
        }
        self
    }

    pub(crate) fn coupling_centers(&self) -> impl Iterator<Item = (&str, f64)> + '_ {
        self.weights
            .iter()
            .map(|(resource, belief)| (resource.as_str(), belief.center))
    }

    pub(crate) fn coupling_center(&self, resource: &str) -> Option<f64> {
        self.weights.get(resource).map(|belief| belief.center)
    }

    pub(crate) fn revise_coupling(
        &mut self,
        resource: &str,
        reading: f64,
        weight: Option<f64>,
    ) -> bool {
        if !self.couplings.contains_key(resource) {
            return false;
        }
        let Some(belief) = self.weights.get_mut(resource) else {
            return false;
        };
        belief.fold(reading, weight);
        true
    }

    pub(crate) fn decay_couplings(&mut self, retention: f64) {
        if !retention.is_finite() || !(0.0..=1.0).contains(&retention) {
            return;
        }
        for (resource, belief) in &mut self.weights {
            if retention == 0.0 {
                if let Some(&seed) = self.couplings.get(resource) {
                    *belief = Belief::default();
                    belief.fold(seed, None);
                }
            } else {
                belief.decay(retention);
            }
        }
    }
}

/// How a claim's net pull is charged onto the actuators it lists.
///
/// [`Join::Any`] charges every actuator the full pull. [`Join::All`] shares
/// it. The join does not change the claim's questions.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Join {
    /// Charges every listed actuator the full pull.
    ///
    /// This does not split the pull across them.
    #[default]
    Any,
    /// Shares the pull equally across the listed actuators.
    ///
    /// Each is charged the pull divided by the number listed. When one
    /// actuator is listed, that share is the whole pull.
    All,
}

/// Pending work, kept as separate questions rather than one score.
///
/// Each question is a [`Quantity`]. Absent is not zero: a question left
/// absent is omitted, and it is not answered with zero. [`Claim::after`]
/// names other claims. It is not a question and it is not
/// [`Claim::dependency`].
#[derive(Clone, Debug, PartialEq)]
pub struct Claim {
    /// Caller-chosen name. It is not a rank or a weight.
    pub id: String,
    /// How visible the work is. Absent is not zero visibility.
    pub visibility: Quantity,
    /// How soon the work is due.
    ///
    /// A present positive deadline floors effort on the named actuators. It is
    /// not competing pull. Absent is not a deadline of zero, and a measured
    /// zero adds no floor.
    pub deadline: Quantity,
    /// How badly the work goes stale. Absent does not mean the work is fresh.
    pub freshness_risk: Quantity,
    /// Later work this would avoid. Absent is not a saving of zero.
    pub future_saving: Quantity,
    /// How widely that saving applies. Absent does not scale the saving.
    pub breadth: Quantity,
    /// How costly the work is to do. Absent does not scale the pull.
    pub cost: Quantity,
    /// How reusable the result is. Absent does not scale the saving.
    pub reusability: Quantity,
    /// How readily the work can be dropped. Absent leaves freshness unchanged.
    pub cancelability: Quantity,
    /// How much other work this blocks. Absent is not a block of zero.
    pub dependency: Quantity,
    /// Actuators this claim charges. An empty list charges none of them.
    pub actuators: Vec<String>,
    /// How the pull is charged. [`Join::Any`] is the default.
    pub join: Join,
    /// Claims whose issuance scales this competing pull.
    ///
    /// Empty means the pull is not scaled. A name is not a weight and it is
    /// not [`Claim::dependency`].
    pub after: Vec<String>,
    /// Target latency SLO budget in nanoseconds for tail-risk / CVaR chance constraints.
    pub slo_budget_ns: Quantity,
}

impl Claim {
    /// A claim with every question absent, no actuators, and [`Join::Any`].
    ///
    /// The id is a name. It is not a weight. Absent questions are not zeros.
    pub fn named(id: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            visibility: Quantity::absent(),
            deadline: Quantity::absent(),
            freshness_risk: Quantity::absent(),
            future_saving: Quantity::absent(),
            breadth: Quantity::absent(),
            cost: Quantity::absent(),
            reusability: Quantity::absent(),
            cancelability: Quantity::absent(),
            dependency: Quantity::absent(),
            actuators: Vec::new(),
            join: Join::Any,
            after: Vec::new(),
            slo_budget_ns: Quantity::absent(),
        }
    }

    /// Charge this actuator.
    ///
    /// Listing an actuator names who is charged. Repeating an id does not
    /// charge that actuator twice.
    pub fn on(mut self, actuator: impl Into<String>) -> Self {
        let id = actuator.into();
        if !self.actuators.contains(&id) {
            self.actuators.push(id);
        }
        self
    }

    /// How the net pull is charged onto the listed actuators.
    ///
    /// [`Join::Any`] charges every actuator the full pull. [`Join::All`]
    /// shares it. This does not change the claim's questions.
    pub fn join(mut self, join: Join) -> Self {
        self.join = join;
        self
    }

    /// Store visibility, replacing any previous value.
    ///
    /// Absent is not zero visibility.
    pub fn visibility(mut self, value: impl Into<Quantity>) -> Self {
        self.visibility = value.into();
        self
    }

    /// Store how soon the work is due, replacing any previous value.
    ///
    /// A present positive deadline floors effort. Appetite is
    /// `lateness / (1 + lateness)`. Absent is not a deadline of zero.
    pub fn deadline(mut self, value: impl Into<Quantity>) -> Self {
        self.deadline = value.into();
        self
    }

    /// [`Claim::deadline`] fed by a measured lateness, not a rank weight.
    pub fn late(self, value: impl Into<Quantity>) -> Self {
        self.deadline(value)
    }

    /// Store how badly the work goes stale, replacing any previous value.
    ///
    /// Absent does not mean the work is fresh.
    pub fn freshness_risk(mut self, value: impl Into<Quantity>) -> Self {
        self.freshness_risk = value.into();
        self
    }

    /// Store later work this would avoid, replacing any previous value.
    ///
    /// Absent is not a saving of zero.
    pub fn future_saving(mut self, value: impl Into<Quantity>) -> Self {
        self.future_saving = value.into();
        self
    }

    /// Store how widely the saving applies, replacing any previous value.
    ///
    /// Absent does not scale the saving.
    pub fn breadth(mut self, value: impl Into<Quantity>) -> Self {
        self.breadth = value.into();
        self
    }

    /// Store how costly the work is to do, replacing any previous value.
    ///
    /// Absent does not scale the pull.
    pub fn cost(mut self, value: impl Into<Quantity>) -> Self {
        self.cost = value.into();
        self
    }

    /// Store how reusable the result is, replacing any previous value.
    ///
    /// Absent does not scale the saving.
    pub fn reusability(mut self, value: impl Into<Quantity>) -> Self {
        self.reusability = value.into();
        self
    }

    /// Store how readily the work can be dropped, replacing any previous value.
    ///
    /// Absent leaves freshness unchanged.
    pub fn cancelability(mut self, value: impl Into<Quantity>) -> Self {
        self.cancelability = value.into();
        self
    }

    /// Store how much other work this blocks, replacing any previous value.
    ///
    /// Absent is not a block of zero. This number still adds into competing
    /// pull. It does not name another claim.
    pub fn dependency(mut self, value: impl Into<Quantity>) -> Self {
        self.dependency = value.into();
        self
    }

    /// Scale this claim's competing pull by how fully `claim` was issued.
    ///
    /// Repeatable. The deadline floor is not scaled. A name that is not in
    /// this decide, or whose asked effort is absent or zero, is skipped.
    /// Skipping is not a factor of zero. No link leaves the pull as it is.
    /// Repeating a name does not count that claim twice.
    pub fn after(mut self, claim: impl Into<String>) -> Self {
        let id = claim.into();
        if !self.after.contains(&id) {
            self.after.push(id);
        }
        self
    }

    /// Attach a target latency SLO budget in nanoseconds (`> 0.0`).
    pub fn slo(mut self, budget_ns: f64) -> Self {
        self.slo_budget_ns = if budget_ns.is_finite() && budget_ns > 0.0 {
            Quantity::measured(budget_ns)
        } else {
            Quantity::absent()
        };
        self
    }
}

/// A host reading of how scarce a resource is right now.
///
/// Pressure is scarcity. It is not a price. Absent pressure is not zero.
#[derive(Clone, Debug, PartialEq)]
pub struct Observation {
    /// Resource the host read. It does not name an actuator.
    pub resource: String,
    /// How scarce that resource is.
    ///
    /// Absent is not zero scarcity. The reading is not a price.
    pub pressure: Quantity,
    /// Shared stock. The last finite non-negative value on this resource is used.
    /// Absent is not a stock of zero, and a cap is not a capacity. Zero is an
    /// empty stock. A negative capacity is not a stock. A rejected call leaves
    /// a stored stock in place.
    pub capacity: Option<f64>,
    /// Weight of this pressure reading. Absent is a weight of one.
    ///
    /// A non-finite or negative weight is not a reading. It does not replace a
    /// weight already stored, including zero. Zero accepts the reading and
    /// does not move the belief.
    pub weight: Option<f64>,
    /// Kingman queueing burstiness index `B = (Cv_a^2 + Cv_s^2) / 2` (absent defaults to `1.0`).
    pub burstiness: Option<f64>,
}

impl Observation {
    /// A reading of `resource` at `pressure`.
    ///
    /// Provenance is kept. Absent pressure is not turned into zero.
    pub fn of(resource: impl Into<String>, pressure: Quantity) -> Self {
        Self {
            resource: resource.into(),
            pressure,
            capacity: None,
            weight: None,
            burstiness: None,
        }
    }

    /// Store the shared stock, replacing a stored capacity.
    ///
    /// A non-finite or negative stock is not stored. A stock already stored
    /// stays, including zero. When nothing was stored, a rejected stock stays
    /// absent, and absent is not zero.
    pub fn capacity(mut self, capacity: f64) -> Self {
        if capacity.is_finite() && capacity >= 0.0 {
            self.capacity = Some(capacity);
        }
        self
    }

    /// Attach observed Kingman queueing burstiness `B = (Cv_a^2 + Cv_s^2) / 2` (scales M/G/1 Pigouvian toll).
    pub fn burstiness(mut self, burstiness: f64) -> Self {
        if burstiness.is_finite() && burstiness > 0.0 {
            self.burstiness = Some(burstiness);
        }
        self
    }

    /// Weight this pressure reading. Absent is one.
    ///
    /// A weight of one is stored as absent, so the record matches a reading
    /// that never set a weight. A non-finite or negative weight does not
    /// replace a weight already stored, including zero. When nothing valid
    /// was stored, the rejected weight stays set so the reading can be
    /// ignored. It is not turned into zero.
    pub fn weight(mut self, weight: f64) -> Self {
        self.weight = stored_weight(self.weight, weight);
        self
    }

    /// A measured pressure for `resource`.
    ///
    /// Non-finite input is absent, and absent is not zero. The reading is not a price.
    pub fn measured(resource: impl Into<String>, pressure: f64) -> Self {
        Self::of(resource, Quantity::measured(pressure))
    }
}

/// Lateness of the thing a person is in. It is not a resource price.
///
/// Absent debt is not zero and cuts nothing. A measured zero is on time.
#[derive(Clone, Debug, PartialEq)]
pub struct Focus {
    /// Our actuator the person is in. Absent scales every actuator.
    pub actuator: Option<String>,
    /// Positive debt scales every other actuator by `1 / (1 + debt)` and floors this one.
    ///
    /// A negative debt is not a reading.
    pub debt: Quantity,
}

impl Focus {
    /// Debt of something this governor does not run.
    ///
    /// Every actuator is outside that focus.
    pub fn outside(debt: impl Into<Quantity>) -> Self {
        Self {
            actuator: None,
            debt: debt.into(),
        }
    }

    /// Debt of `actuator` when that spend is ours.
    pub fn on(actuator: impl Into<String>, debt: impl Into<Quantity>) -> Self {
        Self {
            actuator: Some(actuator.into()),
            debt: debt.into(),
        }
    }
}

/// A hard ceiling on one actuator.
///
/// A cap refuses effort above `max_effort`. A cap is not a price.
#[derive(Clone, Debug, PartialEq)]
pub struct Cap {
    /// Name of this ceiling, reported when it binds. It is not a price.
    pub id: String,
    /// Actuator the ceiling limits. It does not name the resource spent.
    pub actuator: String,
    /// Most effort this ceiling allows.
    ///
    /// The ceiling is a bound. It is not a price and it is not a target.
    pub max_effort: f64,
}

impl Cap {
    /// A ceiling named `id` on `actuator`.
    ///
    /// `max_effort` is the most effort allowed (`>= 0.0`). Negative or non-finite values clamp to `0.0`.
    pub fn new(id: impl Into<String>, actuator: impl Into<String>, max_effort: f64) -> Self {
        Self {
            id: id.into(),
            actuator: actuator.into(),
            max_effort: stored_level(0.0, max_effort),
        }
    }
}

/// A unit cost named by the actuator that spent the resource.
///
/// Only a measured finite cost is a sample. Derived and absent costs are
/// not samples, and the outcome itself is not a price.
#[derive(Clone, Debug, PartialEq)]
pub struct Outcome {
    /// Actuator that spent the resource. It does not name the resource.
    pub actuator: String,
    /// Unit cost carried with its provenance.
    ///
    /// A measured finite cost can be remembered. Derived and absent costs
    /// are not samples, and absent is not zero.
    pub unit_cost: Quantity,
    /// Weight of this unit-cost reading. Absent is a weight of one.
    ///
    /// A non-finite or negative weight is not a reading. It does not replace a
    /// weight already stored, including zero. Zero accepts the reading and
    /// does not move the belief.
    pub weight: Option<f64>,
}

impl Outcome {
    /// A measured unit cost for `actuator`.
    ///
    /// Non-finite input is absent, and absent is not zero. The price is
    /// unchanged until [`crate::Governor::report`].
    pub fn measured(actuator: impl Into<String>, unit_cost: f64) -> Self {
        Self {
            actuator: actuator.into(),
            unit_cost: Quantity::measured(unit_cost),
            weight: None,
        }
    }

    /// Weight this unit-cost reading. Absent is one.
    ///
    /// A weight of one is stored as absent. A non-finite or negative weight
    /// does not replace a weight already stored, including zero. When nothing
    /// valid was stored, the rejected weight stays set so the reading can be
    /// ignored. It is not turned into zero.
    pub fn weight(mut self, weight: f64) -> Self {
        self.weight = stored_weight(self.weight, weight);
        self
    }
}

fn stored_level(stored: f64, value: f64) -> f64 {
    if value.is_finite() && value >= 0.0 {
        value
    } else {
        stored
    }
}

fn stored_weight(stored: Option<f64>, weight: f64) -> Option<f64> {
    if weight == 1.0 {
        return None;
    }
    if (!weight.is_finite() || weight < 0.0)
        && stored.is_some_and(|kept| kept.is_finite() && kept >= 0.0)
    {
        return stored;
    }
    Some(weight)
}

#[cfg(test)]
mod tests {
    use super::Actuator;

    #[test]
    fn the_builder_coefficient_is_the_first_coupling_reading() {
        let coefficient = 0.5;
        let reading = 1.0;
        let mut actuator = Actuator::new("burn", "cpu", 4.0, 0.0).couples("power", coefficient);
        let belief = actuator.weights.get("power").expect("seeded");
        assert_eq!(belief.center, coefficient);
        assert_eq!(belief.mass, 1.0);
        assert_eq!(belief.residual, 0.0);
        assert!(belief.spread.is_none());

        assert!(actuator.revise_coupling("power", reading, None));
        let belief = actuator.weights.get("power").expect("seeded");
        assert_eq!(belief.center, coefficient.midpoint(reading));
        assert_eq!(belief.mass, 2.0);
        let deviation = (reading - coefficient).abs();
        assert_eq!(belief.spread, Some(deviation / 2.0));
        assert_eq!(belief.residual, reading - belief.center);

        assert!(actuator.revise_coupling("power", reading, None));
        let belief = actuator.weights.get("power").expect("seeded");
        assert!(belief.center > coefficient.midpoint(reading));
        assert!(belief.center < reading);

        assert!(!actuator.revise_coupling("disk", reading, None));
        assert!(!actuator.weights.contains_key("disk"));
        assert!(!actuator.couplings.contains_key("disk"));

        let replaced = actuator.couples("power", 0.25);
        let belief = replaced.weights.get("power").expect("reseeded");
        assert_eq!(belief.center, 0.25);
        assert_eq!(belief.mass, 1.0);
        assert_eq!(belief.residual, 0.0);
        assert!(belief.spread.is_none());
    }
}
