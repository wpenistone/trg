use std::cmp::Ordering;

use trg::{Actuator, Claim, Decision, Dimension, Governor, Join, Observation};

fn main() {
    let actuators = [
        Actuator::new("due", "cpu", 1.0, 0.0),
        Actuator::new("hog", "cpu", 1.0, 0.0),
        Actuator::new("burn", "disk", 4.0, 0.0).couples("power", 0.5),
    ];
    let mut governor = Governor::new(actuators.clone());

    let open = [
        Observation::measured("cpu", 0.0).capacity(8.0),
        Observation::measured("disk", 0.0),
        Observation::measured("power", 0.0).capacity(8.0),
    ];
    show("quiet", &governor.decide(&open, &[], &[]));

    let floored = [
        Claim::named("due").deadline(100.0).on("due"),
        Claim::named("hog").future_saving(100.0).on("hog"),
    ];
    show("deadline floor", &governor.decide(&open, &floored, &[]));

    let bound = [
        Observation::measured("cpu", 0.0).capacity(8.0),
        Observation::measured("disk", 0.0),
        Observation::measured("power", 0.0).capacity(1.0),
    ];
    let coupling = governor.decide(&bound, &[], &[]);
    show("coupling", &coupling);
    let spent = effort(&coupling, "burn");
    governor.measure("burn", "power", spent + spent);

    let saving = [Claim::named("later").future_saving(4.0).on("hog")];
    let measured = governor.decide(&bound, &saving, &[]);
    show_explained("measured", &measured, &actuators, "hog");
    let mut unsettled = governor.clone();
    governor.settle("later", 1.0);
    show_valued(
        "settled",
        &governor.decide(&bound, &saving, &[]),
        &actuators,
        &bound,
        &saving,
        &["hog"],
    );
    unsettled.decide(&bound, &saving, &[]);
    show_released(&governor.decide(&bound, &[], &[]), &actuators);
    unsettled.decide(&bound, &[], &[]);

    let linked = [
        Claim::named("burn").on("burn"),
        Claim::named("work").visibility(4.0).on("due").after("burn"),
    ];
    show_linked(&linked, &governor.decide(&bound, &linked, &[]), &actuators);
    unsettled.decide(&bound, &linked, &[]);

    let mut held = governor.clone();
    let before_retire = held.decide(&bound, &saving, &[]);
    governor.retire("later");
    show_retired(
        &saving[0],
        &before_retire,
        &governor.decide(&bound, &saving, &[]),
        &unsettled.decide(&bound, &saving, &[]),
        &actuators,
    );
}

fn effort(decision: &Decision, actuator: &str) -> f64 {
    decision
        .efforts
        .iter()
        .find(|(id, _)| id == actuator)
        .map(|(_, value)| *value)
        .unwrap_or(0.0)
}

fn asked(decision: &Decision, actuator: &str, issued: f64) -> f64 {
    decision
        .refused
        .iter()
        .filter(|refusal| refusal.actuator == actuator)
        .map(|refusal| refusal.effort)
        .max_by(f64::total_cmp)
        .unwrap_or(issued)
}

fn show_released(decision: &Decision, actuators: &[Actuator]) {
    println!("released");
    for release in &decision.releases {
        if release.actuator == "burn" {
            let spends = actuators
                .iter()
                .find(|item| item.id == release.actuator)
                .map(|item| item.spends.as_str())
                .unwrap_or_else(|| panic!("missing actuator {}", release.actuator));
            for line in decision.explain(&release.actuator, spends).lines() {
                println!("  {line}");
            }
            continue;
        }
        let asked = asked(decision, &release.actuator, release.effort);
        if release.bound_by.is_empty() {
            println!(
                "  {} baseline {} churn {} previous {} asked {} effort {} bound_by",
                release.actuator,
                release.baseline,
                release.churn,
                release.previous,
                asked,
                release.effort,
            );
        } else {
            println!(
                "  {} baseline {} churn {} previous {} asked {} effort {} bound_by {}",
                release.actuator,
                release.baseline,
                release.churn,
                release.previous,
                asked,
                release.effort,
                release.bound_by.join(" "),
            );
        }
    }
    for coupling in &decision.couplings {
        if coupling.actuator == "burn" {
            continue;
        }
        let induced = decision
            .induced
            .get(&coupling.resource)
            .copied()
            .unwrap_or(0.0);
        println!(
            "  coupling {} {} coefficient {} product {} induced {}",
            coupling.actuator, coupling.resource, coupling.coefficient, coupling.product, induced,
        );
    }
}

fn show_linked(claims: &[Claim], decision: &Decision, actuators: &[Actuator]) {
    println!("linked");
    for claim in claims {
        if claim.after.is_empty() {
            continue;
        }
        for actuator in &claim.actuators {
            let spends = actuators
                .iter()
                .find(|item| item.id == *actuator)
                .map(|item| item.spends.as_str())
                .unwrap_or_else(|| panic!("missing actuator {actuator}"));
            for line in decision.explain(actuator, spends).lines() {
                println!("  {line}");
            }
        }
    }
}

fn show_retired(
    claim: &Claim,
    before: &Decision,
    after: &Decision,
    twin: &Decision,
    actuators: &[Actuator],
) {
    println!("retired");
    for actuator in &claim.actuators {
        let spends = actuators
            .iter()
            .find(|item| item.id == *actuator)
            .map(|item| item.spends.as_str())
            .unwrap_or_else(|| panic!("missing actuator {actuator}"));
        for line in before.explain(actuator, spends).lines() {
            println!("  {line}");
        }
        for line in after.explain(actuator, spends).lines() {
            println!("  {line}");
        }
        for line in twin.explain(actuator, spends).lines() {
            println!("  {line}");
        }
    }
}

fn show(step: &str, decision: &Decision) {
    show_valued(step, decision, &[], &[], &[], &[]);
}

fn show_explained(step: &str, decision: &Decision, actuators: &[Actuator], actuator: &str) {
    println!("{step}");
    for (id, effort) in &decision.efforts {
        if id == actuator {
            let spends = actuators
                .iter()
                .find(|item| item.id == *id)
                .map(|item| item.spends.as_str())
                .unwrap_or_else(|| panic!("missing actuator {id}"));
            for line in decision.explain(id, spends).lines() {
                println!("  {line}");
            }
        } else {
            println!("  effort {id} {effort}");
        }
    }
    show_readings(decision);
}

fn show_valued(
    step: &str,
    decision: &Decision,
    actuators: &[Actuator],
    observations: &[Observation],
    claims: &[Claim],
    valued: &[&str],
) {
    println!("{step}");
    for (actuator, effort) in &decision.efforts {
        if valued.contains(&actuator.as_str()) {
            println!(
                "  {}",
                value_line(
                    actuator,
                    actuator,
                    decision,
                    actuators,
                    observations,
                    claims,
                )
            );
        } else {
            println!("  effort {actuator} {effort}");
        }
    }
    show_readings(decision);
}

fn show_readings(decision: &Decision) {
    for (claim, factor) in &decision.links {
        println!("  links {claim} {factor}");
    }
    for (resource, center) in &decision.pressure_center {
        println!("  center {resource} {center}");
        if let Some(spread) = decision.pressure_spread.get(resource) {
            println!("  spread {resource} {spread}");
        }
    }
    for (resource, center) in &decision.cost_center {
        println!("  cost {resource} {center}");
        if let Some(spread) = decision.cost_spread.get(resource) {
            println!("  cost spread {resource} {spread}");
        }
    }
    for (claim, fidelity) in &decision.fidelity {
        println!("  fidelity {claim} {fidelity}");
    }
    for (resource, load) in &decision.induced {
        println!("  induced {resource} {load}");
    }
}

fn value_line(
    label: &str,
    actuator_id: &str,
    decision: &Decision,
    actuators: &[Actuator],
    observations: &[Observation],
    claims: &[Claim],
) -> String {
    let actuator = actuators
        .iter()
        .find(|item| item.id == actuator_id)
        .unwrap_or_else(|| panic!("missing actuator {actuator_id}"));
    let release = decision
        .releases
        .iter()
        .find(|item| item.actuator == actuator_id)
        .unwrap_or_else(|| panic!("missing release {actuator_id}"));
    let pull = competing_pull(decision, claims, actuator_id);
    let appetite = pull / (1.0 + pull.abs());
    let price = decision
        .prices
        .get(&actuator.spends)
        .and_then(|quantity| quantity.get())
        .unwrap_or_else(|| panic!("missing price for {}", actuator.spends));
    let open = 1.0 + price;
    let headroom = 1.0 / open;
    let top = stock_of(observations, &actuator.spends);
    let baseline = release.baseline;
    let span = match top {
        Some(top) if appetite >= 0.0 => (top - baseline).max(0.0),
        _ => baseline,
    };
    let target = if pull == 0.0 {
        baseline
    } else if price.is_finite() && open.partial_cmp(&0.0) != Some(Ordering::Greater) {
        if appetite > 0.0 {
            match top {
                Some(top) if top - baseline > 0.0 => top,
                Some(_) => baseline,
                None => release.previous,
            }
        } else {
            release.previous
        }
    } else {
        let headroom = if headroom.is_finite() && headroom > 0.0 {
            headroom
        } else {
            0.0
        };
        baseline + span * appetite * headroom
    };
    assert_eq!(target, release.target);
    let stepped = (release.previous + (target - release.previous) / (1.0 + release.churn)).max(0.0);
    let stock = match top {
        Some(top) => format!("top {top}"),
        None => "no stock".to_owned(),
    };
    let mut line = format!("{label} baseline {baseline} {stock}");
    if let Some((assertion, fidelity)) = scaled_assertion(decision, claims, actuator_id) {
        line.push_str(&format!(" assertion {assertion} fidelity {fidelity}"));
    }
    line.push_str(&format!(
        " pull {pull} appetite {appetite} headroom {headroom} previous {} churn {} target {target}",
        release.previous, release.churn,
    ));
    if release.effort == stepped {
        line.push_str(&format!(" issued {}", release.effort));
    } else {
        let cutting = stock_of(observations, &actuator.spends)
            .unwrap_or_else(|| panic!("{actuator_id} left the churn step without a stock"));
        line.push_str(&format!(
            " issued {stepped} cut {} stock {cutting}",
            release.effort
        ));
    }
    line
}

fn competing_pull(decision: &Decision, claims: &[Claim], actuator: &str) -> f64 {
    let mut pull = 0.0;
    for claim in claims {
        if !claim.actuators.iter().any(|id| id == actuator) {
            continue;
        }
        let unscaled: f64 = decision
            .contributions
            .iter()
            .filter(|part| {
                part.claim == claim.id
                    && part.dimension != Dimension::Deadline
                    && match claim.join {
                        Join::Any => true,
                        Join::All => part.actuator.as_deref() == Some(actuator),
                    }
            })
            .map(|part| part.amount)
            .sum();
        let factor = decision.links.get(&claim.id).copied().unwrap_or(1.0);
        pull += unscaled * factor;
    }
    pull
}

fn scaled_assertion(decision: &Decision, claims: &[Claim], actuator: &str) -> Option<(f64, f64)> {
    for claim in claims {
        if !claim.actuators.iter().any(|id| id == actuator) {
            continue;
        }
        let Some(fidelity) = decision.fidelity.get(&claim.id).copied() else {
            continue;
        };
        let Some(assertion) = claim.future_saving.get() else {
            continue;
        };
        if assertion * fidelity != assertion {
            return Some((assertion, fidelity));
        }
    }
    None
}

fn stock_of(observations: &[Observation], resource: &str) -> Option<f64> {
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
