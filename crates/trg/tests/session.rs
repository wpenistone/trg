use trg::{Actuator, Cap, Claim, Decision, Dimension, Governor, Observation};

const BASELINE: f64 = 1.0;

fn effort(decision: &Decision, actuator: &str) -> f64 {
    decision
        .efforts
        .iter()
        .find(|(id, _)| id == actuator)
        .map(|(_, value)| *value)
        .unwrap_or_else(|| panic!("missing effort for {actuator}"))
}

fn aim(decision: &Decision, actuator: &str) -> f64 {
    decision
        .releases
        .iter()
        .find(|item| item.actuator == actuator)
        .map(|item| item.target)
        .unwrap_or_else(|| panic!("missing release for {actuator}"))
}

fn price(decision: &Decision, resource: &str) -> f64 {
    decision
        .prices
        .get(resource)
        .and_then(|quantity| quantity.get())
        .unwrap_or_else(|| panic!("missing price for {resource}"))
}

fn host() -> Governor {
    Governor::new([
        Actuator::new("interactive", "cpu", BASELINE, 0.5),
        Actuator::new("background", "cpu", BASELINE, 0.5),
        Actuator::new("cache", "memory", BASELINE, 8.0),
    ])
}

fn retain() -> Claim {
    Claim::named("retain")
        .future_saving(0.5)
        .reusability(1.0)
        .on("cache")
}

fn focus() -> Claim {
    Claim::named("focus")
        .visibility(1.0)
        .deadline(2.0)
        .on("interactive")
}

fn backfill() -> Claim {
    Claim::named("backfill")
        .freshness_risk(1.0)
        .cancelability(4.0)
        .on("background")
}

fn see(cpu: f64, memory: f64) -> [Observation; 2] {
    [
        Observation::measured("cpu", cpu),
        Observation::measured("memory", memory),
    ]
}

#[derive(Debug, PartialEq)]
struct Session {
    quiet: Decision,
    burst: Decision,
    memory_quiet: Decision,
    memory_spike: Decision,
    memory_sustained: Decision,
    claim_open: Decision,
    claim: Decision,
    release_held: Decision,
    release: Decision,
    release_follow: Decision,
}

fn session() -> Session {
    let mut governor = host();
    let warm = [retain()];
    let quiet = governor.decide(&[Observation::measured("cpu", 0.0)], &warm, &[]);
    let burst = governor.decide(&[Observation::measured("cpu", 2.0)], &warm, &[]);

    let spare = 0.2;
    let tight = 4.0;
    let loaded = 0.5;
    governor.decide(&see(loaded, spare), &warm, &[]);
    let memory_quiet = governor.decide(&see(loaded, spare), &warm, &[]);
    let memory_spike = governor.decide(&see(loaded, tight), &warm, &[]);
    let memory_sustained = governor.decide(&see(loaded, tight), &warm, &[]);

    let pending = [retain(), focus(), backfill()];
    let ceiling = [Cap::new("background_ceiling", "background", 0.4)];
    let pressed = see(loaded, tight);
    let claim_open = governor.counterfactual(&pressed, &pending, &[]);
    let claim = governor.decide(&pressed, &pending, &ceiling);

    let eased = see(loaded, spare);
    let release_held = governor.decide(&eased, &pending, &ceiling);
    let release = governor.decide(&eased, &pending, &ceiling);
    let release_follow = governor.decide(&eased, &pending, &ceiling);

    Session {
        quiet,
        burst,
        memory_quiet,
        memory_spike,
        memory_sustained,
        claim_open,
        claim,
        release_held,
        release,
        release_follow,
    }
}

#[test]
fn quiet_burst_pressure_claim_and_release_replay() {
    let run = session();
    assert_eq!(run, session());

    assert!(!run.quiet.prices.contains_key("memory"));
    assert_eq!(effort(&run.quiet, "cache"), BASELINE);
    assert!(!run.burst.prices.contains_key("memory"));
    assert_eq!(effort(&run.burst, "cache"), BASELINE);
    assert!(price(&run.burst, "cpu") > price(&run.quiet, "cpu"));

    assert!(price(&run.memory_spike, "memory") > price(&run.memory_quiet, "memory"));
    assert!(aim(&run.memory_spike, "cache") < aim(&run.memory_quiet, "cache"));
    assert!(aim(&run.memory_spike, "cache") > BASELINE);
    assert!(effort(&run.memory_spike, "cache") > BASELINE);
    assert!(price(&run.memory_sustained, "memory") > price(&run.memory_spike, "memory"));
    assert!(effort(&run.memory_sustained, "cache") < effort(&run.memory_spike, "cache"));

    assert!(effort(&run.claim_open, "interactive") > effort(&run.claim_open, "background"));
    assert_eq!(
        effort(&run.claim, "interactive"),
        effort(&run.claim_open, "interactive")
    );
    assert!(effort(&run.claim, "interactive") > effort(&run.claim, "background"));
    assert!(effort(&run.claim_open, "background") > effort(&run.claim, "background"));
    assert!(
        run.claim
            .contributions
            .iter()
            .any(|part| { part.claim == "focus" && part.dimension == Dimension::Visibility })
    );
    assert!(
        run.claim
            .contributions
            .iter()
            .any(|part| { part.claim == "focus" && part.dimension == Dimension::Deadline })
    );
    assert!(
        run.claim
            .contributions
            .iter()
            .any(|part| { part.claim == "backfill" && part.dimension == Dimension::Cancelability })
    );
    assert_eq!(run.claim.prices, run.claim_open.prices);
    assert!(
        run.claim
            .bound_by
            .iter()
            .any(|constraint| constraint == "background_ceiling")
    );
    assert!(run.claim.refused.iter().any(|refusal| {
        refusal.actuator == "background"
            && refusal.constraint == "background_ceiling"
            && refusal.effort > effort(&run.claim, "background")
    }));
    assert!(
        run.claim_open
            .bound_by
            .iter()
            .all(|constraint| constraint != "background_ceiling")
    );

    assert!(price(&run.release, "memory") < price(&run.release_held, "memory"));
    assert!(aim(&run.release, "cache") > aim(&run.release_held, "cache"));
    assert!(effort(&run.release, "cache") > BASELINE);
    assert!(price(&run.release_follow, "memory") < price(&run.release, "memory"));
    assert!(aim(&run.release_follow, "cache") > aim(&run.release, "cache"));
    assert!(effort(&run.release_follow, "cache") > BASELINE);
}
