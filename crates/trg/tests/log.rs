use trg::{
    Actuator, Cap, Claim, Decision, Dimension, Governor, Join, Log, Observation, Outcome, Quantity,
};

#[test]
fn parsed_log_replays_two_decisions_around_a_report() {
    let actuators = [Actuator::new("cache", "memory", 1.0, 0.5)];
    let observations = [Observation::measured("memory", 0.5)];
    let claims = [Claim::named("warm").visibility(1.0).on("cache")];
    let caps = [Cap::new("rss_ceiling", "cache", 0.4)];

    let mut governor = Governor::new(actuators.clone());
    let mut log = Log::new();
    log.decide(&observations, &claims, &caps);
    let first = governor.decide(&observations, &claims, &caps);
    log.report("cache", 30.0);
    governor.report(Outcome::measured("cache", 30.0));
    log.decide(&observations, &claims, &caps);
    let second = governor.decide(&observations, &claims, &caps);
    // The ceiling sits under the baseline, so both decides are cut to it.
    // A price no longer aims the target below that baseline.
    assert_eq!(first.efforts, [("cache".to_owned(), 0.4)]);
    assert_eq!(second.efforts, first.efforts);
    assert_ne!(first.prices, second.prices);

    let text = log.encode();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0], lines[2]);
    assert!(lines[1].starts_with("report "));

    let parsed = Log::parse(&text).expect("log");
    assert_eq!(parsed, log);
    assert_eq!(parsed.encode(), text);
    let mut fresh = Governor::new(actuators);
    assert_eq!(parsed.replay(&mut fresh), vec![first, second]);
}

#[test]
fn parsed_log_keeps_all_join_distinct_from_any() {
    let all = round_trip(Join::All, &["worker", "cache"], None);
    let any = round_trip(Join::Any, &["worker", "cache"], None);
    assert_ne!(all, any);
}

#[test]
fn parsed_log_keeps_absent_breadth_distinct_from_measured_zero() {
    let absent = round_trip(Join::Any, &["worker"], None);
    let measured_zero = round_trip(Join::Any, &["worker"], Some(0.0));
    assert_ne!(absent.contributions, measured_zero.contributions);
}

#[test]
fn parsed_log_replay_ignores_actuator_order() {
    let forward = round_trip(Join::All, &["worker", "cache"], None);
    let backward = round_trip(Join::All, &["cache", "worker"], None);
    assert_eq!(forward, backward);
}

#[test]
fn parsed_log_replays_a_decide_that_scales() {
    let actuators = [
        Actuator::new("wide", "cpu", 4.0, 0.0),
        Actuator::new("narrow", "cpu", 2.0, 0.0),
    ];
    let observations = [Observation::measured("cpu", 0.0).capacity(3.0)];
    let claims = [Claim::named("job")
        .visibility(1.0)
        .on("wide")
        .on("narrow")
        .join(Join::All)];
    let caps = [Cap::new("wide_ceiling", "wide", 1.5)];

    let mut log = Log::new();
    log.decide(&observations, &claims, &caps);
    let mut live = Governor::new(actuators.clone());
    let decision = live.decide(&observations, &claims, &caps);
    let scale = *decision.scales.get("cpu").expect("cpu scale");
    assert!(scale < 1.0);
    assert!(decision.bound_by.iter().any(|id| id == "wide_ceiling"));
    assert!(
        decision
            .refused
            .iter()
            .any(|refusal| { refusal.actuator == "wide" && refusal.constraint == "wide_ceiling" })
    );

    let text = log.encode();
    assert!(text.contains("join=all"));
    assert!(text.contains("wide_ceiling"));
    assert!(text.contains("capacity=3.0"));
    let parsed = Log::parse(&text).expect("log");
    assert_eq!(parsed, log);
    assert_eq!(parsed.encode(), text);
    let mut fresh = Governor::new(actuators);
    assert_eq!(parsed.replay(&mut fresh), vec![decision]);
}

#[test]
fn parsed_log_replays_a_spread_affected_decide() {
    let actuators = [Actuator::new("worker", "cpu", 1.0, 0.4)];
    let claims = [Claim::named("open").visibility(4.0).on("worker")];
    let first_obs = [Observation::measured("cpu", 0.0)];
    let second_obs = [Observation::measured("cpu", 0.5)];

    let mut log = Log::new();
    let mut live = Governor::new(actuators.clone());
    log.decide(&first_obs, &claims, &[]);
    let first = live.decide(&first_obs, &claims, &[]);
    log.report("worker", 0.0);
    live.report(Outcome::measured("worker", 0.0));
    log.report("worker", 0.5);
    live.report(Outcome::measured("worker", 0.5));
    log.decide(&second_obs, &claims, &[]);
    let second = live.decide(&second_obs, &claims, &[]);

    let center = 0.0_f64.midpoint(0.5);
    let spread = (0.5 - center).abs();
    let sigma = spread * 1.253_314_137_315_500_2;
    let centers = 2.0 * center + center * center + center;
    let expected = trg::pigouvian_with_spread(center, sigma, 1.0) + center + sigma;
    assert!(price_of(&second, "cpu") > centers);
    assert!((price_of(&second, "cpu") - expected).abs() < 1e-12);

    let text = log.encode();
    let parsed = Log::parse(&text).expect("log");
    assert_eq!(parsed, log);
    assert_eq!(parsed.encode(), text);
    let mut fresh = Governor::new(actuators);
    assert_eq!(parsed.replay(&mut fresh), vec![first, second]);
}

#[test]
fn parsed_log_replays_a_followed_level() {
    let actuators = [Actuator::new("worker", "cpu", 1.0, 0.0)];
    let claims = [Claim::named("open").visibility(4.0).on("worker")];
    let calm = [Observation::measured("cpu", 0.0)];
    let moved = [Observation::measured("cpu", 1.0)];

    let mut log = Log::new();
    let mut live = Governor::new(actuators.clone());
    let mut decisions = Vec::new();
    for observation in [&calm, &calm, &moved, &moved] {
        log.decide(observation, &claims, &[]);
        decisions.push(live.decide(observation, &claims, &[]));
    }
    for cost in [0.0, 0.0, 1.0, 1.0] {
        log.report("worker", cost);
        live.report(Outcome::measured("worker", cost));
    }
    log.decide(&moved, &claims, &[]);
    decisions.push(live.decide(&moved, &claims, &[]));
    assert!(price_of(&decisions[3], "cpu") > price_of(&decisions[2], "cpu"));
    assert!(price_of(&decisions[4], "cpu") > price_of(&decisions[3], "cpu"));

    let text = log.encode();
    assert!(
        text.lines()
            .all(|line| line.starts_with("decide ") || line.starts_with("report "))
    );
    let parsed = Log::parse(&text).expect("log");
    assert_eq!(parsed, log);
    assert_eq!(parsed.encode(), text);
    let mut fresh = Governor::new(actuators);
    assert_eq!(parsed.replay(&mut fresh), decisions);
}

#[test]
fn parsed_log_replays_a_floor_affected_decide() {
    let baseline = 1.0;
    let capacity = 8.0;
    let deadline = 100.0;
    let actuators = [
        Actuator::new("due", "cpu", baseline, 0.0),
        Actuator::new("hog", "cpu", baseline, 0.0),
    ];
    let observations = [Observation::measured("cpu", 0.0).capacity(capacity)];
    let claims = [
        Claim::named("due").deadline(deadline).cost(1.0).on("due"),
        Claim::named("hog").future_saving(100.0).on("hog"),
    ];

    let mut log = Log::new();
    log.decide(&observations, &claims, &[]);
    let mut live = Governor::new(actuators.clone());
    let decision = live.decide(&observations, &claims, &[]);
    let weighed = deadline / (1.0 + 1.0);
    let appetite = weighed / (1.0 + weighed);
    let floor = baseline + (capacity - baseline) * appetite;
    assert_eq!(effort_of(&decision, "due"), floor);
    assert!(floor > baseline * (1.0 + 1.0));
    assert!(effort_of(&decision, "hog") < effort_of(&decision, "due"));

    let text = log.encode();
    assert!(text.contains("deadline=measured/100.0"));
    assert!(text.contains("cost=measured/1.0"));
    assert!(text.contains("capacity=8.0"));
    let parsed = Log::parse(&text).expect("log");
    assert_eq!(parsed, log);
    assert_eq!(parsed.encode(), text);
    let mut fresh = Governor::new(actuators);
    assert_eq!(parsed.replay(&mut fresh), vec![decision]);
}

#[test]
fn parsed_log_replays_a_coupling_bound_decide() {
    let actuators = vec![Actuator::new("burn", "cpu", 4.0, 0.0).couples("power", 0.5)];
    let observations = [
        Observation::measured("cpu", 0.0).capacity(8.0),
        Observation::measured("power", 0.0).capacity(1.0),
    ];

    let mut log = Log::new();
    log.decide(&observations, &[], &[]);
    let mut live = Governor::new(actuators.clone());
    let decision = live.decide(&observations, &[], &[]);
    assert_eq!(effort_of(&decision, "burn"), 2.0);
    assert_eq!(decision.induced.get("power"), Some(&1.0));
    assert!(decision.bound_by.iter().any(|id| id == "power"));

    let text = log.encode();
    assert!(text.starts_with("decide "));
    assert!(!text.contains("coupling"));
    let parsed = Log::parse(&text).expect("log");
    assert_eq!(parsed, log);
    assert_eq!(parsed.encode(), text);
    let mut fresh = Governor::new(actuators);
    assert_eq!(parsed.replay(&mut fresh), vec![decision.clone()]);

    let mut bare = Governor::new([Actuator::new("burn", "cpu", 4.0, 0.0)]);
    assert_ne!(parsed.replay(&mut bare), vec![decision]);
}

#[test]
fn parsed_log_replays_decide_settle_decide_and_keeps_the_assertion() {
    let actuators = [Actuator::new("worker", "cpu", 1.0, 0.0)];
    let seen = [Observation::measured("cpu", 0.2)];
    let claimed = [Claim::named("later").future_saving(4.0).on("worker")];
    let inflated = [Claim::named("later").future_saving(40.0).on("worker")];

    let mut log = Log::new();
    let mut live = Governor::new(actuators.clone());
    log.decide(&seen, &claimed, &[]);
    let first = live.decide(&seen, &claimed, &[]);
    let probed = live.counterfactual(&seen, &inflated, &[]);
    assert!(effort_of(&probed, "worker") > effort_of(&first, "worker"));
    log.settle("later", 4.0);
    live.settle("later", 4.0);
    log.decide(&seen, &claimed, &[]);
    let second = live.decide(&seen, &claimed, &[]);

    let mut twin = Governor::new(actuators.clone());
    twin.decide(&seen, &claimed, &[]);
    twin.settle("later", 4.0);
    let matched = twin.decide(&seen, &claimed, &[]);
    assert_eq!(second.efforts, matched.efforts);
    assert_eq!(second.fidelity.get("later"), Some(&1.0));
    assert_eq!(matched.fidelity.get("later"), Some(&1.0));

    let mut replaced = Governor::new(actuators.clone());
    replaced.decide(&seen, &inflated, &[]);
    replaced.settle("later", 4.0);
    let shrunk = replaced.decide(&seen, &claimed, &[]);
    assert!(effort_of(&second, "worker") > effort_of(&shrunk, "worker"));

    let mut held = Governor::new(actuators.clone());
    let mut held_twin = Governor::new(actuators.clone());
    held.decide(&seen, &claimed, &[]);
    held_twin.decide(&seen, &claimed, &[]);
    held.settle("later", 0.0);
    held_twin.settle("later", 0.0);
    held.counterfactual(&seen, &inflated, &[]);
    held.settle("later", 4.0);
    held_twin.settle("later", 4.0);
    let kept = held.decide(&seen, &claimed, &[]);
    let kept_twin = held_twin.decide(&seen, &claimed, &[]);
    assert_eq!(kept.efforts, kept_twin.efforts);
    assert_eq!(kept.fidelity, kept_twin.fidelity);

    let mut shadowed = Governor::new(actuators.clone());
    shadowed.counterfactual(&seen, &claimed, &[]);
    shadowed.settle("later", 0.0);
    let unseen = shadowed.decide(&seen, &claimed, &[]);
    let mut open = Governor::new(actuators.clone());
    let fresh = open.decide(&seen, &claimed, &[]);
    assert_eq!(effort_of(&unseen, "worker"), effort_of(&fresh, "worker"));
    assert!(unseen.fidelity.is_empty());

    let text = log.encode();
    assert!(text.contains("settle later=4.0\n"));
    let parsed = Log::parse(&text).expect("log");
    assert_eq!(parsed, log);
    assert_eq!(parsed.encode(), text);
    let mut replayed = Governor::new(actuators);
    assert_eq!(parsed.replay(&mut replayed), vec![first, second]);
}

#[test]
fn parsed_log_replays_decide_measure_decide() {
    let actuators = [Actuator::new("burn", "cpu", 4.0, 0.0).couples("power", 0.5)];
    let seen = [
        Observation::measured("cpu", 0.0).capacity(8.0),
        Observation::measured("power", 0.0).capacity(1.0),
    ];
    let mut log = Log::new();
    let mut live = Governor::new(actuators.clone());
    log.decide(&seen, &[], &[]);
    let first = live.decide(&seen, &[], &[]);
    log.measure("burn", "power", 2.0);
    live.measure("burn", "power", 2.0);
    log.decide(&seen, &[], &[]);
    let second = live.decide(&seen, &[], &[]);
    assert!(effort_of(&second, "burn") < effort_of(&first, "burn"));

    let text = log.encode();
    assert!(text.contains("measure burn power=2.0\n"));
    let parsed = Log::parse(&text).expect("log");
    assert_eq!(parsed, log);
    assert_eq!(parsed.encode(), text);
    let mut fresh = Governor::new(actuators);
    assert_eq!(parsed.replay(&mut fresh), vec![first, second]);

    let legacy = Log::parse("settle later=4.0\n").expect("legacy settle");
    assert_eq!(legacy.encode(), "settle later=4.0\n");
}

#[test]
fn replay_of_the_downward_issued_effort_measurement_matches_the_next_induced_load() {
    let baseline: f64 = 4.0;
    let saving: f64 = -4.0;
    let seeded = -0.5;
    let pressure = 0.0;
    let appetite = saving / (1.0 + saving.abs());
    let headroom = 1.0 / (1.0 + pressure);
    // Baseline 4 and saving -4. The downward issue is 0.8 in exact arithmetic.
    let issued = baseline + baseline * appetite * headroom;
    assert_eq!(issued, 4.0 + 4.0 * (-4.0 / 5.0));
    assert_ne!(issued, baseline);
    let induced = -issued;
    assert_eq!(induced / issued, -1.0);
    let center = -0.5 + (-1.0 - -0.5) / 2.0;

    let actuators = [Actuator::new("burn", "cpu", baseline, 0.0).couples("power", seeded)];
    let seen = [
        Observation::measured("cpu", pressure),
        Observation::measured("power", pressure),
    ];
    let claims = [Claim::named("later").future_saving(saving).on("burn")];
    let mut log = Log::new();
    let mut live = Governor::new(actuators.clone());
    log.decide(&seen, &claims, &[]);
    let first = live.decide(&seen, &claims, &[]);
    assert_eq!(effort_of(&first, "burn"), issued);
    log.measure("burn", "power", induced);
    live.measure("burn", "power", induced);
    log.decide(&seen, &claims, &[]);
    let second = live.decide(&seen, &claims, &[]);
    assert_eq!(second.induced.get("power").copied(), Some(issued * center));

    let text = log.encode();
    let measure_line = format!("measure burn power={induced:?}");
    assert!(text.lines().any(|line| line == measure_line));
    let parsed = Log::parse(&text).expect("log");
    assert_eq!(parsed, log);
    assert_eq!(parsed.encode(), text);
    let mut fresh = Governor::new(actuators);
    let replayed = parsed.replay(&mut fresh);
    assert_eq!(
        replayed[1].induced.get("power"),
        second.induced.get("power")
    );
    assert_eq!(replayed, vec![first, second]);

    let legacy = Log::parse("measure burn power=2.0\n").expect("legacy measure");
    assert_eq!(legacy.encode(), "measure burn power=2.0\n");
}

#[test]
fn a_weight_of_one_does_not_change_the_line_and_a_weight_of_two_replays() {
    let first: f64 = 1.0;
    let second: f64 = 4.0;
    let weight = 2.0;
    let mass = 1.0 + weight;
    let step = weight / mass;
    let expected = first + (second - first) * step;
    assert_ne!(expected, first.midpoint(second));

    let actuators = [Actuator::new("worker", "cpu", 1.0, 0.0)];
    let quiet = [Observation::measured("cpu", 0.0)];
    let opening = [Observation::measured("cpu", first)];
    let weighted = [Observation::measured("cpu", second).weight(weight)];
    let unit = [Observation::measured("cpu", second).weight(1.0)];
    let plain = [Observation::measured("cpu", second)];

    let mut unweighted = Log::new();
    unweighted.decide(&plain, &[], &[]);
    let mut explicit = Log::new();
    explicit.decide(&unit, &[], &[]);
    assert_eq!(unweighted.encode(), explicit.encode());
    assert!(!unweighted.encode().contains("weight"));

    let mut reported = Log::new();
    reported.report("worker", second);
    let mut reported_unit = Log::new();
    reported_unit.report_weighted("worker", second, Some(1.0));
    assert_eq!(reported.encode(), reported_unit.encode());

    let mut settled = Log::new();
    settled.settle("later", second);
    let mut settled_unit = Log::new();
    settled_unit.settle_weighted("later", second, Some(1.0));
    assert_eq!(settled.encode(), settled_unit.encode());

    let mut measured = Log::new();
    measured.measure("burn", "power", second);
    let mut measured_unit = Log::new();
    measured_unit.measure_weighted("burn", "power", second, Some(1.0));
    assert_eq!(measured.encode(), measured_unit.encode());

    let mut log = Log::new();
    let mut live = Governor::new(actuators.clone());
    log.decide(&opening, &[], &[]);
    let opened = live.decide(&opening, &[], &[]);
    log.decide(&weighted, &[], &[]);
    let moved = live.decide(&weighted, &[], &[]);
    assert_eq!(moved.pressure_center.get("cpu"), Some(&expected));
    let text = log.encode();
    assert!(text.contains("weight=2.0"));
    assert!(text.lines().next().unwrap().starts_with("decide "));
    assert!(!text.lines().next().unwrap().contains("weight"));
    let parsed = Log::parse(&text).expect("log");
    assert_eq!(parsed, log);
    assert_eq!(parsed.encode(), text);
    let mut fresh = Governor::new(actuators.clone());
    assert_eq!(parsed.replay(&mut fresh), vec![opened, moved]);

    let claims = [Claim::named("later").future_saving(4.0).on("worker")];
    let mut log = Log::new();
    let mut live = Governor::new(actuators.clone());
    log.decide(&quiet, &claims, &[]);
    let before = live.decide(&quiet, &claims, &[]);
    log.settle_weighted("later", first * 4.0, None);
    live.settle("later", first * 4.0);
    log.settle_weighted("later", second * 4.0, Some(weight));
    live.settle_weighted("later", second * 4.0, Some(weight));
    log.decide(&quiet, &claims, &[]);
    let after = live.decide(&quiet, &claims, &[]);
    assert_eq!(after.fidelity.get("later"), Some(&expected));
    let text = log.encode();
    assert!(text.contains("settle later=16.0 weight=2.0"));
    assert!(text.contains("settle later=4.0\n"));
    let parsed = Log::parse(&text).expect("log");
    assert_eq!(parsed, log);
    let mut fresh = Governor::new(actuators);
    assert_eq!(parsed.replay(&mut fresh), vec![before, after]);
}

fn effort_of(decision: &Decision, actuator: &str) -> f64 {
    decision
        .efforts
        .iter()
        .find(|(id, _)| id == actuator)
        .map(|(_, value)| *value)
        .unwrap_or_else(|| panic!("missing effort for {actuator}"))
}

fn price_of(decision: &Decision, resource: &str) -> f64 {
    decision
        .prices
        .get(resource)
        .and_then(|quantity| quantity.get())
        .unwrap_or_else(|| panic!("missing price for {resource}"))
}

fn target_of(decision: &Decision, actuator: &str) -> f64 {
    decision
        .releases
        .iter()
        .find(|release| release.actuator == actuator)
        .map(|release| release.target)
        .unwrap_or_else(|| panic!("missing release for {actuator}"))
}

fn contribution_sum(decision: &Decision) -> f64 {
    decision
        .contributions
        .iter()
        .filter(|part| part.dimension != Dimension::Deadline)
        .map(|part| part.amount)
        .sum()
}

fn claim_pull(decision: &Decision, claim: &str) -> f64 {
    decision
        .contributions
        .iter()
        .filter(|part| part.claim == claim && part.dimension != Dimension::Deadline)
        .map(|part| part.amount)
        .sum()
}

fn round_trip(join: Join, actuators: &[&str], breadth: Option<f64>) -> Decision {
    let registered: Vec<Actuator> = [
        Actuator::new("worker", "cpu", 1.0, 0.0),
        Actuator::new("cache", "memory", 1.0, 0.0),
    ]
    .into_iter()
    .filter(|actuator| actuators.contains(&actuator.id.as_str()))
    .collect();
    let observations = [
        Observation::measured("cpu", 0.0),
        Observation::measured("memory", 0.0),
    ];
    let mut claim = Claim::named("job").future_saving(2.0).join(join);
    for id in actuators {
        claim = claim.on(*id);
    }
    if let Some(breadth) = breadth {
        claim = claim.breadth(Quantity::measured(breadth));
    }
    let claims = [claim];
    let mut log = Log::new();
    log.decide(&observations, &claims, &[]);
    let mut live = Governor::new(registered.clone());
    let direct = live.decide(&observations, &claims, &[]);
    let parsed = Log::parse(&log.encode()).expect("log");
    assert_eq!(parsed, log);
    let mut fresh = Governor::new(registered);
    let replayed = parsed.replay(&mut fresh);
    assert_eq!(replayed, vec![direct.clone()]);
    direct
}

#[test]
fn parsed_log_replays_a_link_and_an_old_line_still_parses() {
    let actuators = [
        Actuator::new("due", "cpu", 1.0, 0.0),
        Actuator::new("burn", "disk", 4.0, 0.0),
        Actuator::new("kept", "net", 1.0, 0.0),
    ];
    let observations = [
        Observation::measured("cpu", 0.0).capacity(8.0),
        Observation::measured("disk", 0.0).capacity(2.0),
        Observation::measured("net", 0.0).capacity(8.0),
    ];
    let linked = [
        Claim::named("work")
            .visibility(4.0)
            .dependency(3.0)
            .on("due")
            .after("burn")
            .after("kept"),
        Claim::named("burn").on("burn"),
        Claim::named("kept").deadline(1.0).on("kept"),
    ];
    let open = [
        Claim::named("work")
            .visibility(4.0)
            .dependency(3.0)
            .on("due"),
        Claim::named("burn").on("burn"),
        Claim::named("kept").deadline(1.0).on("kept"),
    ];
    let mut log = Log::new();
    log.decide(&observations, &linked, &[]);
    let mut live = Governor::new(actuators.clone());
    let direct = live.decide(&observations, &linked, &[]);
    let mut twin = Governor::new(actuators.clone());
    let unlinked = twin.decide(&observations, &open, &[]);
    assert!(effort_of(&direct, "due") < effort_of(&unlinked, "due"));
    let text = log.encode();
    assert!(text.contains("after=burn"));
    assert!(text.contains("after=kept"));
    let parsed = Log::parse(&text).expect("log");
    assert_eq!(parsed, log);
    assert_eq!(parsed.encode(), text);
    let mut fresh = Governor::new(actuators);
    assert_eq!(parsed.replay(&mut fresh), vec![direct]);

    let legacy = "decide observations memory=measured/0.5;claims warm visibility=measured/1.0 on=cache;caps\n";
    let old = Log::parse(legacy).expect("legacy");
    assert_eq!(old.encode(), legacy);
    let mut replayed = Governor::new([Actuator::new("cache", "memory", 1.0, 0.0)]);
    let mut direct_old = Governor::new([Actuator::new("cache", "memory", 1.0, 0.0)]);
    let old_claims = [Claim::named("warm").visibility(1.0).on("cache")];
    let old_seen = [Observation::measured("memory", 0.5)];
    assert_eq!(
        old.replay(&mut replayed),
        vec![direct_old.decide(&old_seen, &old_claims, &[])]
    );
}

#[test]
fn parsed_log_replays_decide_settle_retire_decide() {
    let saving = 4.0;
    let actuators = [Actuator::new("worker", "cpu", 1.0, 0.0)];
    let seen = [Observation::measured("cpu", 0.4)];
    let claims = [Claim::named("later").future_saving(saving).on("worker")];

    let mut log = Log::new();
    let mut live = Governor::new(actuators.clone());
    log.decide(&seen, &claims, &[]);
    let first = live.decide(&seen, &claims, &[]);
    log.settle("later", 0.0);
    live.settle("later", 0.0);
    log.retire("later");
    live.retire("later");
    log.decide(&seen, &claims, &[]);
    let second = live.decide(&seen, &claims, &[]);

    let mut never = Governor::new(actuators.clone());
    never.decide(&seen, &claims, &[]);
    let matched = never.decide(&seen, &claims, &[]);
    assert_eq!(second, matched);
    assert!(second.fidelity.is_empty());

    let mut held = Governor::new(actuators.clone());
    held.decide(&seen, &claims, &[]);
    held.settle("later", 0.0);
    let zeroed = held.decide(&seen, &claims, &[]);
    assert!(effort_of(&second, "worker") > effort_of(&zeroed, "worker"));
    assert_eq!(zeroed.fidelity.get("later"), Some(&0.0));

    live.settle("later", saving);
    let moved = live.decide(&seen, &claims, &[]);
    assert_eq!(moved.fidelity.get("later"), Some(&1.0));

    let text = log.encode();
    assert!(text.contains("retire later\n"));
    assert!(text.contains("settle later=0.0\n"));
    let parsed = Log::parse(&text).expect("log");
    assert_eq!(parsed, log);
    assert_eq!(parsed.encode(), text);
    let mut replayed = Governor::new(actuators.clone());
    assert_eq!(
        parsed.replay(&mut replayed),
        vec![first.clone(), second.clone()]
    );

    let mut with_unknown = Log::new();
    with_unknown.decide(&seen, &claims, &[]);
    with_unknown.settle("later", 0.0);
    with_unknown.retire("later");
    with_unknown.retire("missing");
    with_unknown.decide(&seen, &claims, &[]);
    assert!(with_unknown.encode().contains("retire missing\n"));
    let mut unknown_governor = Governor::new(actuators.clone());
    assert_eq!(
        with_unknown.replay(&mut unknown_governor),
        vec![first.clone(), second.clone()]
    );

    let mut plain = Log::new();
    plain.decide(&seen, &claims, &[]);
    plain.decide(&seen, &claims, &[]);
    let mut extra = Log::new();
    extra.decide(&seen, &claims, &[]);
    extra.retire("missing");
    extra.decide(&seen, &claims, &[]);
    let mut without = Governor::new(actuators.clone());
    let mut with_line = Governor::new(actuators);
    assert_eq!(plain.replay(&mut without), extra.replay(&mut with_line));

    let legacy = Log::parse("settle later=4.0\n").expect("legacy settle");
    assert_eq!(legacy.encode(), "settle later=4.0\n");
}

#[test]
fn replay_of_decide_report_measure_settle_link_and_retire_matches_the_next_decide() {
    let actuators = [
        Actuator::new("due", "cpu", 1.0, 0.0),
        Actuator::new("burn", "disk", 4.0, 0.0).couples("power", 0.5),
    ];
    let opening = [
        Observation::measured("cpu", 0.2).capacity(20.0),
        Observation::measured("disk", 0.0).capacity(2.0),
        Observation::measured("power", 0.0).capacity(1.0),
    ];
    let later = [
        Observation::measured("cpu", 1.0).capacity(20.0),
        Observation::measured("disk", 0.0).capacity(2.0),
        Observation::measured("power", 0.0).capacity(1.0),
    ];
    let seeded = [Claim::named("seed").future_saving(4.0).on("due")];
    let linked = [
        Claim::named("seed").future_saving(4.0).on("due"),
        Claim::named("work").visibility(4.0).on("due").after("burn"),
        Claim::named("burn").on("burn"),
    ];
    let open = [
        Claim::named("seed").future_saving(4.0).on("due"),
        Claim::named("work").visibility(4.0).on("due"),
        Claim::named("burn").on("burn"),
    ];

    let mut log = Log::new();
    let mut live = Governor::new(actuators.clone());
    log.decide(&opening, &seeded, &[]);
    let first = live.decide(&opening, &seeded, &[]);
    assert!(!first.cost_center.contains_key("cpu"));
    let burned = effort_of(&first, "burn");
    log.report("due", 3.0);
    live.report(Outcome::measured("due", 3.0));
    log.measure("burn", "power", burned + burned);
    live.measure("burn", "power", burned + burned);
    log.settle("seed", 0.0);
    live.settle("seed", 0.0);
    log.decide(&later, &linked, &[]);
    let scaled = live.decide(&later, &linked, &[]);
    assert!(scaled.cost_center.contains_key("cpu"));
    assert!(effort_of(&scaled, "burn") < burned);
    assert!(scaled.links.contains_key("work"));
    assert_eq!(scaled.fidelity.get("seed"), Some(&0.0));

    let mut unlinked = Governor::new(actuators.clone());
    unlinked.decide(&opening, &seeded, &[]);
    unlinked.report(Outcome::measured("due", 3.0));
    unlinked.measure("burn", "power", burned + burned);
    unlinked.settle("seed", 0.0);
    let full = unlinked.decide(&later, &open, &[]);
    assert!(effort_of(&scaled, "due") < effort_of(&full, "due"));

    log.retire("seed");
    live.retire("seed");
    let next = live.decide(&later, &linked, &[]);
    assert!(!next.fidelity.contains_key("seed"));
    assert!(effort_of(&next, "due") > effort_of(&scaled, "due"));

    let text = log.encode();
    assert!(text.contains("report due=3.0\n"));
    assert!(text.contains("measure burn power="));
    assert!(text.contains("settle seed=0.0\n"));
    assert!(text.contains("after=burn"));
    assert!(text.contains("retire seed\n"));
    let parsed = Log::parse(&text).expect("log");
    assert_eq!(parsed, log);
    assert_eq!(parsed.encode(), text);
    let mut fresh = Governor::new(actuators.clone());
    assert_eq!(parsed.replay(&mut fresh), vec![first, scaled]);
    assert_eq!(fresh.decide(&later, &linked, &[]), next);

    let legacy = "decide observations memory=measured/0.5;claims warm visibility=measured/1.0 on=cache;caps\n";
    let old = Log::parse(legacy).expect("legacy");
    assert_eq!(old.encode(), legacy);
    let mut replayed = Governor::new([Actuator::new("cache", "memory", 1.0, 0.0)]);
    let mut direct = Governor::new([Actuator::new("cache", "memory", 1.0, 0.0)]);
    assert_eq!(
        old.replay(&mut replayed),
        vec![direct.decide(
            &[Observation::measured("memory", 0.5)],
            &[Claim::named("warm").visibility(1.0).on("cache")],
            &[],
        )]
    );
}

#[test]
fn replay_of_breadth_reusability_and_cancelability_matches_the_next_decide() {
    let baseline = 1.0;
    let stock = 8.0;
    let saving = 4.0;
    let breadth = 2.0;
    let reuse = 3.0;
    let risk = 8.0;
    let can_drop = 3.0;
    let actuators = [Actuator::new("worker", "cpu", baseline, 0.0)];
    let seen = [Observation::measured("cpu", 0.0).capacity(stock)];
    let opened = [Claim::named("later")
        .future_saving(saving)
        .breadth(breadth)
        .reusability(reuse)
        .on("worker")];
    let scaled = [
        Claim::named("later")
            .future_saving(saving)
            .breadth(breadth)
            .reusability(reuse)
            .on("worker"),
        Claim::named("stale")
            .freshness_risk(risk)
            .cancelability(can_drop)
            .on("worker"),
    ];

    let mut log = Log::new();
    let mut live = Governor::new(actuators.clone());
    log.decide(&seen, &opened, &[]);
    let first = live.decide(&seen, &opened, &[]);
    log.settle("later", saving);
    live.settle("later", saving);
    log.decide(&seen, &scaled, &[]);
    let next = live.decide(&seen, &scaled, &[]);

    assert_eq!(claim_pull(&next, "later"), saving * breadth * reuse);
    assert_eq!(claim_pull(&next, "stale"), risk / (1.0 + can_drop));
    assert_eq!(next.breadth.get("later"), Some(&breadth));
    assert_eq!(next.reusability.get("later"), Some(&reuse));
    assert_eq!(next.cancelability.get("stale"), Some(&can_drop));
    assert!(target_of(&next, "worker") > target_of(&first, "worker"));

    let text = log.encode();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 3);
    assert_eq!(
        lines[0],
        "decide observations cpu=measured/0.0 capacity=8.0;claims later future_saving=measured/4.0 breadth=measured/2.0 reusability=measured/3.0 on=worker;caps"
    );
    assert_eq!(lines[1], "settle later=4.0");
    assert_eq!(
        lines[2],
        "decide observations cpu=measured/0.0 capacity=8.0;claims later future_saving=measured/4.0 breadth=measured/2.0 reusability=measured/3.0 on=worker,stale freshness_risk=measured/8.0 cancelability=measured/3.0 on=worker;caps"
    );
    let parsed = Log::parse(&text).expect("log");
    assert_eq!(parsed, log);
    assert_eq!(parsed.encode(), text);
    let mut fresh = Governor::new(actuators.clone());
    let replayed = parsed.replay(&mut fresh);
    assert_eq!(replayed, vec![first, next.clone()]);
    assert_eq!(
        target_of(&replayed[1], "worker"),
        target_of(&next, "worker")
    );
    assert_eq!(contribution_sum(&replayed[1]), contribution_sum(&next));
    assert_eq!(
        claim_pull(&replayed[1], "later"),
        claim_pull(&next, "later")
    );
    assert_eq!(
        claim_pull(&replayed[1], "stale"),
        claim_pull(&next, "stale")
    );

    let followed = live.decide(&seen, &scaled, &[]);
    let again = fresh.decide(&seen, &scaled, &[]);
    assert_eq!(target_of(&again, "worker"), target_of(&followed, "worker"));
    assert_eq!(contribution_sum(&again), contribution_sum(&followed));

    // A builder breadth of one is stored on the claim and on the decision.
    // It adds one saving line, so the pull is the saving times two. A claim
    // that never set breadth has no entry. Replay keeps the same map.
    let unit = [Claim::named("unit")
        .future_saving(saving)
        .breadth(1.0)
        .on("worker")];
    let bare = [Claim::named("unit").future_saving(saving).on("worker")];
    let mut unit_log = Log::new();
    unit_log.decide(&seen, &unit, &[]);
    let unit_text = unit_log.encode();
    assert!(unit_text.contains("breadth=measured/1.0"));
    assert!(!unit_text.contains("reusability"));
    assert!(!unit_text.contains("cancelability"));
    let mut live_one = Governor::new(actuators.clone());
    let direct = live_one.decide(&seen, &unit, &[]);
    assert_eq!(direct.breadth.get("unit"), Some(&1.0));
    assert_eq!(claim_pull(&direct, "unit"), saving);
    let mut open = Governor::new(actuators.clone());
    let smaller = open.decide(&seen, &bare, &[]);
    assert!(!smaller.breadth.contains_key("unit"));
    assert_eq!(target_of(&direct, "worker"), target_of(&smaller, "worker"));
    let mut replayed_one = Governor::new(actuators);
    let got = Log::parse(&unit_text)
        .expect("unit")
        .replay(&mut replayed_one);
    assert_eq!(got[0].breadth.get("unit"), Some(&1.0));
    assert_eq!(target_of(&got[0], "worker"), target_of(&direct, "worker"));
    assert_eq!(contribution_sum(&got[0]), contribution_sum(&direct));
}

#[test]
fn replay_of_the_full_gross_matches_the_live_decide() {
    let baseline = 1.0;
    let saving = 4.0;
    let breadth = 2.0;
    let reuse = 3.0;
    let dependency = 2.0;
    let fresh = 8.0;
    let can_drop = 3.0;
    let cost = 1.0;
    let actuators = [Actuator::new("worker", "cpu", baseline, 0.0)];
    // No stock. Pressure is a price of zero, and churn stays zero.
    let seen = [Observation::measured("cpu", 0.0)];
    let claims = [Claim::named("later")
        .future_saving(saving)
        .breadth(breadth)
        .reusability(reuse)
        .dependency(dependency)
        .freshness_risk(fresh)
        .cancelability(can_drop)
        .cost(cost)
        .on("worker")];

    // Fidelity 1 is realized saving over the assertion. It scales the
    // assertion before breadth and reusability, so the saving lines stay
    // 4 + 8 + 12 + 24. Dependency and discounted freshness add, and cost
    // divides that gross once: 52 / 2 = 26. The same claim is logged on
    // the decide that reaches that fidelity. Absent questions stay off
    // the line, including a deadline, which is not part of the pull.
    let mut log = Log::new();
    let mut live = Governor::new(actuators.clone());
    log.decide(&seen, &claims, &[]);
    let opened = live.decide(&seen, &claims, &[]);
    log.settle("later", saving);
    live.settle("later", saving);
    log.decide(&seen, &claims, &[]);
    let decision = live.decide(&seen, &claims, &[]);

    assert!(claims[0].after.is_empty());
    assert!(seen[0].capacity.is_none());
    assert!(!opened.fidelity.contains_key("later"));
    assert_eq!(decision.fidelity.get("later"), Some(&1.0));
    assert!(decision.links.is_empty());
    assert!(decision.cost_center.is_empty());
    assert_eq!(price_of(&decision, "cpu"), 0.0);
    assert_eq!(contribution_sum(&opened), 14.0);
    assert_eq!(contribution_sum(&decision), 14.0);
    let worker = decision
        .releases
        .iter()
        .find(|release| release.actuator == "worker")
        .expect("worker");
    assert_eq!(worker.baseline, baseline);
    assert_eq!(worker.churn, 0.0);
    assert_eq!(worker.target, baseline + 14.0 / 15.0);
    assert_eq!(worker.effort, worker.target);

    let claim_line = "decide observations cpu=measured/0.0;claims later freshness_risk=measured/8.0 future_saving=measured/4.0 breadth=measured/2.0 cost=measured/1.0 reusability=measured/3.0 cancelability=measured/3.0 dependency=measured/2.0 on=worker;caps";
    let text = log.encode();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 3);
    assert_eq!(lines[0], claim_line);
    assert_eq!(lines[1], "settle later=4.0");
    assert_eq!(lines[2], claim_line);
    assert!(!text.contains("after="));
    assert!(!text.contains("visibility"));
    assert!(!text.contains("deadline"));
    assert!(!text.contains("capacity"));
    assert!(!text.contains("join="));

    let parsed = Log::parse(&text).expect("log");
    assert_eq!(parsed, log);
    assert_eq!(parsed.encode(), text);
    let mut replay = Governor::new(actuators);
    let replayed = parsed.replay(&mut replay);
    assert_eq!(replayed, vec![opened, decision.clone()]);
    assert_eq!(contribution_sum(&replayed[1]), 14.0);
    assert_eq!(target_of(&replayed[1], "worker"), worker.target);

    let due = [Claim::named("later")
        .future_saving(saving)
        .breadth(breadth)
        .reusability(reuse)
        .dependency(dependency)
        .freshness_risk(fresh)
        .cancelability(can_drop)
        .cost(cost)
        .deadline(cost)
        .on("worker")];
    let followed = live.decide(&seen, &due, &[]);
    let again = replay.decide(&seen, &due, &[]);
    assert_eq!(contribution_sum(&followed), 14.0);
    assert_eq!(contribution_sum(&again), 14.0);
    assert_eq!(target_of(&again, "worker"), target_of(&followed, "worker"));
    assert_eq!(target_of(&followed, "worker"), worker.target);
}

#[test]
fn a_non_finite_measured_quantity_replays_as_absent() {
    let actuators = [Actuator::new("worker", "cpu", 1.0, 0.0)];
    let replay = |line: &str| {
        let parsed = Log::parse(line).expect("log");
        let mut governor = Governor::new(actuators.clone());
        let decision = parsed.replay(&mut governor).pop().expect("decision");
        (parsed, decision)
    };
    let saving_line = |decision: &Decision| {
        decision
            .contributions
            .iter()
            .find(|part| part.dimension == Dimension::FutureSaving)
            .map(|part| part.amount)
    };

    // Non-finite measured savings are absent. Measured zero pressure stays,
    // so replay issues the baseline and writes no future-saving line.
    for spelling in ["NaN", "inf", "-inf"] {
        let line = format!(
            "decide observations cpu=measured/0.0;claims later future_saving=measured/{spelling} on=worker;caps\n"
        );
        let (parsed, decision) = replay(&line);
        assert!(!parsed.encode().contains("future_saving"));
        assert!(parsed.encode().contains("cpu=measured/0.0"));
        assert_eq!(effort_of(&decision, "worker"), 1.0);
        assert_eq!(saving_line(&decision), None);
    }

    // capacity=inf is not a stock. The finite saving of 4 still issues
    // 1 + 4/5, the same as a line that never wrote a capacity.
    for spelling in ["NaN", "inf", "-inf"] {
        let line = format!(
            "decide observations cpu=measured/0.0 capacity={spelling};claims later future_saving=measured/4.0 on=worker;caps\n"
        );
        let (parsed, decision) = replay(&line);
        assert!(!parsed.encode().contains("capacity"));
        assert!(parsed.encode().contains("future_saving=measured/4.0"));
        assert_eq!(saving_line(&decision), Some(4.0));
        assert_eq!(effort_of(&decision, "worker"), 1.0 + 4.0 / 5.0);
    }

    let finite = "decide observations cpu=measured/0.0;claims later future_saving=measured/4.0 on=worker;caps\n";
    let (parsed, decision) = replay(finite);
    assert!(parsed.encode().contains("future_saving=measured/4.0"));
    assert_eq!(saving_line(&decision), Some(4.0));
    assert_eq!(effort_of(&decision, "worker"), 1.0 + 4.0 / 5.0);

    let legacy = Log::parse("measure burn power=2.0\n").expect("legacy measure");
    assert_eq!(legacy.encode(), "measure burn power=2.0\n");
}

#[test]
fn a_non_finite_baseline_weight_or_ceiling_does_not_issue_nan() {
    let baseline = 1.0;
    // The log has no baseline or churn field. A later rejected call leaves
    // the stored baseline and churn, including zero.
    let kept = Actuator::new("worker", "cpu", baseline, 0.0)
        .baseline(f64::NAN)
        .churn(f64::NAN);
    assert_eq!(kept.baseline, baseline);
    assert_eq!(kept.churn, 0.0);

    let replay = |actuators: [Actuator; 1], line: &str| {
        let parsed = Log::parse(line).expect("log");
        let mut governor = Governor::new(actuators);
        let decision = parsed.replay(&mut governor).pop().expect("decision");
        (parsed, decision)
    };

    // Saving 4 and measured pressure 0, with a non-finite weight and ceiling.
    // The weight stays, so the pressure reading is not applied. The ceiling
    // is absent. The issued effort stays finite and matches the live governor.
    for spelling in ["NaN", "inf", "-inf"] {
        let line = format!(
            "decide observations cpu=measured/0.0 weight={spelling};claims later future_saving=measured/4.0 on=worker;caps ceiling=worker={spelling}\n"
        );
        let (parsed, decision) = replay([kept.clone()], &line);
        let text = parsed.encode();
        assert!(text.contains(&format!("weight={spelling}")));
        assert!(!text.contains("ceiling"));
        assert!(text.contains("cpu=measured/0.0"));
        assert!(text.contains("future_saving=measured/4.0"));
        let worker = decision
            .releases
            .iter()
            .find(|release| release.actuator == "worker")
            .expect("worker");
        assert_eq!(worker.baseline, baseline);
        assert_eq!(worker.churn, 0.0);
        let weight = match spelling {
            "NaN" => f64::NAN,
            "inf" => f64::INFINITY,
            _ => f64::NEG_INFINITY,
        };
        let mut live = Governor::new([kept.clone()]);
        let expected = live.decide(
            &[Observation::measured("cpu", 0.0).weight(weight)],
            &[Claim::named("later").future_saving(4.0).on("worker")],
            &[],
        );
        assert!(!decision.pressure_center.contains_key("cpu"));
        assert_eq!(decision.pressure_center, expected.pressure_center);
        let issued = effort_of(&decision, "worker");
        assert!(issued.is_finite());
        assert_eq!(issued, effort_of(&expected, "worker"));
        assert_eq!(issued, baseline);
    }

    // Saving 4, measured pressure 0, no weight token, no stock, baseline 1,
    // issues 1 + 4/5. The omitted weight is one vote, so the center is 0.
    let finite = "decide observations cpu=measured/0.0;claims later future_saving=measured/4.0 on=worker;caps\n";
    let (parsed, decision) = replay([Actuator::new("worker", "cpu", baseline, 0.0)], finite);
    assert!(parsed.encode().contains("future_saving=measured/4.0"));
    assert!(!parsed.encode().contains("weight"));
    assert!(!parsed.encode().contains("capacity"));
    assert_eq!(decision.pressure_center.get("cpu"), Some(&0.0));
    assert_eq!(effort_of(&decision, "worker"), 1.0 + 4.0 / 5.0);
}

#[test]
fn a_non_finite_weight_does_not_fold_pressure_and_an_omitted_weight_does() {
    let pressure = 3.0;
    let other = 9.0;
    let actuators = [Actuator::new("worker", "cpu", 1.0, 0.0)];
    let omitted = [Observation::measured("cpu", pressure)];
    let zero = [Observation::measured("cpu", other).weight(0.0)];

    let mut live = Governor::new(actuators.clone());
    let folded = live.decide(&omitted, &[], &[]);
    assert_eq!(folded.pressure_center.get("cpu"), Some(&pressure));

    for weight in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
        let mut live = Governor::new(actuators.clone());
        let ignored = live.decide(
            &[Observation::measured("cpu", pressure).weight(weight)],
            &[],
            &[],
        );
        assert!(!ignored.pressure_center.contains_key("cpu"));

        let mut log = Log::new();
        log.decide(
            &[Observation::measured("cpu", pressure).weight(weight)],
            &[],
            &[],
        );
        let text = log.encode();
        assert!(text.contains("weight="));
        let parsed = Log::parse(&text).expect("log");
        assert_eq!(parsed.encode(), text);
        let mut fresh = Governor::new(actuators.clone());
        let replayed = parsed.replay(&mut fresh).pop().expect("decision");
        assert!(!replayed.pressure_center.contains_key("cpu"));
        assert_eq!(replayed.pressure_center, ignored.pressure_center);
        assert_eq!(replayed.efforts, ignored.efforts);
    }

    let quiet = format!("decide observations cpu=measured/{pressure:?};claims ;caps\n");
    assert!(!quiet.contains("weight"));
    let parsed = Log::parse(&quiet).expect("log");
    let mut fresh = Governor::new(actuators.clone());
    let replayed = parsed.replay(&mut fresh).pop().expect("decision");
    assert_eq!(replayed.pressure_center.get("cpu"), Some(&pressure));

    let mut live = Governor::new(actuators.clone());
    let first_zero = live.decide(
        &[Observation::measured("cpu", pressure).weight(0.0)],
        &[],
        &[],
    );
    assert!(!first_zero.pressure_center.contains_key("cpu"));
    let mut logged_zero = Log::new();
    logged_zero.decide(
        &[Observation::measured("cpu", pressure).weight(0.0)],
        &[],
        &[],
    );
    let text = logged_zero.encode();
    assert!(text.contains("weight=0.0"));
    let parsed = Log::parse(&text).expect("log");
    assert_eq!(parsed, logged_zero);
    let mut fresh = Governor::new(actuators.clone());
    let replayed = parsed.replay(&mut fresh).pop().expect("decision");
    assert!(!replayed.pressure_center.contains_key("cpu"));
    assert_eq!(replayed.pressure_center, first_zero.pressure_center);

    let mut live = Governor::new(actuators.clone());
    live.decide(&omitted, &[], &[]);
    let held = live.decide(&zero, &[], &[]);
    assert_eq!(held.pressure_center.get("cpu"), Some(&pressure));
    let mut log = Log::new();
    log.decide(&omitted, &[], &[]);
    log.decide(&zero, &[], &[]);
    let text = log.encode();
    assert!(text.contains("weight=0.0"));
    let parsed = Log::parse(&text).expect("log");
    assert_eq!(parsed, log);
    let mut fresh = Governor::new(actuators);
    let replayed = parsed.replay(&mut fresh);
    let last = replayed.last().expect("decision");
    assert_eq!(last.pressure_center.get("cpu"), Some(&pressure));
    assert_eq!(last.pressure_center, held.pressure_center);
}

#[test]
fn a_negative_weight_does_not_fold_pressure() {
    let pressure = 3.0;
    let actuators = [Actuator::new("worker", "cpu", 1.0, 0.0)];
    let seen = [Observation::measured("cpu", pressure).weight(-1.0)];

    let mut live = Governor::new(actuators.clone());
    let ignored = live.decide(&seen, &[], &[]);
    assert!(!ignored.pressure_center.contains_key("cpu"));

    let mut log = Log::new();
    log.decide(&seen, &[], &[]);
    let text = log.encode();
    assert!(text.contains("weight=-1.0"));
    let parsed = Log::parse(&text).expect("log");
    assert_eq!(parsed.encode(), text);
    let mut fresh = Governor::new(actuators);
    let replayed = parsed.replay(&mut fresh).pop().expect("decision");
    assert!(!replayed.pressure_center.contains_key("cpu"));
    assert_eq!(replayed.pressure_center, ignored.pressure_center);
    assert_eq!(replayed.efforts, ignored.efforts);
}

#[test]
fn replay_of_a_negative_unit_cost_keeps_the_center() {
    let baseline = 1.0;
    let pressure = 0.0;
    let saving = 4.0;
    let actuator = Actuator::new("worker", "cpu", baseline, 0.0);
    let seen = [Observation::measured("cpu", pressure)];
    let claims = [Claim::named("later").future_saving(saving).on("worker")];
    assert!(seen[0].capacity.is_none());
    assert_eq!(actuator.baseline, baseline);
    assert_eq!(actuator.churn, 0.0);

    // The minus sign is the sample. Replay stores that center.
    let mut log = Log::new();
    let mut live = Governor::new([actuator.clone()]);
    log.report("worker", -1.0);
    live.report(Outcome::measured("worker", -1.0));
    log.decide(&seen, &claims, &[]);
    let decision = live.decide(&seen, &claims, &[]);
    let worker = decision
        .releases
        .iter()
        .find(|release| release.actuator == "worker")
        .expect("worker");
    assert_eq!(worker.baseline, baseline);
    assert_eq!(worker.churn, 0.0);
    assert_eq!(worker.effort, baseline);
    assert_eq!(decision.cost_center.get("cpu"), Some(&-1.0));

    let text = log.encode();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(
        lines,
        [
            "report worker=-1.0",
            "decide observations cpu=measured/0.0;claims later future_saving=measured/4.0 on=worker;caps",
        ]
    );
    let parsed = Log::parse(&text).expect("log");
    assert_eq!(parsed, log);
    assert_eq!(parsed.encode(), text);
    let mut fresh = Governor::new([actuator.clone()]);
    let replayed = parsed.replay(&mut fresh);
    assert_eq!(replayed, vec![decision]);
    let center = replayed[0].cost_center.get("cpu").copied().expect("center");
    assert_eq!(center, -1.0);
    assert_ne!(center, 0.0);
    assert_eq!(effort_of(&replayed[0], "worker"), baseline);

    let mut dear_log = Log::new();
    let mut dear = Governor::new([actuator.clone()]);
    dear_log.report("worker", 1.0);
    dear.report(Outcome::measured("worker", 1.0));
    dear_log.decide(&seen, &claims, &[]);
    let raised = dear.decide(&seen, &claims, &[]);
    assert_eq!(raised.cost_center.get("cpu"), Some(&1.0));
    let dear_text = dear_log.encode();
    assert!(dear_text.starts_with("report worker=1.0\n"));
    let parsed = Log::parse(&dear_text).expect("log");
    assert_eq!(parsed, dear_log);
    let mut fresh = Governor::new([actuator]);
    let replayed = parsed.replay(&mut fresh);
    assert_eq!(replayed, vec![raised]);
    assert_eq!(replayed[0].cost_center.get("cpu"), Some(&1.0));
}
