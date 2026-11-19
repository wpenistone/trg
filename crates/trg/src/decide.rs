use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use crate::belief::MAD_TO_SIGMA;
use crate::budget::Resource;
use crate::physics::{MAX_SCARCITY_PRESSURE, min_stable_churn, pigouvian_with_spread};
use crate::quantity::Quantity;
use crate::value::{self, Contribution, Dimension};
use crate::world::{Actuator, Cap, Claim, Focus, Join, Observation};

/// The release arithmetic for one actuator on this decide.
#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    /// Actuator this line explains.
    pub actuator: String,
    /// Effort used when nothing is pulling and no stock cuts it.
    pub baseline: f64,
    /// Resistance to leaving `previous` (including adaptive Nyquist damping when active).
    pub churn: f64,
    /// Effort remembered from the previous decide. The baseline fills a gap.
    pub previous: f64,
    /// Effort this decide moves toward, before a stock cut.
    pub target: f64,
    /// Effort this decide kept, after KKT stock, cap, and focus constraints.
    pub effort: f64,
    /// Constraints that cut this actuator, each once. Empty cut nothing.
    pub bound_by: Vec<String>,
    /// Shared price of the spent resource, after holding. Absent is not zero.
    pub price: Option<f64>,
    /// Appetite of the pull destination. A floor that replaced it is not this.
    pub appetite: Option<f64>,
    /// Span that price and fill did not buy. Absent means no priced pull.
    pub unbought: Option<f64>,
}

/// Load one coupling adds. `product` is this actuator's effort times `coefficient`.
#[derive(Clone, Debug, PartialEq)]
pub struct Coupling {
    /// Actuator that induces the load.
    pub actuator: String,
    /// Resource that receives the load.
    pub resource: String,
    /// Coupling center used for this decide.
    pub coefficient: f64,
    /// `effort` times `coefficient`.
    pub product: f64,
}

/// Effort held down by a named constraint.
#[derive(Clone, Debug, PartialEq)]
pub struct Refusal {
    /// Actuator that was held down.
    pub actuator: String,
    /// Constraint that refused the asked effort.
    pub constraint: String,
    /// Effort asked before the refusal.
    pub effort: f64,
}

/// A fact that would move this decision.
#[derive(Clone, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum ChangeHint {
    /// This resource had no pressure center, so the pull's destination stayed the baseline.
    ObservePressure {
        /// Resource with no pressure center.
        resource: String,
    },
    /// This constraint held effort down.
    Relax {
        /// Constraint whose refusal is holding effort.
        constraint: String,
    },
}

/// Effort, the prices behind it, and what held effort down.
#[derive(Clone, Debug, PartialEq)]
pub struct Decision {
    /// Proposed effort for each actuator.
    pub efforts: Vec<(String, f64)>,
    /// Derived price of each resource that had a reading.
    pub prices: BTreeMap<String, Quantity>,
    /// Continuous, monotone dual KKT Lagrange shadow prices (`lambda_r > 0`) on binding stocks.
    pub shadow_prices: BTreeMap<String, f64>,
    /// Pressure center the price used.
    pub pressure_center: BTreeMap<String, f64>,
    /// Spread of that pressure once two readings exist.
    pub pressure_spread: BTreeMap<String, f64>,
    /// Unit-cost center the price used.
    pub cost_center: BTreeMap<String, f64>,
    /// Spread of that unit cost once two readings exist.
    pub cost_spread: BTreeMap<String, f64>,
    /// Named parts of each claim's pull.
    pub contributions: Vec<Contribution>,
    /// Constraints that held effort down, each once.
    pub bound_by: Vec<String>,
    /// Each time effort was held down, with the amount that was asked.
    pub refused: Vec<Refusal>,
    /// Facts that would move this decision.
    pub would_change_if: Vec<ChangeHint>,
    /// Factor applied to positive demand on each resource.
    pub scales: BTreeMap<String, f64>,
    /// Load induced on resources by actuator couplings.
    pub induced: BTreeMap<String, f64>,
    /// Fidelity of each claim that has an accepted settlement.
    pub fidelity: BTreeMap<String, f64>,
    /// Breadth that scaled a claim's trusted saving.
    pub breadth: BTreeMap<String, f64>,
    /// Reusability that scaled a claim's trusted saving.
    pub reusability: BTreeMap<String, f64>,
    /// Cancelability that discounted a claim's freshness.
    pub cancelability: BTreeMap<String, f64>,
    /// Raw cost copied from the claim.
    pub cost: BTreeMap<String, f64>,
    /// Product of named claims' issuance that scaled this claim's competing pull.
    pub links: BTreeMap<String, f64>,
    /// Release arithmetic for each actuator, in actuator order.
    pub releases: Vec<Release>,
    /// Each coupling that induced a load.
    pub couplings: Vec<Coupling>,
    /// Lateness that moved this decision, when a present positive debt applied.
    pub focus_debt: Option<f64>,
}

pub(crate) struct Inputs<'a> {
    pub actuators: &'a [Actuator],
    pub observations: &'a [Observation],
    pub claims: &'a [Claim],
    pub caps: &'a [Cap],
    pub beliefs: &'a BTreeMap<String, Quantity>,
    pub pressure_spread: &'a BTreeMap<String, f64>,
    pub cost_spread: &'a BTreeMap<String, f64>,
    pub last_effort: &'a BTreeMap<String, f64>,
    pub fidelity: &'a BTreeMap<String, f64>,
    pub focus: Option<&'a Focus>,
    pub dt_scale: Option<f64>,
}

pub(crate) fn decide(inputs: Inputs<'_>) -> Decision {
    let mut claims: Vec<&Claim> = inputs.claims.iter().collect();
    claims.sort_by(|left, right| left.id.cmp(&right.id));

    let mut contributions = Vec::new();
    let mut pull: BTreeMap<String, f64> = BTreeMap::new();
    let mut fidelity = BTreeMap::new();
    let mut breadth = BTreeMap::new();
    let mut reusability = BTreeMap::new();
    let mut cancelability = BTreeMap::new();
    let mut cost = BTreeMap::new();
    for claim in &claims {
        let center = inputs.fidelity.get(&claim.id).copied();
        if let Some(center) = center {
            fidelity.insert(claim.id.clone(), center);
        }
        if let Some(factor) = value::recorded_factor(claim.future_saving.get(), claim.breadth.get())
        {
            breadth.insert(claim.id.clone(), factor);
        }
        if let Some(factor) =
            value::recorded_factor(claim.future_saving.get(), claim.reusability.get())
        {
            reusability.insert(claim.id.clone(), factor);
        }
        if let Some(factor) =
            value::recorded_factor(claim.freshness_risk.get(), claim.cancelability.get())
        {
            cancelability.insert(claim.id.clone(), factor);
        }
        if let Some(value) = claim.cost.get() {
            cost.insert(claim.id.clone(), value);
        }
        apply_claim(claim, &mut pull, &mut contributions, center);
    }
    contributions.sort_by(|left, right| {
        left.claim
            .cmp(&right.claim)
            .then(left.dimension.cmp(&right.dimension))
            .then(left.actuator.cmp(&right.actuator))
    });

    let mut prices = BTreeMap::new();
    let mut pressure_center = BTreeMap::new();
    let mut pressure_spread = BTreeMap::new();
    for observation in inputs.observations {
        let Some(pressure) = observation.pressure.get() else {
            continue;
        };
        let learned = inputs
            .beliefs
            .get(&observation.resource)
            .and_then(|quantity| quantity.get())
            .unwrap_or(0.0);
        let pressure = pressure.max(0.0);
        pressure_center.insert(observation.resource.clone(), pressure);
        let p_spread = inputs
            .pressure_spread
            .get(&observation.resource)
            .copied()
            .unwrap_or(0.0)
            .max(0.0);
        if let Some(&spread) = inputs.pressure_spread.get(&observation.resource) {
            pressure_spread.insert(observation.resource.clone(), spread);
        }
        let p_sigma = p_spread * MAD_TO_SIGMA;
        let c_sigma = inputs
            .cost_spread
            .get(&observation.resource)
            .copied()
            .unwrap_or(0.0)
            .max(0.0)
            * MAD_TO_SIGMA;

        // Queueing resources use Jensen-propagated M/G/1 pricing; power uses linear headroom pricing.
        let base_price = if Resource::is_queueing(&observation.resource) {
            let burst = observation.burstiness.unwrap_or(1.0);
            pigouvian_with_spread(pressure, p_sigma, burst)
        } else {
            pressure + p_sigma
        };
        let price = base_price + learned + c_sigma;
        prices.insert(observation.resource.clone(), Quantity::derived(price));
    }
    add_holding(
        &mut prices,
        inputs.actuators,
        inputs.last_effort,
        inputs.observations,
    );

    let mut cost_center = BTreeMap::new();
    let mut cost_spread = BTreeMap::new();
    for (resource, quantity) in inputs.beliefs {
        let Some(center) = quantity.get() else {
            continue;
        };
        cost_center.insert(resource.clone(), center);
        if let Some(spread) = inputs.cost_spread.get(resource) {
            cost_spread.insert(resource.clone(), *spread);
        }
    }

    let mut ordered: Vec<&Actuator> = inputs.actuators.iter().collect();
    ordered.sort_by(|left, right| left.id.cmp(&right.id));
    let floors = deadline_floors(&claims, &ordered, inputs.observations);
    let posted = Posted {
        prices,
        pressure_center,
        pressure_spread,
        cost_center,
        cost_spread,
    };

    let mut decision = issue(
        &inputs,
        &ordered,
        &floors,
        &pull,
        &posted,
        &contributions,
        &fidelity,
    );
    // Damped fixed-point iteration for `Claim::after` links across shared stocks.
    let mut links = BTreeMap::new();
    if claims.iter().any(|claim| !claim.after.is_empty()) {
        let base = pull;
        let max_passes = claims.len().saturating_mul(4).max(64);
        let mut prev_factors: BTreeMap<String, f64> = BTreeMap::new();
        for pass in 0..max_passes {
            let raw_factors = link_factors(&claims, &decision);
            let factors = if pass >= 2 {
                damp_factors(&prev_factors, &raw_factors)
            } else {
                raw_factors
            };
            let adjusted = pull_with_links(&base, &claims, &factors, inputs.fidelity);
            let next = issue(
                &inputs,
                &ordered,
                &floors,
                &adjusted,
                &posted,
                &contributions,
                &fidelity,
            );
            let converged = efforts_close(&decision, &next, 1e-9);
            links = scaling_products(&claims, &factors, inputs.fidelity);
            prev_factors = factors;
            decision = next;
            if converged {
                break;
            }
        }
    }
    decision.breadth = breadth;
    decision.reusability = reusability;
    decision.cancelability = cancelability;
    decision.cost = cost;
    decision.links = links;
    decision
}

struct Posted {
    prices: BTreeMap<String, Quantity>,
    pressure_center: BTreeMap<String, f64>,
    pressure_spread: BTreeMap<String, f64>,
    cost_center: BTreeMap<String, f64>,
    cost_spread: BTreeMap<String, f64>,
}

fn issue(
    inputs: &Inputs<'_>,
    ordered: &[&Actuator],
    floors: &BTreeMap<String, f64>,
    pull: &BTreeMap<String, f64>,
    posted: &Posted,
    contributions: &[Contribution],
    fidelity: &BTreeMap<String, f64>,
) -> Decision {
    let Posted {
        prices,
        pressure_center,
        pressure_spread,
        cost_center,
        cost_spread,
    } = posted;
    let mut efforts = Vec::new();
    let mut targets = BTreeMap::new();
    let mut effective_churns = BTreeMap::new();
    let mut protected = BTreeMap::new();
    let mut refused = Vec::new();
    let mut bound_by = Vec::new();
    let mut bindings: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    let mut hints = Vec::new();
    let mut unpriced = BTreeSet::new();
    let mut margins: BTreeMap<String, Margin> = BTreeMap::new();
    let mut clamped_zero = BTreeSet::new();
    let mut focus_held: Option<f64> = None;

    for actuator in ordered {
        let value = pull.get(&actuator.id).copied().unwrap_or(0.0);
        let effective_value = match actuator.overhead {
            Some(overhead) if value > 0.0 && overhead.wake > 0.0 => {
                if value <= overhead.wake {
                    0.0
                } else {
                    value - overhead.wake
                }
            }
            _ => value,
        };
        let price = effective_price(actuator, prices, inputs.observations);
        let previous = inputs
            .last_effort
            .get(&actuator.id)
            .copied()
            .unwrap_or(actuator.baseline);
        let eff_baseline = match price {
            Some(p) if actuator.elasticity > 0.0 && p.is_finite() && p > 0.0 => {
                let denom = 1.0 + p * actuator.elasticity;
                if denom.is_finite() && denom > 0.0 {
                    actuator.baseline / denom
                } else {
                    0.0
                }
            }
            None if actuator.elasticity > 0.0
                && pressure_center
                    .get(&actuator.spends)
                    .is_some_and(|&p| p > 0.0 && !(p * p).is_finite()) =>
            {
                0.0
            }
            _ => actuator.baseline,
        };
        let stock = spent_stock(inputs.observations, &actuator.spends);
        let mut appetite_used = None;
        let mut unbought = None;
        let target = match price {
            Some(_price) if value != 0.0 && effective_value == 0.0 => {
                let raw_appetite = pull_appetite_limit(inputs.claims, &actuator.id, fidelity)
                    .unwrap_or_else(|| value / (1.0 + value.abs()));
                appetite_used = Some(0.0);
                let held_back = open_span(eff_baseline, raw_appetite, stock) * raw_appetite;
                if held_back.is_finite() {
                    unbought = Some(held_back);
                }
                eff_baseline
            }
            Some(price) if effective_value != 0.0 => {
                let appetite = pull_appetite_limit(inputs.claims, &actuator.id, fidelity)
                    .unwrap_or_else(|| effective_value / (1.0 + effective_value.abs()));
                appetite_used = Some(appetite);
                let open = 1.0 + price + growth_toll(actuator, appetite);
                if price.is_finite() && open.partial_cmp(&0.0) != Some(Ordering::Greater) {
                    if appetite > 0.0 {
                        match stock {
                            Some(top) if top - eff_baseline > 0.0 => top,
                            Some(_) => eff_baseline,
                            None => previous,
                        }
                    } else {
                        previous
                    }
                } else {
                    let headroom = 1.0 / open;
                    let headroom = if headroom.is_finite() && headroom > 0.0 {
                        headroom
                    } else {
                        0.0
                    };
                    let span = open_span(eff_baseline, appetite, stock);
                    let held_back = span * appetite * (1.0 - headroom);
                    if held_back.is_finite() {
                        unbought = Some(held_back);
                    }
                    value_target(eff_baseline, appetite, headroom, stock)
                }
            }
            _ => eff_baseline,
        };
        margins.insert(
            actuator.id.clone(),
            Margin {
                price,
                appetite: appetite_used,
                unbought,
            },
        );
        // Adaptive Nyquist damping raises churn only when local closed-loop gain exceeds unity.
        let extra_churn = nyquist_damping(
            actuator,
            price,
            prices.get(&actuator.spends).and_then(|q| q.get()),
            appetite_used.unwrap_or(0.0),
            eff_baseline,
            stock,
            pressure_center,
            inputs.observations,
        );
        let eff_churn = actuator.churn + extra_churn;
        effective_churns.insert(actuator.id.clone(), eff_churn);

        let moved = step_toward(previous, target, actuator, eff_churn, inputs.dt_scale);
        let mut clamped = moved < 0.0;
        let (mut effort, mut target) = (moved.max(0.0), target);

        let claim_floor = price.and_then(|_| floors.get(&actuator.id).copied());
        let owed = focus_floor(inputs.focus, actuator, inputs.observations);
        let floor = match (claim_floor, owed) {
            (Some(claim), Some(owed)) => Some(claim.max(owed)),
            (Some(claim), None) => Some(claim),
            (None, Some(owed)) => Some(owed),
            (None, None) => None,
        };
        let before_floor = effort;
        if let Some(floor) = floor
            && floor > target
            && floor > effort
        {
            target = floor;
            let moved = step_toward(previous, target, actuator, eff_churn, inputs.dt_scale);
            clamped = moved < 0.0;
            effort = moved.max(0.0);
        } else if let Some(floor) = floor
            && floor > effort
        {
            effort = floor;
            clamped = false;
        }
        let claim_only = claim_floor.unwrap_or(f64::NEG_INFINITY);
        if owed.is_some_and(|level| level > claim_only) && effort > before_floor {
            focus_held = inputs.focus.and_then(|focus| focus.debt.get());
        }
        targets.insert(actuator.id.clone(), target);

        if price.is_none()
            && !pressure_center.contains_key(&actuator.spends)
            && effective_value != 0.0
            && target == actuator.baseline
        {
            unpriced.insert(actuator.spends.clone());
        }

        let stepped = finite(effort);
        let effort = finite(effort);
        if clamped && effort == 0.0 {
            clamped_zero.insert(actuator.id.clone());
        }
        let guarded = floor
            .map(|floor| floor.min(stepped.max(effort)))
            .unwrap_or(0.0);
        protected.insert(actuator.id.clone(), guarded);
        efforts.push((actuator.id.clone(), effort));
    }
    for resource in unpriced {
        hints.push(ChangeHint::ObservePressure { resource });
    }

    // Solve unified smooth two-slope KKT across shared stocks, signed relief, caps, and focus cuts.
    let (scales, shadow_prices, induced, couplings, focus_cut) = solve_kkt_stocks(
        &mut efforts,
        &protected,
        pull,
        inputs.actuators,
        inputs.observations,
        inputs.caps,
        inputs.focus,
        &mut CutNotes {
            refused: &mut refused,
            bound_by: &mut bound_by,
            hints: &mut hints,
            bindings: &mut bindings,
        },
    );

    let mut named_floor = false;
    for (id, effort) in &efforts {
        if *effort != 0.0 || !clamped_zero.contains(id) {
            continue;
        }
        if bindings.get(id).is_some_and(|names| !names.is_empty()) {
            continue;
        }
        bound_by.push(EFFORT_FLOOR.to_owned());
        bindings
            .entry(id.clone())
            .or_default()
            .insert(EFFORT_FLOOR.to_owned());
        named_floor = true;
    }
    if named_floor {
        hints.push(ChangeHint::Relax {
            constraint: EFFORT_FLOOR.to_owned(),
        });
    }

    let focus_debt = focus_cut.or(focus_held);
    if focus_debt.is_some() && focus_cut.is_none() {
        hints.push(ChangeHint::Relax {
            constraint: FOCUS_DEBT.to_owned(),
        });
    }
    efforts.sort_by(|left, right| left.0.cmp(&right.0));
    let releases = efforts
        .iter()
        .map(|(id, effort)| {
            let actuator = inputs.actuators.iter().find(|actuator| actuator.id == *id);
            let baseline = actuator.map(|actuator| actuator.baseline).unwrap_or(0.0);
            let churn = effective_churns
                .get(id)
                .copied()
                .unwrap_or_else(|| actuator.map(|a| a.churn).unwrap_or(0.0));
            let margin = margins.remove(id);
            Release {
                actuator: id.clone(),
                baseline,
                churn,
                previous: inputs.last_effort.get(id).copied().unwrap_or(baseline),
                target: targets.get(id).copied().unwrap_or(baseline),
                effort: *effort,
                bound_by: bindings
                    .remove(id)
                    .map(|names| names.into_iter().collect())
                    .unwrap_or_default(),
                price: margin.as_ref().and_then(|item| item.price),
                appetite: margin.as_ref().and_then(|item| item.appetite),
                unbought: margin.as_ref().and_then(|item| item.unbought),
            }
        })
        .collect();

    bound_by.sort();
    bound_by.dedup();
    refused.sort_by(|left, right| {
        left.constraint
            .cmp(&right.constraint)
            .then(left.actuator.cmp(&right.actuator))
    });
    hints.sort();
    hints.dedup();

    Decision {
        efforts,
        prices: prices.clone(),
        shadow_prices,
        pressure_center: pressure_center.clone(),
        pressure_spread: pressure_spread.clone(),
        cost_center: cost_center.clone(),
        cost_spread: cost_spread.clone(),
        contributions: contributions.to_vec(),
        bound_by,
        refused,
        would_change_if: hints,
        scales,
        induced,
        fidelity: fidelity.clone(),
        breadth: BTreeMap::new(),
        reusability: BTreeMap::new(),
        cancelability: BTreeMap::new(),
        cost: BTreeMap::new(),
        links: BTreeMap::new(),
        releases,
        couplings,
        focus_debt,
    }
}

struct CutNotes<'a> {
    refused: &'a mut Vec<Refusal>,
    bound_by: &'a mut Vec<String>,
    hints: &'a mut Vec<ChangeHint>,
    bindings: &'a mut BTreeMap<String, BTreeSet<String>>,
}

struct KktProblem<'a> {
    asked: Vec<f64>,
    floors: Vec<f64>,
    weights: Vec<f64>,
    floor_thresh: f64,
    hard_caps: Vec<f64>,
    focus_caps: Vec<f64>,
    relief_ceilings: Vec<f64>,
    actuators: Vec<&'a Actuator>,
    resources: Vec<String>,
    stocks: Vec<f64>,
    raw_coeff: Vec<Vec<f64>>,
    norm_coeff: Vec<Vec<f64>>,
    has_relief: bool,
}

impl<'a> KktProblem<'a> {
    fn primal_effort(&self, i: usize, lambda: &[f64], shed: &BTreeSet<usize>) -> f64 {
        if shed.contains(&i) {
            return 0.0;
        }
        let ask = self.asked[i].max(0.0);
        let cap_i = self.hard_caps[i].min(self.focus_caps[i]);
        let fl = self.floors[i].clamp(0.0, ask);
        let res = (ask - fl).max(0.0);
        let w = self.weights[i];
        let mut dp = 0.0;
        for (r, &lam) in lambda.iter().enumerate() {
            let nc = self.norm_coeff[i][r];
            if nc != 0.0 && lam > 0.0 {
                dp += nc * lam;
            }
        }
        let raw = if dp < 0.0 {
            let subsidy = -dp;
            let boost = (self.relief_ceilings[i] - ask).max(0.0) * subsidy / (w + subsidy);
            ask + finite(boost).max(0.0)
        } else if dp == 0.0 {
            ask
        } else {
            let thresh = self.floor_thresh;
            if dp <= thresh {
                let r_part = finite(res * w * (thresh - dp) / (thresh * (w + dp))).max(0.0);
                fl + r_part
            } else {
                finite(fl * w / (w + (dp - thresh))).max(0.0)
            }
        };
        let clamped = raw.max(0.0).min(cap_i);
        if clamped < 1e-15 { 0.0 } else { clamped }
    }

    fn net_demand(&self, r: usize, lambda: &[f64], shed: &BTreeSet<usize>) -> f64 {
        let mut sum = 0.0;
        for i in 0..self.asked.len() {
            let c = self.raw_coeff[i][r];
            if c != 0.0 {
                sum += c * self.primal_effort(i, lambda, shed);
            }
        }
        sum
    }

    fn solve_dual(&self, efforts: &mut [(String, f64)], shed: &BTreeSet<usize>) -> Vec<f64> {
        let nr = self.resources.len();
        let mut lambda = vec![0.0; nr];
        if nr == 0 {
            for (i, (_, e)) in efforts.iter_mut().enumerate() {
                *e = self.primal_effort(i, &lambda, shed);
            }
            return lambda;
        }

        let omega = if self.has_relief { 0.7 } else { 1.0 };
        for _ in 0..96 {
            let mut max_delta = 0.0_f64;
            for r in 0..nr {
                let prev = lambda[r];
                lambda[r] = 0.0;
                let demand_zero = self.net_demand(r, &lambda, shed);
                let target_lam = if demand_zero <= self.stocks[r] + 1e-12 * self.stocks[r].max(1.0)
                {
                    0.0
                } else {
                    self.bisect_resource(r, &mut lambda, shed)
                };
                let next_lam = if prev == 0.0 || target_lam == 0.0 {
                    target_lam
                } else {
                    prev + omega * (target_lam - prev)
                };
                lambda[r] = next_lam.max(0.0);
                let delta = (lambda[r] - prev).abs() / (1.0 + lambda[r]);
                max_delta = max_delta.max(delta);
            }
            let max_viol = (0..nr)
                .map(|r| {
                    (self.net_demand(r, &lambda, shed) - self.stocks[r]).max(0.0)
                        / self.stocks[r].max(1.0)
                })
                .fold(0.0_f64, f64::max);
            if max_delta <= 1e-11 && max_viol <= 1e-9 {
                break;
            }
        }
        for (i, (_, e)) in efforts.iter_mut().enumerate() {
            *e = self.primal_effort(i, &lambda, shed);
        }
        lambda
    }

    fn bisect_resource(&self, r: usize, lambda: &mut [f64], shed: &BTreeSet<usize>) -> f64 {
        let budget = self.stocks[r];
        let mut lo = 0.0_f64;
        let mut hi = 1.0_f64;
        for _ in 0..64 {
            lambda[r] = hi;
            if self.net_demand(r, lambda, shed) <= budget {
                break;
            }
            lo = hi;
            hi *= 2.0;
            if hi >= 1e18 {
                break;
            }
        }
        for _ in 0..56 {
            let mid = 0.5 * (lo + hi);
            lambda[r] = mid;
            if self.net_demand(r, lambda, shed) > budget {
                lo = mid;
            } else {
                hi = mid;
            }
        }
        hi
    }
}

const FLOOR_PRIORITY_RATIO: f64 = 64.0;
const FOCUS_DEBT: &str = "focus_debt";
const EFFORT_FLOOR: &str = "effort_floor";
const QUANTUM: &str = "quantum";

#[allow(clippy::type_complexity, clippy::too_many_arguments)]
fn solve_kkt_stocks(
    efforts: &mut [(String, f64)],
    floors_map: &BTreeMap<String, f64>,
    pull: &BTreeMap<String, f64>,
    actuators: &[Actuator],
    observations: &[Observation],
    caps: &[Cap],
    focus: Option<&Focus>,
    notes: &mut CutNotes<'_>,
) -> (
    BTreeMap<String, f64>,
    BTreeMap<String, f64>,
    BTreeMap<String, f64>,
    Vec<Coupling>,
    Option<f64>,
) {
    let mut stock_map = BTreeMap::new();
    for observation in observations {
        if let Some(stock) = observation
            .capacity
            .filter(|stock| stock.is_finite() && *stock >= 0.0)
        {
            stock_map.insert(observation.resource.clone(), stock);
        }
    }
    let by_id: BTreeMap<&str, &Actuator> = actuators.iter().map(|a| (a.id.as_str(), a)).collect();

    let n = efforts.len();
    let asked_pairs = efforts.to_vec();
    let asked: Vec<f64> = efforts.iter().map(|(_, e)| e.max(0.0)).collect();
    let floors: Vec<f64> = efforts
        .iter()
        .map(|(id, _)| floors_map.get(id).copied().unwrap_or(0.0).max(0.0))
        .collect();
    let weights: Vec<f64> = efforts
        .iter()
        .map(|(id, _)| 1.0 + pull.get(id).copied().unwrap_or(0.0).max(0.0))
        .collect();
    let hard_caps: Vec<f64> = efforts
        .iter()
        .map(|(id, ask)| {
            binding_caps(caps, id, *ask)
                .first()
                .map_or(f64::INFINITY, |c| c.max_effort)
        })
        .collect();

    let active_focus = focus.and_then(|f| {
        let debt = f.debt.get()?;
        if debt.partial_cmp(&0.0) != Some(Ordering::Greater) {
            return None;
        }
        let factor = 1.0 / (1.0 + debt);
        (factor.is_finite() && factor < 1.0).then_some((debt, factor, f.actuator.as_deref()))
    });
    let spared_focus = active_focus
        .and_then(|(_, _, act)| act)
        .filter(|id| efforts.iter().any(|(name, _)| name == *id));
    let focus_caps: Vec<f64> = efforts
        .iter()
        .enumerate()
        .map(|(i, (id, _))| match active_focus {
            Some((_, factor, _)) if spared_focus != Some(id.as_str()) => {
                finite(asked[i].min(hard_caps[i]) * factor)
            }
            _ => f64::INFINITY,
        })
        .collect();

    let mut act_refs = Vec::with_capacity(n);
    let mut active_res_set = BTreeSet::new();
    for (id, _) in efforts.iter() {
        if let Some(&a) = by_id.get(id.as_str()) {
            act_refs.push(a);
            if stock_map.contains_key(&a.spends) {
                active_res_set.insert(a.spends.clone());
            }
            for (res, coeff) in a.coupling_centers() {
                if coeff.is_finite() && coeff != 0.0 && stock_map.contains_key(res) {
                    active_res_set.insert(res.to_owned());
                }
            }
        }
    }
    let resources: Vec<String> = active_res_set.into_iter().collect();
    let stocks: Vec<f64> = resources.iter().map(|r| stock_map[r]).collect();

    let mut raw_coeff = vec![vec![0.0; resources.len()]; n];
    let mut norm_coeff = vec![vec![0.0; resources.len()]; n];
    let mut has_relief = false;
    let mut relief_ceilings = Vec::with_capacity(n);
    for (i, a) in act_refs.iter().enumerate() {
        let spent_cap = stock_map.get(&a.spends).copied();
        let ceil = spent_cap
            .unwrap_or_else(|| asked[i].max(a.baseline).max(1.0) * 2.0)
            .max(asked[i]);
        relief_ceilings.push(ceil);
        for (r, res) in resources.iter().enumerate() {
            let c = net_coefficient(a, res);
            raw_coeff[i][r] = c;
            if c != 0.0 {
                if c < 0.0 {
                    has_relief = true;
                }
                norm_coeff[i][r] = if res == &a.spends {
                    c
                } else {
                    match (stocks[r], spent_cap) {
                        (sr, Some(ss)) if sr > 0.0 && ss > 0.0 => (c / sr) * ss,
                        (sr, _) if sr > 0.0 => c / sr,
                        _ => c,
                    }
                };
            }
        }
    }

    let max_w = weights.iter().copied().fold(1.0_f64, f64::max);
    let floor_thresh = (FLOOR_PRIORITY_RATIO * max_w).min(1e12);
    let problem = KktProblem {
        asked,
        floors,
        weights,
        floor_thresh,
        hard_caps,
        focus_caps,
        relief_ceilings,
        actuators: act_refs,
        resources,
        stocks,
        raw_coeff,
        norm_coeff,
        has_relief,
    };

    let mut quantum_shed = BTreeSet::new();
    let mut lambda = problem.solve_dual(efforts, &quantum_shed);
    for _ in 0..n {
        let Some(v_idx) = sub_quantum_victim(efforts, &asked_pairs, &by_id, &quantum_shed) else {
            break;
        };
        quantum_shed.insert(v_idx);
        efforts[v_idx].1 = 0.0;
        note_quantum(&efforts[v_idx].0, asked_pairs[v_idx].1, notes);
        lambda = problem.solve_dual(efforts, &quantum_shed);
    }

    let mut shadow_prices = BTreeMap::new();
    let mut scales = BTreeMap::new();
    let mut hinted = BTreeSet::new();

    for (r, res) in problem.resources.iter().enumerate() {
        let lam = lambda[r];
        if lam > 0.0 && lam.is_finite() {
            shadow_prices.insert(res.clone(), lam);
        }
        let mut asked_pos = 0.0;
        let mut actual_pos = 0.0;
        for (i, (_, effort)) in efforts.iter().enumerate() {
            let c = problem.raw_coeff[i][r];
            if c > 0.0 {
                let cap_i = problem.hard_caps[i].min(problem.focus_caps[i]);
                asked_pos += c * problem.asked[i].min(cap_i);
                actual_pos += c * *effort;
            }
        }
        let factor = if asked_pos > 0.0 {
            (actual_pos / asked_pos).clamp(0.0, 1.0)
        } else {
            1.0
        };
        scales.insert(res.clone(), factor);
    }

    let mut focus_cut_debt: Option<f64> = None;
    for (i, (id, issued_ref)) in efforts.iter().enumerate() {
        if quantum_shed.contains(&i) {
            continue;
        }
        let ask = problem.asked[i];
        let issued = *issued_ref;
        let binding = binding_caps(caps, id, ask);
        let unclipped_kkt = kkt_unclipped(&problem, i, &lambda);

        if binding
            .first()
            .is_some_and(|cap| cap.max_effort < unclipped_kkt)
        {
            note_caps(id, ask, &binding, unclipped_kkt, notes);
        }

        if let Some((debt, _, _)) = active_focus
            && problem.focus_caps[i] < ask.min(problem.hard_caps[i])
            && problem.focus_caps[i] < unclipped_kkt + 1e-12
            && issued <= problem.focus_caps[i] + 1e-12
        {
            let before_focus = ask.min(problem.hard_caps[i]);
            notes.refused.push(Refusal {
                actuator: id.clone(),
                constraint: FOCUS_DEBT.to_owned(),
                effort: before_focus,
            });
            notes.bound_by.push(FOCUS_DEBT.to_owned());
            notes
                .bindings
                .entry(id.clone())
                .or_default()
                .insert(FOCUS_DEBT.to_owned());
            if hinted.insert(FOCUS_DEBT.to_owned()) {
                notes.hints.push(ChangeHint::Relax {
                    constraint: FOCUS_DEBT.to_owned(),
                });
            }
            focus_cut_debt = Some(debt);
        }

        let eff_cap = problem.hard_caps[i].min(problem.focus_caps[i]);
        if issued + 1e-12 < ask.min(eff_cap) {
            for (r, res) in problem.resources.iter().enumerate() {
                if lambda[r] <= 0.0 || problem.raw_coeff[i][r] <= 0.0 {
                    continue;
                }
                notes.bound_by.push(res.clone());
                notes
                    .bindings
                    .entry(id.clone())
                    .or_default()
                    .insert(res.clone());
                if hinted.insert(res.clone()) {
                    notes.hints.push(ChangeHint::Relax {
                        constraint: res.clone(),
                    });
                }
                notes.refused.push(Refusal {
                    actuator: id.clone(),
                    constraint: res.clone(),
                    effort: ask,
                });
            }
        }
    }

    for a in &problem.actuators {
        scales.entry(a.spends.clone()).or_insert(1.0);
        for (res, coeff) in a.coupling_centers() {
            if coeff.is_finite() && coeff != 0.0 {
                scales.entry(res.to_owned()).or_insert(1.0);
            }
        }
    }

    let (induced, couplings) = induced_load(actuators, efforts);
    (scales, shadow_prices, induced, couplings, focus_cut_debt)
}

fn kkt_unclipped(problem: &KktProblem<'_>, i: usize, lambda: &[f64]) -> f64 {
    let ask = problem.asked[i].max(0.0);
    let fl = problem.floors[i].clamp(0.0, ask);
    let res = (ask - fl).max(0.0);
    let w = problem.weights[i];
    let mut dp = 0.0;
    for (r, &lam) in lambda.iter().enumerate() {
        let nc = problem.norm_coeff[i][r];
        if nc != 0.0 && lam > 0.0 {
            dp += nc * lam;
        }
    }
    if dp < 0.0 {
        let s = -dp;
        ask + finite((problem.relief_ceilings[i] - ask).max(0.0) * s / (w + s)).max(0.0)
    } else if dp == 0.0 {
        ask
    } else {
        let thresh = problem.floor_thresh;
        if dp <= thresh {
            fl + finite(res * w * (thresh - dp) / (thresh * (w + dp))).max(0.0)
        } else {
            finite(fl * w / (w + (dp - thresh))).max(0.0)
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn nyquist_damping(
    actuator: &Actuator,
    effective_price: Option<f64>,
    base_price: Option<f64>,
    appetite: f64,
    baseline: f64,
    stock: Option<f64>,
    pressure_center: &BTreeMap<String, f64>,
    observations: &[Observation],
) -> f64 {
    let (Some(p_eff), Some(p_base), Some(s)) = (
        effective_price.filter(|p| p.is_finite() && *p >= 0.0),
        base_price.filter(|p| p.is_finite() && *p >= 0.0),
        stock.filter(|s| s.is_finite() && *s > 0.0),
    ) else {
        return 0.0;
    };
    let app = appetite.abs();
    if app <= 1e-9 || p_eff <= 0.0 || !Resource::is_queueing(&actuator.spends) {
        return 0.0;
    }
    let Some(&p) = pressure_center.get(&actuator.spends).filter(|&&p| p > 0.0) else {
        return 0.0;
    };
    let burst = observations
        .iter()
        .rev()
        .find(|o| o.resource == actuator.spends)
        .and_then(|o| o.burstiness)
        .unwrap_or(1.0);
    let span_frac = (open_span(baseline, appetite, Some(s)) / s).clamp(0.0, 1.0);
    let p_ref = p_eff.max(p_base);
    let denom = (1.0 + p_ref) * (1.0 + p_ref);
    let gain = span_frac * app * (2.0 * burst * (1.0 + p).powi(3)) / denom;
    if gain.is_finite() && gain > 1.0 {
        min_stable_churn(gain - 1.0, 1.0)
    } else {
        0.0
    }
}

fn focus_floor(
    focus: Option<&Focus>,
    actuator: &Actuator,
    observations: &[Observation],
) -> Option<f64> {
    let focus = focus?;
    if focus.actuator.as_deref() != Some(actuator.id.as_str()) {
        return None;
    }
    let debt = focus.debt.get()?;
    deadline_floor(
        debt,
        None,
        actuator.baseline,
        spent_stock(observations, &actuator.spends),
    )
}

fn efforts_close(left: &Decision, right: &Decision, tol: f64) -> bool {
    if left.efforts.len() != right.efforts.len() {
        return false;
    }
    left.efforts
        .iter()
        .zip(&right.efforts)
        .all(|(a, b)| a.0 == b.0 && (a.1 - b.1).abs() <= tol * (1.0 + a.1.abs()))
}

fn damp_factors(
    prev: &BTreeMap<String, f64>,
    raw: &BTreeMap<String, f64>,
) -> BTreeMap<String, f64> {
    let mut out = BTreeMap::new();
    for (k, &v) in raw {
        let next = match prev.get(k) {
            Some(&p) => 0.5 * p + 0.5 * v,
            None => v,
        };
        out.insert(k.clone(), next);
    }
    out
}

fn scaling_products(
    claims: &[&Claim],
    factors: &BTreeMap<String, f64>,
    fidelity: &BTreeMap<String, f64>,
) -> BTreeMap<String, f64> {
    let mut products = BTreeMap::new();
    for claim in claims {
        let Some(factor) = factors.get(&claim.id).copied() else {
            continue;
        };
        if factor == 1.0 {
            continue;
        }
        let net = value::net(&value::contributions(
            claim,
            fidelity.get(&claim.id).copied(),
        ));
        if net * factor < net {
            products.insert(claim.id.clone(), factor);
        }
    }
    products
}

fn link_factors(claims: &[&Claim], decision: &Decision) -> BTreeMap<String, f64> {
    let mut fulfillment = BTreeMap::new();
    for claim in claims {
        if fulfillment.contains_key(&claim.id) {
            continue;
        }
        if let Some(ratio) = claim_fulfillment(claim, decision) {
            fulfillment.insert(claim.id.clone(), ratio);
        }
    }
    let mut factors = BTreeMap::new();
    for claim in claims {
        if claim.after.is_empty() {
            continue;
        }
        let mut product = 1.0;
        let mut used = false;
        for name in &claim.after {
            let Some(ratio) = fulfillment.get(name).copied() else {
                continue;
            };
            product *= ratio;
            used = true;
        }
        if used {
            factors.insert(claim.id.clone(), product);
        }
    }
    factors
}

fn claim_fulfillment(claim: &Claim, decision: &Decision) -> Option<f64> {
    let mut asked = 0.0;
    let mut issued = 0.0;
    let mut counted = false;
    for actuator in &claim.actuators {
        let Some(done) = decision
            .efforts
            .iter()
            .find(|(id, _)| id == actuator)
            .map(|(_, effort)| *effort)
        else {
            continue;
        };
        let wanted = asked_effort(decision, actuator, done);
        if wanted.partial_cmp(&0.0) != Some(Ordering::Greater) {
            continue;
        }
        asked += wanted;
        issued += done;
        counted = true;
    }
    if !counted || asked.partial_cmp(&0.0) != Some(Ordering::Greater) {
        return None;
    }
    let ratio = issued / asked;
    (ratio.is_finite()).then_some(ratio)
}

fn asked_effort(decision: &Decision, actuator: &str, issued: f64) -> f64 {
    decision
        .refused
        .iter()
        .filter(|refusal| refusal.actuator == actuator)
        .map(|refusal| refusal.effort)
        .max_by(f64::total_cmp)
        .unwrap_or(issued)
}

fn pull_with_links(
    base: &BTreeMap<String, f64>,
    claims: &[&Claim],
    factors: &BTreeMap<String, f64>,
    fidelity: &BTreeMap<String, f64>,
) -> BTreeMap<String, f64> {
    let mut pull = base.clone();
    for claim in claims {
        let Some(factor) = factors.get(&claim.id).copied() else {
            continue;
        };
        let net = value::net(&value::contributions(
            claim,
            fidelity.get(&claim.id).copied(),
        ));
        let scaled = net * factor;
        if scaled.partial_cmp(&net) != Some(Ordering::Less) {
            continue;
        }
        add_net(&mut pull, claim, scaled - net);
    }
    pull
}

fn add_net(pull: &mut BTreeMap<String, f64>, claim: &Claim, net: f64) {
    if claim.actuators.is_empty() {
        return;
    }
    match claim.join {
        Join::Any => {
            for actuator in &claim.actuators {
                *pull.entry(actuator.clone()).or_default() += net;
            }
        }
        Join::All => {
            let n = claim.actuators.len() as f64;
            for actuator in &claim.actuators {
                *pull.entry(actuator.clone()).or_default() += net / n;
            }
        }
    }
}

fn effective_price(
    actuator: &Actuator,
    prices: &BTreeMap<String, Quantity>,
    observations: &[Observation],
) -> Option<f64> {
    let base = prices.get(&actuator.spends).and_then(|q| q.get())?;
    let mut coupled = 0.0;
    let spent_cap = spent_stock(observations, &actuator.spends);
    for (resource, coeff) in actuator.coupling_centers() {
        if resource == actuator.spends || !coeff.is_finite() || coeff == 0.0 {
            continue;
        }
        let Some(p_r) = prices.get(resource).and_then(|q| q.get()) else {
            continue;
        };
        let norm_c = match (spent_stock(observations, resource), spent_cap) {
            (Some(sr), Some(ss)) if sr > 0.0 && ss > 0.0 => (coeff / sr) * ss,
            (Some(sr), _) if sr > 0.0 => coeff / sr,
            _ => coeff,
        };
        let term = norm_c * p_r;
        if term.is_finite() {
            let next = coupled + term;
            if next.is_finite() {
                coupled = next;
            }
        }
    }
    let total = base + coupled;
    if !total.is_finite() {
        return Some(base);
    }
    Some(total.max(base.min(0.0)))
}

fn note_caps(actuator: &str, asked: f64, caps: &[&Cap], candidate: f64, notes: &mut CutNotes<'_>) {
    let CutNotes {
        refused,
        bound_by,
        hints,
        bindings,
    } = notes;
    for cap in caps {
        if cap.max_effort >= candidate {
            continue;
        }
        let names = bindings.entry(actuator.to_owned()).or_default();
        if !names.insert(cap.id.clone()) {
            continue;
        }
        refused.push(Refusal {
            actuator: actuator.to_owned(),
            constraint: cap.id.clone(),
            effort: asked,
        });
        bound_by.push(cap.id.clone());
        let seen = hints
            .iter()
            .any(|hint| matches!(hint, ChangeHint::Relax { constraint } if constraint == &cap.id));
        if !seen {
            hints.push(ChangeHint::Relax {
                constraint: cap.id.clone(),
            });
        }
    }
}

fn net_coefficient(actuator: &Actuator, resource: &str) -> f64 {
    let mut net = if actuator.spends == resource {
        1.0
    } else {
        0.0
    };
    if let Some(coefficient) = actuator.coupling_center(resource)
        && coefficient.is_finite()
    {
        net += coefficient;
    }
    net
}

fn induced_load(
    actuators: &[Actuator],
    efforts: &[(String, f64)],
) -> (BTreeMap<String, f64>, Vec<Coupling>) {
    let effort_of = efforts
        .iter()
        .map(|(id, effort)| (id.as_str(), *effort))
        .collect::<BTreeMap<_, _>>();
    let mut induced: BTreeMap<String, f64> = BTreeMap::new();
    let mut couplings = Vec::new();
    for actuator in actuators {
        let effort = effort_of.get(actuator.id.as_str()).copied().unwrap_or(0.0);
        for (resource, coefficient) in actuator.coupling_centers() {
            if !coefficient.is_finite() || coefficient == 0.0 {
                continue;
            }
            let product = effort * coefficient;
            if !product.is_finite() || product == 0.0 {
                continue;
            }
            *induced.entry(resource.to_owned()).or_default() += product;
            couplings.push(Coupling {
                actuator: actuator.id.clone(),
                resource: resource.to_owned(),
                coefficient,
                product,
            });
        }
    }
    induced.retain(|_, load| load.is_finite() && *load != 0.0);
    couplings.sort_by(|left, right| {
        left.actuator
            .cmp(&right.actuator)
            .then(left.resource.cmp(&right.resource))
    });
    (induced, couplings)
}

fn deadline_floors(
    claims: &[&Claim],
    actuators: &[&Actuator],
    observations: &[Observation],
) -> BTreeMap<String, f64> {
    let mut stocks = BTreeMap::new();
    for observation in observations {
        if let Some(stock) = observation
            .capacity
            .filter(|stock| stock.is_finite() && *stock >= 0.0)
        {
            stocks.insert(observation.resource.clone(), stock);
        }
    }

    let mut floors = BTreeMap::new();
    for actuator in actuators {
        let stock = stocks.get(&actuator.spends).copied();
        let mut best: Option<f64> = None;
        for claim in claims {
            if !claim.actuators.contains(&actuator.id) {
                continue;
            }
            let Some(due) = claim.deadline.get() else {
                continue;
            };
            let cost = claim.cost.get();
            let Some(floor) = deadline_floor(due, cost, actuator.baseline, stock) else {
                continue;
            };
            best = Some(best.map_or(floor, |current| current.max(floor)));
        }
        if let Some(floor) = best {
            floors.insert(actuator.id.clone(), floor);
        }
    }
    floors
}

fn spent_stock(observations: &[Observation], resource: &str) -> Option<f64> {
    let mut stock = None;
    for observation in observations {
        if observation.resource != resource {
            continue;
        }
        if let Some(capacity) = observation
            .capacity
            .filter(|capacity| capacity.is_finite() && *capacity >= 0.0)
        {
            stock = Some(capacity);
        }
    }
    stock
}

// Positive appetite expands above baseline; negative appetite shrinks monotonically with price.
fn value_target(baseline: f64, appetite: f64, headroom: f64, capacity: Option<f64>) -> f64 {
    if appetite >= 0.0 {
        baseline + open_span(baseline, appetite, capacity) * appetite * headroom
    } else {
        (baseline * (1.0 + appetite)).max(0.0) * headroom.min(1.0)
    }
}

fn open_span(baseline: f64, appetite: f64, capacity: Option<f64>) -> f64 {
    match capacity {
        Some(capacity) if appetite >= 0.0 => (capacity - baseline).max(0.0),
        _ => baseline,
    }
}

fn growth_toll(actuator: &Actuator, appetite: f64) -> f64 {
    if appetite <= 0.0 {
        return 0.0;
    }
    let fill = match actuator.store {
        Some(store) if store.fill > 0.0 => store.fill,
        _ => 0.0,
    };
    let slope = match actuator.overhead {
        Some(overhead) if overhead.slope > 0.0 => overhead.slope,
        _ => 0.0,
    };
    fill + slope
}

fn step_toward(
    previous: f64,
    target: f64,
    actuator: &Actuator,
    eff_churn: f64,
    dt_scale: Option<f64>,
) -> f64 {
    let divisor = step_divisor(actuator, eff_churn, target, previous);
    match dt_scale {
        None => previous + (target - previous) / divisor,
        Some(ratio) if !ratio.is_finite() || ratio <= 0.0 => previous,
        Some(ratio) => {
            let resistance = (divisor - 1.0).max(0.0);
            if resistance == 0.0 {
                return target;
            }
            let retain = (resistance / (1.0 + resistance)).powf(ratio);
            let alpha = (1.0 - retain).clamp(0.0, 1.0);
            previous + (target - previous) * alpha
        }
    }
}

fn step_divisor(actuator: &Actuator, eff_churn: f64, target: f64, previous: f64) -> f64 {
    let mut divisor = 1.0 + eff_churn.max(0.0);
    if target < previous
        && let Some(store) = actuator.store
        && store.destroy > 0.0
    {
        divisor += store.destroy;
    }
    divisor
}

fn add_holding(
    prices: &mut BTreeMap<String, Quantity>,
    actuators: &[Actuator],
    last_effort: &BTreeMap<String, f64>,
    observations: &[Observation],
) {
    let mut extra: BTreeMap<String, f64> = BTreeMap::new();
    for actuator in actuators {
        let Some(store) = actuator.store else {
            continue;
        };
        if store.hold <= 0.0 {
            continue;
        }
        let held = last_effort
            .get(&actuator.id)
            .copied()
            .unwrap_or(actuator.baseline);
        // Normalize by observed stock; zero stock clamps to dimensionless ceiling instead of raw bytes.
        let occupancy = match spent_stock(observations, &actuator.spends) {
            Some(stock) if stock > 0.0 => (held / stock).min(MAX_SCARCITY_PRESSURE),
            Some(_) => {
                if held > 0.0 {
                    MAX_SCARCITY_PRESSURE
                } else {
                    0.0
                }
            }
            None => held,
        };
        let charge = store.hold * occupancy;
        if charge.is_finite() && charge > 0.0 {
            *extra.entry(actuator.spends.clone()).or_default() += charge;
        }
    }
    for (resource, charge) in extra {
        let Some(price) = prices.get_mut(&resource) else {
            continue;
        };
        let Some(current) = price.get() else {
            continue;
        };
        let sum = current + charge;
        if sum.is_finite() {
            *price = Quantity::derived(sum);
        }
    }
}

struct Margin {
    price: Option<f64>,
    appetite: Option<f64>,
    unbought: Option<f64>,
}

fn pull_appetite_limit(
    claims: &[Claim],
    actuator: &str,
    fidelity: &BTreeMap<String, f64>,
) -> Option<f64> {
    let mut limit: Option<f64> = None;
    for claim in claims {
        if !claim.actuators.iter().any(|id| id == actuator) {
            continue;
        }
        let Some(cost) = claim.cost.get() else {
            continue;
        };
        if (1.0 + cost).partial_cmp(&0.0) == Some(Ordering::Greater) {
            continue;
        }
        let gross = value::net(&value::contributions(
            claim,
            fidelity.get(&claim.id).copied(),
        ));
        let direction = match gross.partial_cmp(&0.0) {
            Some(Ordering::Greater) | Some(Ordering::Less) => gross.signum(),
            _ => continue,
        };
        if let Some(current) = limit {
            if current.partial_cmp(&direction) != Some(Ordering::Equal) {
                return None;
            }
        } else {
            limit = Some(direction);
        }
    }
    limit
}

fn deadline_floor(
    deadline: f64,
    cost: Option<f64>,
    baseline: f64,
    capacity: Option<f64>,
) -> Option<f64> {
    if deadline.partial_cmp(&0.0) != Some(Ordering::Greater) {
        return None;
    }
    let appetite = if let Some(cost) = cost
        && (1.0 + cost).partial_cmp(&0.0) != Some(Ordering::Greater)
    {
        1.0
    } else {
        let weighed = match cost {
            Some(cost) => deadline / (1.0 + cost),
            None => deadline,
        };
        if !weighed.is_finite() || weighed.partial_cmp(&0.0) != Some(Ordering::Greater) {
            return None;
        }
        weighed / (1.0 + weighed)
    };
    let floor = match capacity {
        Some(capacity) => {
            let span = (capacity - baseline).max(0.0);
            baseline + span * appetite
        }
        None => baseline * (1.0 + appetite),
    };
    (floor.is_finite() && floor > baseline).then_some(floor)
}

fn apply_claim(
    claim: &Claim,
    pull: &mut BTreeMap<String, f64>,
    contributions: &mut Vec<Contribution>,
    fidelity: Option<f64>,
) {
    let parts = value::contributions(claim, fidelity);
    let net = value::net(&parts);
    if claim.actuators.is_empty() {
        contributions.extend(parts);
        return;
    }
    match claim.join {
        Join::Any => {
            for actuator in &claim.actuators {
                *pull.entry(actuator.clone()).or_default() += net;
            }
            contributions.extend(parts);
        }
        Join::All => {
            let n = claim.actuators.len() as f64;
            for part in &parts {
                if part.dimension == Dimension::Deadline {
                    contributions.push(part.clone());
                }
            }
            for actuator in &claim.actuators {
                let mut share = 0.0;
                for part in &parts {
                    if part.dimension == Dimension::Deadline {
                        continue;
                    }
                    let amount = part.amount / n;
                    share += amount;
                    contributions.push(Contribution {
                        claim: part.claim.clone(),
                        dimension: part.dimension,
                        amount,
                        actuator: Some(actuator.clone()),
                    });
                }
                *pull.entry(actuator.clone()).or_default() += share;
            }
        }
    }
}

fn binding_caps<'a>(caps: &'a [Cap], actuator: &str, effort: f64) -> Vec<&'a Cap> {
    let mut binding: Vec<&Cap> = caps
        .iter()
        .filter(|cap| {
            cap.actuator == actuator
                && cap.max_effort.is_finite()
                && cap.max_effort >= 0.0
                && effort > cap.max_effort
        })
        .collect();
    binding.sort_by(|left, right| {
        left.max_effort
            .total_cmp(&right.max_effort)
            .then_with(|| left.id.cmp(&right.id))
    });
    binding
}

fn sub_quantum_victim(
    efforts: &[(String, f64)],
    asked: &[(String, f64)],
    by_id: &BTreeMap<&str, &Actuator>,
    quantum_shed: &BTreeSet<usize>,
) -> Option<usize> {
    let mut worst: Option<(usize, f64, f64, &str)> = None;
    for (index, (id, effort)) in efforts.iter().enumerate() {
        if quantum_shed.contains(&index) || *effort <= 0.0 {
            continue;
        }
        let Some(actuator) = by_id.get(id.as_str()).copied() else {
            continue;
        };
        if actuator.quantum <= 0.0 || *effort >= actuator.quantum {
            continue;
        }
        let ratio = *effort / actuator.quantum;
        let ask = asked[index].1;
        let replace = match worst {
            None => true,
            Some((_, w_ratio, w_ask, w_id)) => {
                ratio
                    .total_cmp(&w_ratio)
                    .then_with(|| ask.total_cmp(&w_ask))
                    .then_with(|| w_id.cmp(id.as_str()))
                    == Ordering::Less
            }
        };
        if replace {
            worst = Some((index, ratio, ask, id.as_str()));
        }
    }
    worst.map(|(idx, _, _, _)| idx)
}

fn note_quantum(actuator: &str, asked: f64, notes: &mut CutNotes<'_>) {
    let CutNotes {
        refused,
        bound_by,
        hints,
        bindings,
    } = notes;
    let names = bindings.entry(actuator.to_owned()).or_default();
    if names.insert(QUANTUM.to_owned()) {
        refused.push(Refusal {
            actuator: actuator.to_owned(),
            constraint: QUANTUM.to_owned(),
            effort: asked,
        });
        bound_by.push(QUANTUM.to_owned());
        let seen = hints
            .iter()
            .any(|hint| matches!(hint, ChangeHint::Relax { constraint } if constraint == QUANTUM));
        if !seen {
            hints.push(ChangeHint::Relax {
                constraint: QUANTUM.to_owned(),
            });
        }
    }
}

fn finite(value: f64) -> f64 {
    if value.is_finite() { value } else { 0.0 }
}
