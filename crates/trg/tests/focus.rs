use trg::{Actuator, Claim, Decision, Focus, Governor, Log, Observation, Quantity};

fn pair(churn: f64) -> [Actuator; 2] {
    [
        Actuator::new("search", "cpu", 1.0, churn),
        Actuator::new("index", "cpu", 1.0, churn),
    ]
}

fn effort(decision: &Decision, actuator: &str) -> f64 {
    decision
        .efforts
        .iter()
        .find(|(id, _)| id == actuator)
        .map(|(_, value)| *value)
        .unwrap_or_else(|| panic!("missing {actuator}"))
}

fn open() -> Vec<Claim> {
    vec![
        Claim::named("look").deadline(1.0).on("search"),
        Claim::named("walk").visibility(1.0).on("index"),
    ]
}

#[test]
fn a_compile_prices_cpu_and_a_game_cuts_both_spends() {
    let pressure = [Observation::measured("cpu", 3.0)];
    let claims = open();
    let mut priced = Governor::new(pair(0.0));
    let mut game = Governor::new(pair(0.0));
    let compile = priced.decide(&pressure, &claims, &[]);
    let playing = game.decide_focus(&pressure, &claims, &[], Some(&Focus::outside(3.0)));

    assert_eq!(compile.prices, playing.prices);
    assert_eq!(
        playing.prices.get("cpu").and_then(|price| price.get()),
        Some(15.0)
    );
    assert!(playing.focus_debt == Some(3.0));
    assert!(effort(&playing, "search") < effort(&compile, "search"));
    assert!(effort(&playing, "index") < effort(&compile, "index"));
    assert!((effort(&playing, "search") - effort(&compile, "search") / 4.0).abs() < 1e-12);
    assert!(playing.bound_by.iter().any(|name| name == "focus_debt"));
    assert!(
        playing
            .would_change_if
            .iter()
            .any(|hint| format!("{hint:?}").contains("focus_debt"))
    );
}

#[test]
fn the_open_picker_keeps_its_floor_while_the_index_yields() {
    let pressure = [Observation::measured("cpu", 3.0)];
    let claims = open();
    let mut priced = Governor::new(pair(0.0));
    let mut here = Governor::new(pair(0.0));
    let compile = priced.decide(&pressure, &claims, &[]);
    let picker = here.decide_focus(&pressure, &claims, &[], Some(&Focus::on("search", 3.0)));

    assert_eq!(compile.prices, picker.prices);
    assert_eq!(effort(&picker, "search"), 1.75);
    assert!(effort(&picker, "search") > effort(&compile, "search"));
    assert!(effort(&picker, "index") < effort(&compile, "index"));
    assert!(
        picker
            .releases
            .iter()
            .find(|release| release.actuator == "search")
            .unwrap()
            .bound_by
            .iter()
            .all(|name| name != "focus_debt")
    );
    assert!(
        picker
            .releases
            .iter()
            .find(|release| release.actuator == "index")
            .unwrap()
            .bound_by
            .iter()
            .any(|name| name == "focus_debt")
    );
}

#[test]
fn lateness_floors_without_a_cpu_reading_and_an_unknown_name_spares_nobody() {
    let mut governor = Governor::new(pair(0.0));
    let late = governor.decide_focus(&[], &[], &[], Some(&Focus::on("search", 1.0)));
    assert!(late.prices.is_empty());
    assert_eq!(effort(&late, "search"), 1.5);
    assert_eq!(effort(&late, "index"), 0.5);

    let mut other = Governor::new(pair(0.0));
    let game = other.decide_focus(&[], &[], &[], Some(&Focus::on("game", 1.0)));
    let mut outside = Governor::new(pair(0.0));
    let all = outside.decide_focus(&[], &[], &[], Some(&Focus::outside(1.0)));
    assert_eq!(game.efforts, all.efforts);
    assert_eq!(effort(&all, "search"), 0.5);
    assert_eq!(effort(&all, "index"), 0.5);
}

#[test]
fn absent_zero_and_negative_debt_match_no_focus() {
    let pressure = [Observation::measured("cpu", 0.0)];
    let claims = open();
    let mut plain = Governor::new(pair(0.0));
    let baseline = plain.decide(&pressure, &claims, &[]);
    for focus in [
        None,
        Some(Focus::on("search", 0.0)),
        Some(Focus::on("search", -2.0)),
        Some(Focus::outside(Quantity::absent())),
    ] {
        let mut governor = Governor::new(pair(0.0));
        let decision = governor.decide_focus(&pressure, &claims, &[], focus.as_ref());
        assert_eq!(decision, baseline);
        assert!(decision.focus_debt.is_none());
    }
}

#[test]
fn a_larger_debt_cuts_more_and_dropping_it_recovers_through_churn() {
    let pressure = [Observation::measured("cpu", 0.0)];
    let claims = [Claim::named("walk").visibility(1.0).on("index")];
    let mut mild = Governor::new(pair(0.0));
    let mut hard = Governor::new(pair(0.0));
    let light = mild.decide_focus(&pressure, &claims, &[], Some(&Focus::outside(1.0)));
    let heavy = hard.decide_focus(&pressure, &claims, &[], Some(&Focus::outside(3.0)));
    assert!(effort(&heavy, "index") < effort(&light, "index"));

    let mut governor = Governor::new(pair(1.0));
    let cut = governor.decide_focus(&pressure, &claims, &[], Some(&Focus::outside(1.0)));
    assert_eq!(effort(&cut, "index"), 0.625);
    // Transient focus debt is kept out of `last_effort`, so recovery resumes from un-focused 1.25.
    let back = governor.decide(&pressure, &claims, &[]);
    assert_eq!(effort(&back, "index"), 1.375);
    assert!(back.focus_debt.is_none());
    assert!(effort(&back, "index") > effort(&cut, "index"));
}

#[test]
fn counterfactual_focus_does_not_keep_the_debt() {
    let pressure = [Observation::measured("cpu", 0.0)];
    let claims = open();
    let mut live = Governor::new(pair(0.0));
    let preview = live.counterfactual_focus(&pressure, &claims, &[], Some(&Focus::outside(1.0)));
    let committed = live.decide(&pressure, &claims, &[]);
    let mut fresh = Governor::new(pair(0.0));
    assert_eq!(committed, fresh.decide(&pressure, &claims, &[]));
    assert!(effort(&preview, "search") < effort(&committed, "search"));
}

#[test]
fn a_focus_line_replays_the_same_efforts() {
    let pressure = [Observation::measured("cpu", 3.0)];
    let claims = open();
    let focus = Focus::on("search", 3.0);
    let mut log = Log::new();
    log.decide_focus(&pressure, &claims, &[], Some(&focus));
    let text = log.encode();
    assert!(text.contains("focus"));
    assert!(text.contains("actuator=search"));
    assert!(text.contains("debt=measured/3.0"));
    let parsed = Log::parse(&text).expect("focus line");
    assert_eq!(parsed.encode(), text);
    let mut left = Governor::new(pair(0.0));
    let mut right = Governor::new(pair(0.0));
    assert_eq!(log.replay(&mut left), parsed.replay(&mut right));
    assert_eq!(effort(&left.decide(&[], &[], &[]), "search"), 1.0);
}
