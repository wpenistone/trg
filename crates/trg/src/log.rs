use crate::decide::Decision;
use crate::quantity::{Provenance, Quantity};
use crate::session::Governor;
use crate::world::{Cap, Claim, Focus, Join, Observation, Outcome};

/// Decide, report, settle, measure, and retire calls in the order a host recorded them.
/// Replaying them on a fresh governor repeats the decisions.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Log {
    steps: Vec<Step>,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Step {
    Decide {
        observations: Vec<Observation>,
        claims: Vec<Claim>,
        caps: Vec<Cap>,
        focus: Option<Focus>,
    },
    Report {
        actuator: String,
        unit_cost: f64,
        weight: Option<f64>,
    },
    Settle {
        claim: String,
        realized: f64,
        weight: Option<f64>,
    },
    Measure {
        actuator: String,
        resource: String,
        induced: f64,
        weight: Option<f64>,
    },
    Retire {
        claim: String,
    },
}

impl Log {
    /// No recorded calls.
    /// Actuators stay on the governor that replays this log.
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of recorded steps in this log.
    pub fn len(&self) -> usize {
        self.steps.len()
    }

    /// Returns `true` when no steps have been recorded.
    pub fn is_empty(&self) -> bool {
        self.steps.is_empty()
    }

    pub(crate) fn steps(&self) -> &[Step] {
        &self.steps
    }

    pub(crate) fn from_steps(steps: Vec<Step>) -> Self {
        Self { steps }
    }

    /// Record one decide call's observations, claims, and caps.
    /// This stores those inputs. It does not choose effort.
    pub fn decide(&mut self, observations: &[Observation], claims: &[Claim], caps: &[Cap]) {
        self.decide_focus(observations, claims, caps, None);
    }

    /// [`Log::decide`] with the lateness recorded for that call.
    ///
    /// Absent focus is not a debt of zero. The text omits it.
    pub fn decide_focus(
        &mut self,
        observations: &[Observation],
        claims: &[Claim],
        caps: &[Cap],
        focus: Option<&Focus>,
    ) {
        self.steps.push(Step::Decide {
            observations: observations.to_vec(),
            claims: claims.to_vec(),
            caps: caps.to_vec(),
            focus: focus.cloned(),
        });
    }

    /// Record a measured unit cost for `actuator`.
    /// A non-finite cost is not a sample, so it is left out.
    /// The weight is absent, which is one.
    pub fn report(&mut self, actuator: impl Into<String>, unit_cost: f64) {
        self.report_weighted(actuator, unit_cost, None);
    }

    /// [`Log::report`] with a host weight. A weight of one is stored as absent.
    ///
    /// A non-finite cost is left out. A non-finite weight is kept so replay
    /// ignores the reading instead of storing zero.
    pub fn report_weighted(
        &mut self,
        actuator: impl Into<String>,
        unit_cost: f64,
        weight: Option<f64>,
    ) {
        if !unit_cost.is_finite() {
            return;
        }
        self.steps.push(Step::Report {
            actuator: actuator.into(),
            unit_cost,
            weight: recorded_weight(weight),
        });
    }

    /// Record a realized saving for `claim`.
    /// A non-finite saving is not a sample, so it is left out.
    /// The weight is absent, which is one.
    pub fn settle(&mut self, claim: impl Into<String>, realized: f64) {
        self.settle_weighted(claim, realized, None);
    }

    /// [`Log::settle`] with a host weight. A weight of one is stored as absent.
    pub fn settle_weighted(
        &mut self,
        claim: impl Into<String>,
        realized: f64,
        weight: Option<f64>,
    ) {
        if !realized.is_finite() {
            return;
        }
        self.steps.push(Step::Settle {
            claim: claim.into(),
            realized,
            weight: recorded_weight(weight),
        });
    }

    /// Record the induced load measured for `actuator` on `resource`.
    /// A non-finite load is not a sample, so it is left out.
    /// The weight is absent, which is one.
    pub fn measure(
        &mut self,
        actuator: impl Into<String>,
        resource: impl Into<String>,
        induced: f64,
    ) {
        self.measure_weighted(actuator, resource, induced, None);
    }

    /// [`Log::measure`] with a host weight. A weight of one is stored as absent.
    pub fn measure_weighted(
        &mut self,
        actuator: impl Into<String>,
        resource: impl Into<String>,
        induced: f64,
        weight: Option<f64>,
    ) {
        if !induced.is_finite() {
            return;
        }
        self.steps.push(Step::Measure {
            actuator: actuator.into(),
            resource: resource.into(),
            induced,
            weight: recorded_weight(weight),
        });
    }

    /// Record that `claim` was retired.
    ///
    /// Replay drops that name's fidelity and the assertion settle would
    /// divide by. A name the governor has not stored changes nothing.
    pub fn retire(&mut self, claim: impl Into<String>) {
        self.steps.push(Step::Retire {
            claim: claim.into(),
        });
    }

    /// One line per recorded call, in that order.
    /// The same calls write the same text and do not choose effort.
    pub fn encode(&self) -> String {
        let mut out = String::new();
        for step in &self.steps {
            match step {
                Step::Decide {
                    observations,
                    claims,
                    caps,
                    focus,
                } => write_decide(&mut out, observations, claims, caps, focus.as_ref()),
                Step::Report {
                    actuator,
                    unit_cost,
                    weight,
                } => write_report(&mut out, actuator, *unit_cost, *weight),
                Step::Settle {
                    claim,
                    realized,
                    weight,
                } => write_settle(&mut out, claim, *realized, *weight),
                Step::Measure {
                    actuator,
                    resource,
                    induced,
                    weight,
                } => write_measure(&mut out, actuator, resource, *induced, *weight),
                Step::Retire { claim } => write_retire(&mut out, claim),
            }
            out.push('\n');
        }
        out
    }

    /// Calls written by [`Log::encode`].
    /// Parsing does not choose effort. A bad line returns nothing.
    pub fn parse(text: &str) -> Option<Self> {
        if text.is_empty() {
            return Some(Self::new());
        }
        let body = text.strip_suffix('\n').unwrap_or(text);
        if body.is_empty() {
            return None;
        }
        let mut steps = Vec::new();
        for line in body.split('\n') {
            if line.is_empty() {
                return None;
            }
            steps.push(parse_line(line)?);
        }
        Some(Self { steps })
    }

    /// Run the recorded calls and return each decision.
    /// The same actuators on a fresh governor repeat efforts and prices.
    pub fn replay(&self, governor: &mut Governor) -> Vec<Decision> {
        let mut decisions = Vec::new();
        for step in &self.steps {
            match step {
                Step::Decide {
                    observations,
                    claims,
                    caps,
                    focus,
                } => decisions.push(governor.decide_focus(
                    observations,
                    claims,
                    caps,
                    focus.as_ref(),
                )),
                Step::Report {
                    actuator,
                    unit_cost,
                    weight,
                } => {
                    let mut outcome = Outcome::measured(actuator, *unit_cost);
                    if let Some(weight) = weight {
                        outcome = outcome.weight(*weight);
                    }
                    governor.report(outcome);
                }
                Step::Settle {
                    claim,
                    realized,
                    weight,
                } => governor.settle_weighted(claim.as_str(), *realized, *weight),
                Step::Measure {
                    actuator,
                    resource,
                    induced,
                    weight,
                } => governor.measure_weighted(
                    actuator.as_str(),
                    resource.as_str(),
                    *induced,
                    *weight,
                ),
                Step::Retire { claim } => governor.retire(claim.as_str()),
            }
        }
        decisions
    }
}

fn write_decide(
    out: &mut String,
    observations: &[Observation],
    claims: &[Claim],
    caps: &[Cap],
    focus: Option<&Focus>,
) {
    out.push_str("decide ");
    push_list(out, "observations", observations, write_observation);
    out.push(';');
    push_list(out, "claims", claims, write_claim);
    out.push(';');
    push_list(out, "caps", caps, write_cap);
    if let Some(focus) = focus {
        out.push_str(";focus");
        if let Some(actuator) = &focus.actuator {
            out.push_str(" actuator=");
            push_escaped(out, actuator);
        }
        out.push_str(" debt=");
        push_quantity(out, focus.debt);
    }
}

fn recorded_weight(weight: Option<f64>) -> Option<f64> {
    match weight {
        Some(1.0) => None,
        other => other,
    }
}

fn write_weight(out: &mut String, weight: Option<f64>) {
    let Some(weight) = weight else {
        return;
    };
    if weight == 1.0 {
        return;
    }
    out.push_str(" weight=");
    push_number(out, weight);
}

fn write_report(out: &mut String, actuator: &str, unit_cost: f64, weight: Option<f64>) {
    out.push_str("report ");
    push_escaped(out, actuator);
    out.push('=');
    push_number(out, unit_cost);
    write_weight(out, weight);
}

fn write_settle(out: &mut String, claim: &str, realized: f64, weight: Option<f64>) {
    out.push_str("settle ");
    push_escaped(out, claim);
    out.push('=');
    push_number(out, realized);
    write_weight(out, weight);
}

fn write_retire(out: &mut String, claim: &str) {
    out.push_str("retire ");
    push_escaped(out, claim);
}

fn write_measure(
    out: &mut String,
    actuator: &str,
    resource: &str,
    induced: f64,
    weight: Option<f64>,
) {
    out.push_str("measure ");
    push_escaped(out, actuator);
    out.push(' ');
    push_escaped(out, resource);
    out.push('=');
    push_number(out, induced);
    write_weight(out, weight);
}

fn write_observation(out: &mut String, observation: &Observation) {
    push_escaped(out, &observation.resource);
    out.push('=');
    push_quantity(out, observation.pressure);
    if let Some(capacity) = observation.capacity {
        out.push_str(" capacity=");
        push_number(out, capacity);
    }
    if let Some(burstiness) = observation.burstiness {
        out.push_str(" burstiness=");
        push_number(out, burstiness);
    }
    write_weight(out, observation.weight);
}

fn write_claim(out: &mut String, claim: &Claim) {
    push_escaped(out, &claim.id);
    push_qty(out, "visibility", claim.visibility);
    push_qty(out, "deadline", claim.deadline);
    push_qty(out, "freshness_risk", claim.freshness_risk);
    push_qty(out, "future_saving", claim.future_saving);
    push_qty(out, "breadth", claim.breadth);
    push_qty(out, "cost", claim.cost);
    push_qty(out, "reusability", claim.reusability);
    push_qty(out, "cancelability", claim.cancelability);
    push_qty(out, "dependency", claim.dependency);
    push_qty(out, "slo", claim.slo_budget_ns);
    for actuator in &claim.actuators {
        out.push_str(" on=");
        push_escaped(out, actuator);
    }
    for name in &claim.after {
        out.push_str(" after=");
        push_escaped(out, name);
    }
    match claim.join {
        Join::Any => {}
        Join::All => out.push_str(" join=all"),
    }
}

fn write_cap(out: &mut String, cap: &Cap) {
    push_escaped(out, &cap.id);
    out.push('=');
    push_escaped(out, &cap.actuator);
    out.push('=');
    push_number(out, cap.max_effort);
}

fn push_qty(out: &mut String, name: &str, quantity: Quantity) {
    if quantity.get().is_none() {
        return;
    }
    out.push(' ');
    out.push_str(name);
    out.push('=');
    push_quantity(out, quantity);
}

fn push_list<T>(
    out: &mut String,
    tag: &str,
    items: impl IntoIterator<Item = T>,
    mut write: impl FnMut(&mut String, T),
) {
    out.push_str(tag);
    for (index, item) in items.into_iter().enumerate() {
        out.push(if index == 0 { ' ' } else { ',' });
        write(out, item);
    }
}

fn push_quantity(out: &mut String, quantity: Quantity) {
    match (quantity.provenance(), quantity.get()) {
        (Provenance::Measured, Some(value)) => {
            out.push_str("measured/");
            push_number(out, value);
        }
        (Provenance::Derived, Some(value)) => {
            out.push_str("derived/");
            push_number(out, value);
        }
        _ => out.push_str("absent"),
    }
}

// Debug spelling round-trips through f64's parser.
fn push_number(out: &mut String, value: f64) {
    out.push_str(&format!("{value:?}"));
}

fn push_escaped(out: &mut String, text: &str) {
    for ch in text.chars() {
        match ch {
            '\\' | ',' | '=' | ';' | ' ' => {
                out.push('\\');
                out.push(ch);
            }
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            other => out.push(other),
        }
    }
}

fn parse_line(line: &str) -> Option<Step> {
    if let Some(rest) = line.strip_prefix("decide ") {
        return parse_decide(rest);
    }
    if let Some(rest) = line.strip_prefix("report ") {
        return parse_report(rest);
    }
    if let Some(rest) = line.strip_prefix("settle ") {
        return parse_settle(rest);
    }
    if let Some(rest) = line.strip_prefix("measure ") {
        return parse_measure(rest);
    }
    if let Some(rest) = line.strip_prefix("retire ") {
        return parse_retire(rest);
    }
    None
}

fn parse_retire(mut rest: &str) -> Option<Step> {
    let claim = read_escaped(&mut rest, NAME_STOP)?;
    if rest.is_empty() {
        Some(Step::Retire { claim })
    } else {
        None
    }
}

fn parse_decide(mut rest: &str) -> Option<Step> {
    let observations = section(&mut rest, "observations", read_observation)?;
    semicolon(&mut rest)?;
    let claims = section(&mut rest, "claims", read_claim)?;
    semicolon(&mut rest)?;
    let caps = section(&mut rest, "caps", read_cap)?
        .into_iter()
        .flatten()
        .collect();
    let focus = if rest.is_empty() {
        None
    } else {
        semicolon(&mut rest)?;
        let parsed = read_focus(&mut rest)?;
        if !rest.is_empty() {
            return None;
        }
        Some(parsed)
    };
    Some(Step::Decide {
        observations,
        claims,
        caps,
        focus,
    })
}

fn read_focus(rest: &mut &str) -> Option<Focus> {
    let tail = rest.strip_prefix("focus")?;
    *rest = tail;
    let actuator = if let Some(tail) = rest.strip_prefix(" actuator=") {
        *rest = tail;
        Some(read_escaped(rest, NAME_STOP)?)
    } else {
        None
    };
    let tail = rest.strip_prefix(" debt=")?;
    *rest = tail;
    let debt = read_quantity(rest)?;
    Some(Focus { actuator, debt })
}

fn parse_report(mut rest: &str) -> Option<Step> {
    let actuator = read_escaped(&mut rest, NAME_STOP)?;
    let tail = rest.strip_prefix('=')?;
    rest = tail;
    let unit_cost = read_number(&mut rest)?;
    if !unit_cost.is_finite() {
        return None;
    }
    let weight = read_weight(&mut rest)?;
    if !rest.is_empty() {
        return None;
    }
    Some(Step::Report {
        actuator,
        unit_cost,
        weight,
    })
}

fn parse_settle(mut rest: &str) -> Option<Step> {
    let claim = read_escaped(&mut rest, NAME_STOP)?;
    let tail = rest.strip_prefix('=')?;
    rest = tail;
    let realized = read_number(&mut rest)?;
    if !realized.is_finite() {
        return None;
    }
    let weight = read_weight(&mut rest)?;
    if !rest.is_empty() {
        return None;
    }
    Some(Step::Settle {
        claim,
        realized,
        weight,
    })
}

fn parse_measure(mut rest: &str) -> Option<Step> {
    let actuator = read_escaped(&mut rest, NAME_STOP)?;
    let tail = rest.strip_prefix(' ')?;
    rest = tail;
    let resource = read_escaped(&mut rest, NAME_STOP)?;
    let tail = rest.strip_prefix('=')?;
    rest = tail;
    let induced = read_number(&mut rest)?;
    if !induced.is_finite() {
        return None;
    }
    let weight = read_weight(&mut rest)?;
    if !rest.is_empty() {
        return None;
    }
    Some(Step::Measure {
        actuator,
        resource,
        induced,
        weight,
    })
}

fn read_weight(rest: &mut &str) -> Option<Option<f64>> {
    if !rest.starts_with(" weight=") {
        return Some(None);
    }
    let tail = rest.strip_prefix(" weight=")?;
    *rest = tail;
    let value = read_number(rest)?;
    // A non-finite weight stays set, so replay ignores the reading.
    // An omitted weight is one vote. A finite value, including zero, stays.
    Some(Some(value))
}

const NAME_STOP: &[char] = &[' ', ',', ';', '='];

fn semicolon(rest: &mut &str) -> Option<()> {
    let tail = rest.strip_prefix(';')?;
    *rest = tail;
    Some(())
}

fn section<T>(
    rest: &mut &str,
    tag: &str,
    mut read: impl FnMut(&mut &str) -> Option<T>,
) -> Option<Vec<T>> {
    let tail = rest.strip_prefix(tag)?;
    *rest = tail;
    if rest.is_empty() || rest.starts_with(';') {
        return Some(Vec::new());
    }
    let tail = rest.strip_prefix(' ')?;
    *rest = tail;
    let mut items = Vec::new();
    loop {
        items.push(read(rest)?);
        if let Some(tail) = rest.strip_prefix(',') {
            *rest = tail;
            continue;
        }
        return Some(items);
    }
}

fn read_observation(rest: &mut &str) -> Option<Observation> {
    let resource = read_escaped(rest, NAME_STOP)?;
    let tail = rest.strip_prefix('=')?;
    *rest = tail;
    let pressure = read_quantity(rest)?;
    let capacity = if let Some(tail) = rest.strip_prefix(" capacity=") {
        *rest = tail;
        let value = read_number(rest)?;
        // A non-finite stock is absent. A finite value, including zero, stays.
        value.is_finite().then_some(value)
    } else {
        None
    };
    let burstiness = if let Some(tail) = rest.strip_prefix(" burstiness=") {
        *rest = tail;
        let value = read_number(rest)?;
        (value.is_finite() && value > 0.0).then_some(value)
    } else {
        None
    };
    let weight = read_weight(rest)?;
    Some(Observation {
        resource,
        pressure,
        capacity,
        weight: recorded_weight(weight),
        burstiness,
    })
}

fn read_cap(rest: &mut &str) -> Option<Option<Cap>> {
    let id = read_escaped(rest, NAME_STOP)?;
    let tail = rest.strip_prefix('=')?;
    *rest = tail;
    let actuator = read_escaped(rest, NAME_STOP)?;
    let tail = rest.strip_prefix('=')?;
    *rest = tail;
    let max_effort = read_number(rest)?;
    // A non-finite ceiling is absent. A finite value, including zero, stays.
    if !max_effort.is_finite() {
        return Some(None);
    }
    Some(Some(Cap {
        id,
        actuator,
        max_effort,
    }))
}

#[derive(Default)]
struct Seen {
    visibility: bool,
    deadline: bool,
    freshness_risk: bool,
    future_saving: bool,
    breadth: bool,
    cost: bool,
    reusability: bool,
    cancelability: bool,
    dependency: bool,
    slo: bool,
    join: bool,
}

enum Field {
    Visibility,
    Deadline,
    FreshnessRisk,
    FutureSaving,
    Breadth,
    Cost,
    Reusability,
    Cancelability,
    Dependency,
    Slo,
    On,
    After,
    Join,
}

fn read_claim(rest: &mut &str) -> Option<Claim> {
    let mut claim = Claim::named(read_escaped(rest, NAME_STOP)?);
    let mut seen = Seen::default();
    while rest.starts_with(' ') {
        *rest = &rest[1..];
        match read_field(rest)? {
            Field::Visibility => set_qty(&mut seen.visibility, &mut claim.visibility, rest)?,
            Field::Deadline => set_qty(&mut seen.deadline, &mut claim.deadline, rest)?,
            Field::FreshnessRisk => {
                set_qty(&mut seen.freshness_risk, &mut claim.freshness_risk, rest)?;
            }
            Field::FutureSaving => {
                set_qty(&mut seen.future_saving, &mut claim.future_saving, rest)?;
            }
            Field::Breadth => set_qty(&mut seen.breadth, &mut claim.breadth, rest)?,
            Field::Cost => set_qty(&mut seen.cost, &mut claim.cost, rest)?,
            Field::Reusability => set_qty(&mut seen.reusability, &mut claim.reusability, rest)?,
            Field::Cancelability => {
                set_qty(&mut seen.cancelability, &mut claim.cancelability, rest)?;
            }
            Field::Dependency => set_qty(&mut seen.dependency, &mut claim.dependency, rest)?,
            Field::Slo => set_qty(&mut seen.slo, &mut claim.slo_budget_ns, rest)?,
            Field::On => {
                let id = read_escaped(rest, NAME_STOP)?;
                if !claim.actuators.contains(&id) {
                    claim.actuators.push(id);
                }
            }
            Field::After => {
                let id = read_escaped(rest, NAME_STOP)?;
                if !claim.after.contains(&id) {
                    claim.after.push(id);
                }
            }
            Field::Join => {
                once(&mut seen.join)?;
                claim.join = read_join(rest)?;
            }
        }
    }
    Some(claim)
}

fn set_qty(flag: &mut bool, slot: &mut Quantity, rest: &mut &str) -> Option<()> {
    once(flag)?;
    *slot = read_quantity(rest)?;
    Some(())
}

fn once(flag: &mut bool) -> Option<()> {
    if *flag {
        None
    } else {
        *flag = true;
        Some(())
    }
}

fn read_field(rest: &mut &str) -> Option<Field> {
    let end = rest.find('=')?;
    if end == 0 {
        return None;
    }
    let field = match &rest[..end] {
        "visibility" => Field::Visibility,
        "deadline" => Field::Deadline,
        "freshness_risk" => Field::FreshnessRisk,
        "future_saving" => Field::FutureSaving,
        "breadth" => Field::Breadth,
        "cost" => Field::Cost,
        "reusability" => Field::Reusability,
        "cancelability" => Field::Cancelability,
        "dependency" => Field::Dependency,
        "slo" => Field::Slo,
        "on" => Field::On,
        "after" => Field::After,
        "join" => Field::Join,
        _ => return None,
    };
    *rest = &rest[end + 1..];
    Some(field)
}

fn read_join(rest: &mut &str) -> Option<Join> {
    let (join, tail) = if let Some(tail) = rest.strip_prefix("all") {
        (Join::All, tail)
    } else if let Some(tail) = rest.strip_prefix("any") {
        (Join::Any, tail)
    } else {
        return None;
    };
    if at_boundary(tail) {
        *rest = tail;
        Some(join)
    } else {
        None
    }
}

fn read_quantity(rest: &mut &str) -> Option<Quantity> {
    if let Some(tail) = rest.strip_prefix("absent") {
        if !at_boundary(tail) {
            return None;
        }
        *rest = tail;
        return Some(Quantity::absent());
    }
    if let Some(tail) = rest.strip_prefix("measured/") {
        *rest = tail;
        return Some(Quantity::measured(read_number(rest)?));
    }
    if let Some(tail) = rest.strip_prefix("derived/") {
        *rest = tail;
        return Some(Quantity::derived(read_number(rest)?));
    }
    None
}

fn at_boundary(tail: &str) -> bool {
    match tail.chars().next() {
        None | Some(' ' | ',' | ';') => true,
        Some(_) => false,
    }
}

fn read_number(rest: &mut &str) -> Option<f64> {
    let end = rest.find([' ', ',', ';']).unwrap_or(rest.len());
    if end == 0 {
        return None;
    }
    let (token, tail) = rest.split_at(end);
    let value = token.parse().ok()?;
    *rest = tail;
    Some(value)
}

fn read_escaped(rest: &mut &str, stop: &[char]) -> Option<String> {
    let mut out = String::new();
    while !rest.is_empty() && !stop.iter().any(|ch| rest.starts_with(*ch)) {
        if let Some(tail) = rest.strip_prefix('\\') {
            let mut chars = tail.chars();
            let decoded = match chars.next()? {
                '\\' => '\\',
                ',' => ',',
                '=' => '=',
                ';' => ';',
                ' ' => ' ',
                'n' => '\n',
                'r' => '\r',
                _ => return None,
            };
            out.push(decoded);
            *rest = chars.as_str();
        } else {
            let ch = rest.chars().next()?;
            out.push(ch);
            *rest = &rest[ch.len_utf8()..];
        }
    }
    Some(out)
}
