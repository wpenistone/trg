use trg::{Actuator, Claim, Decision, Dimension, Governor, Observation, Outcome, Quantity};

fn effort(decision: &Decision, actuator: &str) -> f64 {
    decision
        .efforts
        .iter()
        .find(|(id, _)| id == actuator)
        .map(|(_, value)| *value)
        .expect(actuator)
}

#[test]
fn non_finite_pressure_matches_absent_and_zero_may_expand() {
    let actuator = Actuator::new("worker", "cpu", 1.25, 0.0);
    let claims = [Claim::named("work")
        .visibility(2.0)
        .deadline(1.0)
        .on("worker")];
    let run = |pressure: Quantity| {
        let mut governor = Governor::new([actuator.clone()]);
        governor.decide(
            &[Observation {
                resource: "cpu".into(),
                pressure,
                capacity: None,
                weight: None,
                burstiness: None,
            }],
            &claims,
            &[],
        )
    };
    assert_eq!(effort(&run(Quantity::absent()), "worker"), 1.25);
    assert_eq!(effort(&run(Quantity::measured(f64::NAN)), "worker"), 1.25);
    assert!(effort(&run(Quantity::measured(0.0)), "worker") > 1.25);
    assert_eq!(
        Quantity::measured(0.0).provenance(),
        trg::Provenance::Measured
    );
    assert_ne!(Quantity::measured(0.0), Quantity::absent());
}

#[test]
fn absent_breadth_is_not_measured_zero() {
    let (open_effort, open_parts, open_breadth) = saving(None);
    let (zero_effort, zero_parts, zero_breadth) = saving(Some(0.0));
    assert!(open_effort > 1.0);
    assert_eq!(zero_effort, 1.0);
    assert!(open_breadth.is_none());
    assert_eq!(zero_breadth, Some(0.0));
    assert!(
        open_parts
            .iter()
            .all(|part| part.dimension != Dimension::Breadth)
    );
    assert!(
        zero_parts
            .iter()
            .any(|part| part.dimension == Dimension::Breadth && part.amount == -2.0)
    );
}

fn saving(breadth: Option<f64>) -> (f64, Vec<trg::Contribution>, Option<f64>) {
    let mut governor = Governor::new([Actuator::new("worker", "cpu", 1.0, 0.0)]);
    let mut claim = Claim::named("later").on("worker").future_saving(2.0);
    if let Some(breadth) = breadth {
        claim = claim.breadth(breadth);
    }
    let decision = governor.decide(&[Observation::measured("cpu", 0.0)], &[claim], &[]);
    (
        effort(&decision, "worker"),
        decision.contributions,
        decision.breadth.get("later").copied(),
    )
}

#[test]
fn cost_reduction_is_its_own_contribution() {
    let mut governor = Governor::new([Actuator::new("worker", "cpu", 1.0, 0.0)]);
    let decision = governor.decide(
        &[Observation::measured("cpu", 0.0)],
        &[Claim::named("job").on("worker").visibility(4.0).cost(1.0)],
        &[],
    );
    let cost = decision
        .contributions
        .iter()
        .find(|part| part.dimension == Dimension::Cost)
        .expect("cost");
    assert_eq!(cost.amount, 2.0 - 4.0);
    assert_eq!(decision.cost.get("job"), Some(&1.0));
    let net: f64 = decision.contributions.iter().map(|part| part.amount).sum();
    assert_eq!(net, 2.0);
}

fn release<'a>(decision: &'a Decision, actuator: &str) -> &'a trg::Release {
    decision
        .releases
        .iter()
        .find(|item| item.actuator == actuator)
        .unwrap_or_else(|| panic!("missing release for {actuator}"))
}

fn price(decision: &Decision, resource: &str) -> f64 {
    decision
        .prices
        .get(resource)
        .and_then(|quantity| quantity.get())
        .unwrap_or_else(|| panic!("missing price for {resource}"))
}

#[test]
fn larger_pull_does_not_lower_the_target_and_larger_price_does_not_raise_it() {
    let stock = 8.0;
    let at = |pull: f64, pressure: f64| {
        let mut governor = Governor::new([Actuator::new("worker", "cpu", 1.0, 3.0)]);
        governor.decide(
            &[Observation::measured("cpu", pressure).capacity(stock)],
            &[Claim::named("work").visibility(pull).on("worker")],
            &[],
        )
    };

    let modest = at(1.0, 0.5);
    let richer = at(4.0, 0.5);
    let modest_release = release(&modest, "worker");
    let richer_release = release(&richer, "worker");
    assert_eq!(modest_release.previous, richer_release.previous);
    assert_eq!(price(&modest, "cpu"), price(&richer, "cpu"));
    assert!(richer_release.target > modest_release.target);
    assert!(effort(&richer, "worker") > effort(&modest, "worker"));

    let cheap = at(1.0, 0.5);
    let dear = at(1.0, 2.0);
    let cheap_release = release(&cheap, "worker");
    let dear_release = release(&dear, "worker");
    assert_eq!(cheap_release.previous, dear_release.previous);
    assert!(price(&dear, "cpu") > price(&cheap, "cpu"));
    assert!(dear_release.target < cheap_release.target);
    assert!(effort(&dear, "worker") < effort(&cheap, "worker"));
}

#[test]
fn targets_for_price_one_and_one_thousandth_stay_inside_the_headroom_bound() {
    let baseline: f64 = 1.0;
    let stock: f64 = 8.0;
    let pull: f64 = 1.0;
    // span is the open room above the baseline when the stock is the top.
    // appetite is pull / (1 + |pull|). headroom is 1 / (1 + price).
    // The target is baseline + span * appetite * headroom.
    // |d(headroom)/d(price)| = 1 / (1 + price)^2, steepest at the lower price,
    // so the targets differ by less than the price gap times that slope
    // times span * appetite. The slope is not a cutoff stored in the kernel.
    let span = (stock - baseline).max(0.0);
    let appetite = pull / (1.0 + pull.abs());
    let at = |cost: f64| {
        let mut governor = Governor::new([Actuator::new("worker", "cpu", baseline, 0.0)]);
        governor.report(Outcome::measured("worker", cost));
        governor.decide(
            &[Observation::measured("cpu", 0.0).capacity(stock)],
            &[Claim::named("work").visibility(pull).on("worker")],
            &[],
        )
    };
    let low = at(1.0);
    let high = at(1.001);
    let price_low = price(&low, "cpu");
    let price_high = price(&high, "cpu");
    assert_eq!(price_low, 1.0);
    assert_eq!(price_high, 1.001);
    let gap = price_high - price_low;
    let headroom_slope = 1.0 / ((1.0 + price_low) * (1.0 + price_low));
    let bound = gap * span * appetite * headroom_slope;
    let moved = (release(&high, "worker").target - release(&low, "worker").target).abs();
    assert!(moved > 0.0);
    assert!(moved < bound);
}

#[test]
fn a_higher_reported_unit_cost_does_not_raise_the_next_target() {
    let seen = [Observation::measured("cpu", 0.4).capacity(8.0)];
    let claims = [Claim::named("work").visibility(1.5).on("worker")];
    let after = |cost: f64| {
        let mut governor = Governor::new([Actuator::new("worker", "cpu", 1.0, 0.0)]);
        governor.report(Outcome::measured("worker", cost));
        governor.decide(&seen, &claims, &[])
    };
    let low = after(1.0);
    let high = after(4.0);
    assert!(!low.cost_spread.contains_key("cpu"));
    assert!(!high.cost_spread.contains_key("cpu"));
    assert_eq!(low.cost_center.get("cpu"), Some(&1.0));
    assert_eq!(high.cost_center.get("cpu"), Some(&4.0));
    assert!(release(&high, "worker").target < release(&low, "worker").target);
}
