use trg::{Actuator, Cap, Claim, Decision, Governor, Observation};

fn kinds(decision: &Decision) -> Vec<&str> {
    decision
        .refused
        .iter()
        .map(|refusal| refusal.constraint.as_str())
        .collect()
}

#[test]
fn encoded_decision_parses_to_the_same_record() {
    let mut governor = Governor::new([
        Actuator::new("cache", "memory", 1.0, 0.0),
        Actuator::new("worker", "cpu", 1.0, 0.0),
    ]);
    let decision = governor.decide(
        &[
            Observation::measured("cpu", 0.5),
            Observation::measured("memory", 0.25),
        ],
        &[Claim::named("warm")
            .visibility(1.0)
            .deadline(1.0)
            .on("cache")],
        &[
            Cap::new("rss_ceiling", "cache", 0.5),
            Cap::new("budget", "cache", 0.3),
        ],
    );
    assert!(!decision.bound_by.is_empty());
    assert!(!decision.refused.is_empty());

    let line = decision.encode();
    assert!(!line.contains('\n'));
    assert_eq!(line, decision.encode());
    let parsed = Decision::parse(&line).expect("line");
    assert_eq!(parsed.efforts, decision.efforts);
    assert_eq!(parsed.prices, decision.prices);
    assert_eq!(parsed.bound_by, decision.bound_by);
    assert_eq!(kinds(&parsed), kinds(&decision));
    assert_eq!(parsed.encode(), line);
}

#[test]
fn a_stocked_pull_of_four_prints_the_issued_effort_and_the_stored_target() {
    let baseline = 1.0;
    let stock = 8.0;
    let seen_price = 0.0;
    let churn = 0.0;
    let mut governor = Governor::new([Actuator::new("hog", "cpu", baseline, churn)]);
    let decision = governor.decide(
        &[Observation::measured("cpu", seen_price).capacity(stock)],
        &[Claim::named("later").future_saving(4.0).on("hog")],
        &[],
    );
    let issued = decision
        .efforts
        .iter()
        .find(|(id, _)| id == "hog")
        .map(|(_, effort)| *effort)
        .expect("hog");
    let target = decision
        .releases
        .iter()
        .find(|item| item.actuator == "hog")
        .map(|item| item.target)
        .expect("hog");
    let text = decision.explain("hog", "cpu");
    assert!(text.contains(&format!("{issued:?}")));
    assert!(text.contains(&format!("{target:?}")));
    for part in &decision.contributions {
        assert!(text.contains(&format!("{:?}", part.amount)));
        assert!(text.contains(&format!("{:?}", part.dimension)));
    }
}

#[test]
fn a_power_cut_prints_the_stored_issued_effort_the_asked_effort_and_the_binding_name() {
    let baseline = 4.0;
    let churn = 0.0;
    let coefficient = 1.25;
    let stock = 1.0;
    let mut governor = Governor::new([
        Actuator::new("burn", "disk", baseline, churn).couples("power", coefficient)
    ]);
    let decision = governor.decide(
        &[
            Observation::measured("disk", 0.0),
            Observation::measured("power", 0.0).capacity(stock),
        ],
        &[],
        &[],
    );
    let issued = decision
        .efforts
        .iter()
        .find(|(id, _)| id == "burn")
        .map(|(_, effort)| *effort)
        .expect("burn");
    let asked = decision
        .refused
        .iter()
        .find(|refusal| refusal.actuator == "burn")
        .map(|refusal| refusal.effort)
        .expect("asked");
    let binding = decision
        .releases
        .iter()
        .find(|item| item.actuator == "burn")
        .and_then(|item| item.bound_by.first())
        .expect("binding");
    let text = decision.explain("burn", "disk");
    assert!(text.contains(&format!("{issued:?}")));
    assert!(text.contains(&format!("{asked:?}")));
    assert!(text.contains(binding));
}
