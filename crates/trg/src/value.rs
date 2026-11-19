use std::cmp::Ordering;

use crate::world::Claim;

/// A claim field the host can still observe.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
pub enum Dimension {
    Visibility,
    Deadline,
    FreshnessRisk,
    Cancelability,
    FutureSaving,
    Breadth,
    Reusability,
    BreadthAndReusability,
    Dependency,
    Cost,
}

/// One named part of a claim's pull.
#[derive(Clone, Debug, PartialEq)]
pub struct Contribution {
    /// Claim that produced this part.
    pub claim: String,
    /// Which of the claim's questions this part came from.
    pub dimension: Dimension,
    /// This part's pull.
    pub amount: f64,
    /// Actuator receiving this share under [`crate::Join::All`]; absent under [`crate::Join::Any`].
    pub actuator: Option<String>,
}

// Competing pull from present dimensions; deadline stays separate as a floor.
pub(crate) fn contributions(claim: &Claim, fidelity: Option<f64>) -> Vec<Contribution> {
    let mut out = Vec::new();
    if let Some(seen) = claim.visibility.get() {
        push(&mut out, claim, Dimension::Visibility, seen);
    }

    // Cancelability discounts freshness when 1+cancelability > 0; non-positive stays unreduced.
    match (claim.freshness_risk.get(), claim.cancelability.get()) {
        (Some(stale), Some(can_drop))
            if (1.0 + can_drop).partial_cmp(&0.0) == Some(Ordering::Greater) =>
        {
            let kept = finite_saturated(stale / (1.0 + can_drop));
            push(&mut out, claim, Dimension::FreshnessRisk, stale);
            let delta = finite_saturated(kept - stale);
            push(&mut out, claim, Dimension::Cancelability, delta);
        }
        (Some(stale), _) => push(&mut out, claim, Dimension::FreshnessRisk, stale),
        (None, _) => {}
    }

    // Breadth and reusability scale saving multiplicatively with zero-absorption when observed.
    if let Some(asserted) = claim.future_saving.get() {
        let saved = finite_saturated(fidelity.map_or(asserted, |center| asserted * center));
        push(&mut out, claim, Dimension::FutureSaving, saved);
        let wide = claim.breadth.get().map(|w| w.max(0.0));
        let reuse = claim.reusability.get().map(|r| r.max(0.0));
        if let Some(wide) = wide {
            push(
                &mut out,
                claim,
                Dimension::Breadth,
                finite_saturated(saved * (wide - 1.0)),
            );
        }
        if let Some(reuse) = reuse {
            push(
                &mut out,
                claim,
                Dimension::Reusability,
                finite_saturated(saved * (reuse - 1.0)),
            );
        }
        if let (Some(wide), Some(reuse)) = (wide, reuse) {
            push(
                &mut out,
                claim,
                Dimension::BreadthAndReusability,
                finite_saturated(finite_saturated(saved * (wide - 1.0)) * (reuse - 1.0)),
            );
        }
    }

    if let Some(blocked) = claim.dependency.get() {
        push(&mut out, claim, Dimension::Dependency, blocked);
    }

    // Cost divides competing gross once when 1+cost > 0; non-positive stays unreduced here.
    let raw_gross: f64 = out.iter().map(|part| part.amount).sum();
    let gross = finite_saturated(raw_gross);
    if let Some(cost) = claim.cost.get()
        && (1.0 + cost).partial_cmp(&0.0) == Some(Ordering::Greater)
    {
        let net = finite_saturated(gross / (1.0 + cost));
        let reduction = net - gross;
        if reduction.is_finite() && reduction != 0.0 {
            push(&mut out, claim, Dimension::Cost, reduction);
        }
    }

    if let Some(due) = claim.deadline.get() {
        push(&mut out, claim, Dimension::Deadline, due);
    }
    out
}

pub(crate) fn net(parts: &[Contribution]) -> f64 {
    let total: f64 = parts
        .iter()
        .filter(|part| part.dimension != Dimension::Deadline)
        .map(|part| part.amount)
        .sum();
    finite_saturated(total)
}

pub(crate) fn recorded_factor(scaled: Option<f64>, factor: Option<f64>) -> Option<f64> {
    scaled?;
    factor
}

const MAX_FINITE_PULL: f64 = 1e150;

fn finite_saturated(v: f64) -> f64 {
    if v.is_finite() {
        v
    } else if v.is_nan() {
        0.0
    } else {
        v.signum() * MAX_FINITE_PULL
    }
}

fn push(out: &mut Vec<Contribution>, claim: &Claim, dimension: Dimension, amount: f64) {
    out.push(Contribution {
        claim: claim.id.clone(),
        dimension,
        amount: finite_saturated(amount),
        actuator: None,
    });
}
