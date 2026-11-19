use std::collections::BTreeMap;

use crate::decide::Decision;
use crate::policy::Policy;
use crate::value;
use crate::variant::Variant;
use crate::world::{Claim, Observation};

/// Result of evaluating interchangeable execution variants under current shadow prices and urgency.
#[derive(Clone, Debug, PartialEq)]
pub struct RouteChoice {
    /// Winning variant ID with minimum LCB-adjusted log-space generalized action.
    pub chosen: String,
    /// `true` when `chosen` differs from the previously active variant.
    pub switched: bool,
    /// `true` when `chosen` won via LCB optimism/stale re-exploration rather than raw action.
    pub is_probe: bool,
    /// Raw IIA-invariant log-space action `(variant_id, action)` for each feasible variant.
    pub resistances: Vec<(String, f64)>,
    /// Gibbs-Boltzmann maximum-entropy conductance shares `(variant_id, share)` summing to `1.0`.
    pub conductances: Vec<(String, f64)>,
}

/// IIA-invariant contextual log-space Pareto path selector with LinLCB exploration and Gibbs shares.
#[derive(Clone, Debug, PartialEq)]
pub struct Router {
    variants: Vec<Variant>,
    active: Option<String>,
    decisions: u64,
    exploration_beta: f64,
    temperature: f64,
    reexplore_after: u64,
}

impl Default for Router {
    fn default() -> Self {
        Self::new([])
    }
}

impl Router {
    /// Create a router over interchangeable `variants`.
    pub fn new(variants: impl IntoIterator<Item = Variant>) -> Self {
        Self {
            variants: variants.into_iter().collect(),
            active: None,
            decisions: 0,
            exploration_beta: 0.5,
            temperature: 1.0,
            reexplore_after: 0,
        }
    }

    /// Set LCB optimism weight `beta` (`0.0` disables uncertainty-driven exploration).
    pub fn exploration_beta(mut self, beta: f64) -> Self {
        if beta.is_finite() && beta >= 0.0 {
            self.exploration_beta = beta;
        }
        self
    }

    /// Set Gibbs-Boltzmann inverse temperature `eta > 0` for batch-splitting conductances.
    pub fn temperature(mut self, eta: f64) -> Self {
        if eta.is_finite() && eta > 0.0 {
            self.temperature = eta;
        }
        self
    }

    /// Optionally enforce a hard upper tick ceiling between probes (`0` relies purely on LCB decay).
    pub fn reexplore_after(mut self, interval: u64) -> Self {
        self.reexplore_after = interval;
        self
    }

    /// Update the optional hard re-exploration interval (`0` disables).
    pub fn set_reexplore_after(&mut self, interval: u64) {
        self.reexplore_after = interval;
    }

    /// Currently active incumbent variant ID, if a choice has been made.
    pub fn active(&self) -> Option<&str> {
        self.active.as_deref()
    }

    /// Inspect a variant by ID.
    pub fn variant(&self, id: &str) -> Option<&Variant> {
        self.variants.iter().find(|v| v.id == id)
    }

    /// Slice of all variants registered on this router.
    pub fn variants(&self) -> &[Variant] {
        &self.variants
    }

    /// Register `variant` if no variant with the same ID exists yet.
    pub fn ensure_variant(&mut self, variant: Variant) {
        if !self.variants.iter().any(|v| v.id == variant.id) {
            self.variants.push(variant);
        }
    }

    /// Record execution telemetry for variant `id` (`wall_per_unit` and `loads` per unit).
    pub fn observe(&mut self, id: &str, wall_per_unit: f64, loads: &[(&str, f64)]) -> bool {
        self.observe_with_faults(id, wall_per_unit, loads, 0.0)
    }

    /// Record execution telemetry for variant `id` including page-fault/spillover `fault_penalty`.
    pub fn observe_with_faults(
        &mut self,
        id: &str,
        wall_per_unit: f64,
        loads: &[(&str, f64)],
        fault_penalty: f64,
    ) -> bool {
        let Some(v) = self.variants.iter_mut().find(|v| v.id == id) else {
            return false;
        };
        v.observe_with_faults(wall_per_unit, loads, fault_penalty);
        v.last_seen = self.decisions;
        true
    }

    /// Record total execution telemetry for variant `id` at input size `size`.
    pub fn observe_for_size(
        &mut self,
        id: &str,
        size: f64,
        total_wall_ns: f64,
        total_loads: &[(&str, f64)],
        fault_penalty: f64,
    ) -> bool {
        let Some(v) = self.variants.iter_mut().find(|v| v.id == id) else {
            return false;
        };
        v.observe_for_size(size, total_wall_ns, total_loads, fault_penalty);
        v.last_seen = self.decisions;
        true
    }

    /// Decay learned latency, load, and fault beliefs using wall-clock `dt_secs` and `half_life_secs`.
    pub fn decay_elapsed(&mut self, dt_secs: f64, half_life_secs: f64) {
        if let Some(retention) = crate::physics::retention_for_elapsed(dt_secs, half_life_secs) {
            self.decay(retention);
        }
    }

    /// Decay learned latency, load, and fault beliefs across all variants.
    pub fn decay(&mut self, retention: f64) {
        for v in &mut self.variants {
            v.decay(retention);
        }
    }

    /// Choose the path of least log-space action for `claim` under `decision` and `observations`.
    pub fn choose_for_claim(
        &mut self,
        decision: &Decision,
        observations: &[Observation],
        claim: &Claim,
    ) -> Option<RouteChoice> {
        let urgency = claim_urgency(claim, decision);
        self.choose_inner(decision, observations, urgency, None, None)
    }

    /// Choose the optimal path for `claim` at input size `size` using contextual RLS predictions.
    pub fn choose_for_claim_and_size(
        &mut self,
        decision: &Decision,
        observations: &[Observation],
        claim: &Claim,
        size: f64,
    ) -> Option<RouteChoice> {
        let urgency = claim_urgency(claim, decision);
        self.choose_inner(decision, observations, urgency, Some(size), None)
    }

    /// Choose the optimal path for `claim` shaped by explicit [`Policy`] weights and optional `size`.
    pub fn choose_with_policy(
        &mut self,
        decision: &Decision,
        observations: &[Observation],
        claim: &Claim,
        policy: &Policy,
        size: Option<f64>,
    ) -> Option<RouteChoice> {
        let base_urg = claim_urgency(claim, decision);
        let urgency = policy.effective_urgency(base_urg);
        self.choose_inner(decision, observations, urgency, size, Some(policy))
    }

    /// Choose the optimal execution path given explicit time urgency `mu_time >= 0.0` (or `+inf`).
    pub fn choose(
        &mut self,
        decision: &Decision,
        observations: &[Observation],
        urgency: f64,
    ) -> Option<RouteChoice> {
        self.choose_inner(decision, observations, urgency, None, None)
    }

    /// Choose the optimal execution path at input size `size` given explicit time urgency `urgency`.
    pub fn choose_for_size(
        &mut self,
        decision: &Decision,
        observations: &[Observation],
        urgency: f64,
        size: f64,
    ) -> Option<RouteChoice> {
        self.choose_inner(decision, observations, urgency, Some(size), None)
    }

    fn choose_inner(
        &mut self,
        decision: &Decision,
        observations: &[Observation],
        urgency: f64,
        size: Option<f64>,
        policy: Option<&Policy>,
    ) -> Option<RouteChoice> {
        let stocks = available_stocks(observations);
        let feasible: Vec<&Variant> = self
            .variants
            .iter()
            .filter(|v| is_feasible(v, &stocks))
            .collect();
        if feasible.is_empty() {
            return None;
        }
        let tick = self.decisions.saturating_add(1);

        // Unobserved variants cycle in stalest-first order (registration order on tie).
        if let Some(unexplored) = feasible
            .iter()
            .filter(|v| v.wall_center().is_none())
            .min_by_key(|v| v.last_seen)
        {
            let chosen = unexplored.id.clone();
            let switched = self.active.as_deref().is_some_and(|prev| prev != chosen);
            let n = feasible.len() as f64;
            let resistances = feasible.iter().map(|v| (v.id.clone(), 0.0)).collect();
            let conductances = feasible.iter().map(|v| (v.id.clone(), 1.0 / n)).collect();
            self.decisions = tick;
            if self.active.is_none() {
                self.active = Some(chosen.clone());
            }
            if let Some(v) = self.variants.iter_mut().find(|v| v.id == chosen) {
                v.last_seen = tick;
            }
            return Some(RouteChoice {
                chosen,
                switched,
                is_probe: true,
                resistances,
                conductances,
            });
        }

        let pure_delay = urgency.is_infinite() && urgency.is_sign_positive();
        let mu_time = if pure_delay {
            1.0
        } else if urgency.is_finite() && urgency > 0.0 {
            urgency
        } else {
            1e-6
        };
        let tail_weight = policy.map_or(1.0, |p| p.tail_risk_weight);
        let eff_size = size.filter(|&n| n.is_finite() && n > 0.0).unwrap_or(1.0);
        let load_floors = min_positive_loads(&feasible);
        let log_t = (1.0 + tick as f64).ln().sqrt();

        let mut resistances = Vec::with_capacity(feasible.len());
        let mut lcb_scores = Vec::with_capacity(feasible.len());
        for v in &feasible {
            let pred_wall = v
                .predict_wall(eff_size, tail_weight)
                .unwrap_or(1.0)
                .max(MIN_POS);
            let time_term = mu_time * pred_wall.ln();

            let mut res_term = 0.0;
            if !pure_delay {
                for (resource, &min_pos) in &load_floors {
                    let posted_p = decision
                        .prices
                        .get(resource.as_str())
                        .and_then(|q| q.get())
                        .unwrap_or(0.0)
                        .max(0.0);
                    let dual_p = decision
                        .shadow_prices
                        .get(resource.as_str())
                        .copied()
                        .unwrap_or(0.0)
                        .max(0.0);
                    let p_weight = policy.map_or(1.0, |p| p.resource_weight(resource));
                    let price = (posted_p + dual_p) * p_weight;
                    if price == 0.0 {
                        continue;
                    }
                    let load = v.load_center(resource).unwrap_or(0.0).max(0.0) * eff_size;
                    let eff_load = if load > 0.0 {
                        load
                    } else {
                        (min_pos * eff_size * 1e-2).max(MIN_POS)
                    };
                    res_term += price * eff_load.ln();
                }
            }

            let fault_cost = v.fault_center();
            let is_incumbent = self
                .active
                .as_deref()
                .is_none_or(|prev| prev == v.id.as_str());
            let switch_pen = if is_incumbent { 0.0 } else { v.switch_cost };
            let total_r = time_term + res_term + fault_cost + switch_pen;

            let lcb_bonus = if is_incumbent || self.exploration_beta == 0.0 {
                0.0
            } else {
                let sigma = v.lincb_sigma(size, pred_wall);
                self.exploration_beta * sigma * log_t
            };

            resistances.push((v.id.clone(), total_r));
            lcb_scores.push((v.id.clone(), total_r - lcb_bonus));
        }

        let raw_best_id = resistances
            .iter()
            .min_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)))
            .map(|(id, _)| id.clone())?;

        let stale_probe = (self.reexplore_after > 0)
            .then(|| {
                feasible
                    .iter()
                    .filter(|v| tick.saturating_sub(v.last_seen) >= self.reexplore_after)
                    .max_by(|a, b| {
                        tick.saturating_sub(a.last_seen)
                            .cmp(&tick.saturating_sub(b.last_seen))
                            .then_with(|| b.id.cmp(&a.id))
                    })
                    .map(|v| v.id.clone())
            })
            .flatten();

        let lcb_best_id = lcb_scores
            .iter()
            .min_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)))
            .map(|(id, _)| id.clone())?;

        let (best_id, is_probe) = if let Some(probe) = stale_probe {
            let probing = probe != raw_best_id;
            (probe, probing)
        } else {
            let probing = lcb_best_id != raw_best_id;
            (lcb_best_id, probing)
        };

        let switched = self.active.as_deref().is_some_and(|prev| prev != best_id);
        self.decisions = tick;
        // Exploration probes never overwrite the incumbent; only raw-action winners replace it.
        if !is_probe || self.active.is_none() {
            self.active = Some(best_id.clone());
        }
        if let Some(v) = self.variants.iter_mut().find(|v| v.id == best_id) {
            v.last_seen = tick;
        }

        let conductances = gibbs_conductances(&resistances, self.temperature);
        Some(RouteChoice {
            chosen: best_id,
            switched,
            is_probe,
            resistances,
            conductances,
        })
    }
}

/// Canonical time urgency derived from a [`Claim`] and current [`Decision`] (fidelity + deadline + focus).
pub fn claim_urgency(claim: &Claim, decision: &Decision) -> f64 {
    let fid = decision.fidelity.get(&claim.id).copied();
    let mut urgency = value::net(&value::contributions(claim, fid)).max(0.0);
    if let Some(d) = claim.deadline.get().filter(|d| d.is_finite() && *d > 0.0) {
        urgency += d;
    }
    if let Some(fd) = decision.focus_debt.filter(|d| d.is_finite() && *d > 0.0) {
        urgency += fd;
    }
    urgency
}

const MIN_POS: f64 = 1e-9;

fn gibbs_conductances(resistances: &[(String, f64)], eta: f64) -> Vec<(String, f64)> {
    let r_min = resistances
        .iter()
        .map(|(_, r)| *r)
        .filter(|r| r.is_finite())
        .fold(f64::INFINITY, f64::min);
    let r_min = if r_min.is_finite() { r_min } else { 0.0 };
    let weights: Vec<f64> = resistances
        .iter()
        .map(|(_, r)| {
            let diff = (r - r_min).clamp(0.0, 500.0);
            (-eta * diff).exp()
        })
        .collect();
    let sum: f64 = weights.iter().sum::<f64>().max(1e-12);
    resistances
        .iter()
        .zip(weights)
        .map(|((id, _), w)| (id.clone(), w / sum))
        .collect()
}

fn available_stocks(observations: &[Observation]) -> BTreeMap<&str, f64> {
    let mut stocks = BTreeMap::new();
    for obs in observations {
        if let Some(cap) = obs.capacity.filter(|c| c.is_finite() && *c >= 0.0) {
            stocks.insert(obs.resource.as_str(), cap);
        }
    }
    stocks
}

fn is_feasible(variant: &Variant, stocks: &BTreeMap<&str, f64>) -> bool {
    for (res, &need) in &variant.min_stock {
        if need > 0.0 && !stocks.get(res.as_str()).is_some_and(|&avail| avail >= need) {
            return false;
        }
    }
    true
}

fn min_positive_loads(feasible: &[&Variant]) -> BTreeMap<String, f64> {
    let mut mins: BTreeMap<String, f64> = BTreeMap::new();
    for v in feasible {
        for (res, belief) in &v.loads_per_unit {
            if belief.mass > 0.0 && belief.center > 0.0 {
                mins.entry(res.clone())
                    .and_modify(|cur| *cur = cur.min(belief.center))
                    .or_insert(belief.center);
            }
        }
    }
    mins
}
