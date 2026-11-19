use std::fmt;

use crate::decide::{ChangeHint, Decision};
use crate::value::Dimension;

/// Structured explanation for why an actuator received its issued effort.
#[derive(Clone, Debug, PartialEq)]
pub enum Reason {
    /// A hard [`crate::Cap`] refused higher effort.
    CapBound {
        constraint: String,
        asked: f64,
        issued: f64,
    },
    /// A shared finite stock constraint throttled this actuator via KKT shadow price.
    StockBound {
        resource: String,
        shadow_price: f64,
        scale: f64,
    },
    /// Interactive focus debt cut this non-focused actuator.
    FocusCut { debt: f64, asked: f64, issued: f64 },
    /// Allocated share fell below the actuator's minimum viable quantum and was shed to zero.
    QuantumShed { asked: f64 },
    /// Negative step was clamped at the zero effort floor.
    EffortFloor,
    /// Spent resource had no pressure observation so pull stayed at baseline.
    UnpricedResource { resource: String },
    /// Elevated resource price held back part of this actuator's pull span.
    HighPrice {
        resource: String,
        price: f64,
        unbought: f64,
    },
    /// Active deadline or SLO pressure floored this actuator's effort.
    SloPressure { claim: String, ratio: f64 },
    /// Actuator churn or Nyquist damping slowed movement from `previous` toward `target`.
    ChurnDamped {
        previous: f64,
        target: f64,
        issued: f64,
    },
    /// Actuator ran unconstrained at its target effort.
    Nominal,
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CapBound {
                constraint,
                asked,
                issued,
            } => write!(f, "cap `{constraint}` cut effort {asked:.3} -> {issued:.3}"),
            Self::StockBound {
                resource,
                shadow_price,
                scale,
            } => write!(
                f,
                "stock `{resource}` bound (lambda={shadow_price:.3}, scale={scale:.3})"
            ),
            Self::FocusCut {
                debt,
                asked,
                issued,
            } => write!(
                f,
                "focus_debt={debt:.3} cut effort {asked:.3} -> {issued:.3}"
            ),
            Self::QuantumShed { asked } => {
                write!(f, "quantum shed sub-viable ask {asked:.3} -> 0")
            }
            Self::EffortFloor => write!(f, "clamped at zero effort floor"),
            Self::UnpricedResource { resource } => {
                write!(f, "resource `{resource}` unobserved; held at baseline")
            }
            Self::HighPrice {
                resource,
                price,
                unbought,
            } => write!(
                f,
                "price `{resource}`={price:.3} held back {unbought:.3} effort"
            ),
            Self::SloPressure { claim, ratio } => {
                write!(f, "claim `{claim}` deadline/SLO pressure={ratio:.3}")
            }
            Self::ChurnDamped {
                previous,
                target,
                issued,
            } => write!(
                f,
                "churn damped {previous:.3} -> {issued:.3} (target {target:.3})"
            ),
            Self::Nominal => write!(f, "nominal (unconstrained)"),
        }
    }
}

impl Decision {
    /// Structured list of reasons explaining the effort issued to `actuator`.
    pub fn reasons(&self, actuator: &str) -> Vec<Reason> {
        let Some(release) = self.release_of(actuator) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        let issued = release.effort;

        for name in &release.bound_by {
            let asked = self
                .refused
                .iter()
                .find(|r| r.actuator == actuator && r.constraint == *name)
                .map(|r| r.effort)
                .unwrap_or(release.target);
            if name == "focus_debt" {
                out.push(Reason::FocusCut {
                    debt: self.focus_debt.unwrap_or(0.0),
                    asked,
                    issued,
                });
            } else if name == "quantum" {
                out.push(Reason::QuantumShed { asked });
            } else if name == "effort_floor" {
                out.push(Reason::EffortFloor);
            } else if let Some(&shadow_price) = self.shadow_prices.get(name) {
                let scale = self.scales.get(name).copied().unwrap_or(1.0);
                out.push(Reason::StockBound {
                    resource: name.clone(),
                    shadow_price,
                    scale,
                });
            } else {
                out.push(Reason::CapBound {
                    constraint: name.clone(),
                    asked,
                    issued,
                });
            }
        }

        if release.price.is_none() {
            for hint in &self.would_change_if {
                if let ChangeHint::ObservePressure { resource } = hint {
                    out.push(Reason::UnpricedResource {
                        resource: resource.clone(),
                    });
                }
            }
        } else if let (Some(price), Some(unbought)) = (release.price, release.unbought)
            && price > 0.0
            && unbought > 1e-9
        {
            let resource = self
                .prices
                .iter()
                .find(|(_, q)| q.get() == Some(price))
                .map(|(r, _)| r.clone())
                .unwrap_or_else(|| String::from("resource"));
            out.push(Reason::HighPrice {
                resource,
                price,
                unbought,
            });
        }

        for part in &self.contributions {
            let matches_act = part.actuator.as_deref().is_none_or(|a| a == actuator);
            if matches_act && part.dimension == Dimension::Deadline && part.amount > 0.0 {
                out.push(Reason::SloPressure {
                    claim: part.claim.clone(),
                    ratio: part.amount,
                });
            }
        }

        if release.bound_by.is_empty() && (release.target - issued).abs() > 1e-9 {
            out.push(Reason::ChurnDamped {
                previous: release.previous,
                target: release.target,
                issued,
            });
        }

        if out.is_empty() {
            out.push(Reason::Nominal);
        }
        out
    }
}
