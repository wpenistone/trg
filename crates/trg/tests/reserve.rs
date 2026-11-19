use trg::{Actuator, Claim, Decision, Governor, Observation};

fn effort(decision: &Decision, actuator: &str) -> f64 {
    decision
        .efforts
        .iter()
        .find(|(id, _)| id == actuator)
        .map(|(_, value)| *value)
        .expect(actuator)
}

fn line<'a>(decision: &'a Decision, actuator: &str) -> &'a trg::Release {
    decision
        .releases
        .iter()
        .find(|item| item.actuator == actuator)
        .expect(actuator)
}

#[test]
fn the_price_records_the_span_it_did_not_buy() {
    let mut governor = Governor::new([Actuator::new("worker", "cpu", 1.0, 0.0)]);
    let decision = governor.decide(
        &[Observation::measured("cpu", 3.0)],
        &[Claim::named("open").visibility(1.0).on("worker")],
        &[],
    );
    let release = line(&decision, "worker");
    assert_eq!(release.price, Some(15.0));
    assert_eq!(release.appetite, Some(0.5));
    let unbought = release.unbought.expect("priced pull");
    assert!((unbought - 0.5 * 15.0 / 16.0).abs() < 1e-12);
    assert!((effort(&decision, "worker") - (1.0 + 0.5 / 16.0)).abs() < 1e-12);
}

#[test]
fn a_zero_price_records_that_nothing_was_held_back() {
    let mut governor = Governor::new([Actuator::new("worker", "cpu", 1.0, 0.0)]);
    let decision = governor.decide(
        &[Observation::measured("cpu", 0.0)],
        &[Claim::named("open").visibility(1.0).on("worker")],
        &[],
    );
    let release = line(&decision, "worker");
    assert_eq!(release.price, Some(0.0));
    assert_eq!(release.appetite, Some(0.5));
    assert_eq!(release.unbought, Some(0.0));
    assert_eq!(effort(&decision, "worker"), 1.5);
}

#[test]
fn fill_shrinks_growth_and_leaves_the_shared_price() {
    let claim = [Claim::named("keep").future_saving(4.0).on("cache")];
    let observed = [Observation::measured("memory", 0.0)];
    let appetite = 4.0 / 5.0;
    let mut plain = Governor::new([Actuator::new("cache", "memory", 1.0, 0.0)]);
    let mut stock =
        Governor::new([Actuator::new("cache", "memory", 1.0, 0.0).stores(1.0, 0.0, 0.0)]);
    let open = plain.decide(&observed, &claim, &[]);
    let filled = stock.decide(&observed, &claim, &[]);
    assert_eq!(effort(&open, "cache"), 1.0 + appetite);
    assert_eq!(effort(&filled, "cache"), 1.0 + appetite * 0.5);
    assert_eq!(line(&filled, "cache").price, Some(0.0));
    assert_eq!(line(&open, "cache").unbought, Some(0.0));
    assert_eq!(line(&filled, "cache").unbought, Some(appetite * 0.5));
}

#[test]
fn hold_raises_a_measured_price_and_absent_pressure_stays_absent() {
    let observed = [Observation::measured("memory", 0.0)];
    let claims = [Claim::named("look").visibility(1.0).on("search")];
    let mut plain = Governor::new([
        Actuator::new("search", "memory", 1.0, 0.0),
        Actuator::new("cache", "memory", 1.0, 0.0),
    ]);
    let mut held = Governor::new([
        Actuator::new("search", "memory", 1.0, 0.0),
        Actuator::new("cache", "memory", 1.0, 0.0).stores(0.0, 1.0, 0.0),
    ]);
    let before = plain.decide(&observed, &claims, &[]);
    let after = held.decide(&observed, &claims, &[]);
    assert_eq!(line(&before, "search").price, Some(0.0));
    assert_eq!(line(&after, "search").price, Some(1.0));
    assert_eq!(line(&after, "cache").price, Some(1.0));
    assert_eq!(effort(&after, "search"), 1.25);
    assert!(effort(&after, "search") < effort(&before, "search"));

    let mut quiet =
        Governor::new([Actuator::new("cache", "memory", 4.0, 0.0).stores(0.0, 5.0, 0.0)]);
    let decision = quiet.decide(&[], &[], &[]);
    assert!(decision.prices.is_empty());
    assert_eq!(effort(&decision, "cache"), 4.0);
    assert!(line(&decision, "cache").price.is_none());
}

#[test]
fn destroy_slows_a_drop_and_a_rejected_store_stays_a_flow() {
    let observed = [Observation::measured("memory", 0.0)];
    let claim = [Claim::named("keep").future_saving(4.0).on("cache")];
    let appetite = 4.0 / 5.0;
    let mut stock =
        Governor::new([Actuator::new("cache", "memory", 1.0, 0.0).stores(0.0, 0.0, 1.0)]);
    let grown = stock.decide(&observed, &claim, &[]);
    assert_eq!(effort(&grown, "cache"), 1.0 + appetite);
    let shrunk = stock.decide(&observed, &[], &[]);
    let previous = 1.0 + appetite;
    assert_eq!(effort(&shrunk, "cache"), previous + (1.0 - previous) / 2.0);

    let mut flow = Governor::new([Actuator::new("cache", "memory", 1.0, 0.0)]);
    let mut zeros =
        Governor::new([Actuator::new("cache", "memory", 1.0, 0.0).stores(0.0, 0.0, 0.0)]);
    let mut rejected =
        Governor::new([Actuator::new("cache", "memory", 1.0, 0.0).stores(-1.0, 0.0, 0.0)]);
    let plain = flow.decide(&observed, &claim, &[]);
    let free = zeros.decide(&observed, &claim, &[]);
    let kept = rejected.decide(&observed, &claim, &[]);
    assert_eq!(plain.efforts, free.efforts);
    assert_eq!(plain.prices, free.prices);
    assert_eq!(plain.efforts, kept.efforts);
}

#[test]
fn late_matches_a_deadline_and_does_not_invent_a_pull() {
    let observed = [Observation::measured("cpu", 0.0)];
    let mut measured = Governor::new([Actuator::new("search", "cpu", 1.0, 0.0)]);
    let mut named = Governor::new([Actuator::new("search", "cpu", 1.0, 0.0)]);
    let left = measured.decide(
        &observed,
        &[Claim::named("due").late(1.0).on("search")],
        &[],
    );
    let right = named.decide(
        &observed,
        &[Claim::named("due").deadline(1.0).on("search")],
        &[],
    );
    assert_eq!(left, right);
    assert_eq!(effort(&left, "search"), 1.5);
    let release = line(&left, "search");
    assert_eq!(release.price, Some(0.0));
    assert!(release.appetite.is_none());
    assert!(release.unbought.is_none());
}
