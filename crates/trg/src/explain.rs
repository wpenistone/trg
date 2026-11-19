use std::collections::BTreeMap;

use crate::decide::{ChangeHint, Decision, Refusal};
use crate::quantity::{Provenance, Quantity};
use crate::value::Contribution;

impl Decision {
    /// One stable line of efforts, prices, bounds, and refusal kinds.
    ///
    /// Encoding does not choose effort. The same record writes the same line.
    pub fn encode(&self) -> String {
        let mut out = String::new();
        push_pairs(
            &mut out,
            "efforts",
            &self.efforts,
            |out, (actuator, effort)| {
                push_escaped(out, actuator);
                out.push('=');
                push_number(out, *effort);
            },
        );
        out.push(';');
        push_pairs(
            &mut out,
            "prices",
            &self.prices,
            |out, (resource, price)| {
                push_escaped(out, resource);
                out.push('=');
                push_quantity(out, *price);
            },
        );
        out.push(';');
        push_pairs(&mut out, "bounds", &self.bound_by, |out, constraint| {
            push_escaped(out, constraint);
        });
        out.push(';');
        push_pairs(&mut out, "refusals", &self.refused, |out, refusal| {
            push_escaped(out, &refusal.actuator);
            out.push('=');
            push_escaped(out, &refusal.constraint);
            out.push('=');
            push_number(out, refusal.effort);
        });
        out
    }

    /// Efforts, prices, bounds, and refusal kinds written by [`Decision::encode`].
    ///
    /// Parsing does not choose effort. Fields left off the line come back empty.
    pub fn parse(line: &str) -> Option<Self> {
        let mut rest = line;
        let efforts = section(&mut rest, "efforts", read_effort)?
            .into_iter()
            .flatten()
            .collect();
        semicolon(&mut rest)?;
        let price_items = section(&mut rest, "prices", read_price)?;
        semicolon(&mut rest)?;
        let bound_by = section(&mut rest, "bounds", read_bound)?;
        semicolon(&mut rest)?;
        let refused = section(&mut rest, "refusals", read_refusal)?
            .into_iter()
            .flatten()
            .collect();
        if !rest.is_empty() {
            return None;
        }
        let mut prices = BTreeMap::new();
        for (resource, quantity) in price_items {
            if prices.insert(resource, quantity).is_some() {
                return None;
            }
        }
        Some(Self {
            efforts,
            prices,
            shadow_prices: BTreeMap::new(),
            pressure_center: BTreeMap::new(),
            pressure_spread: BTreeMap::new(),
            cost_center: BTreeMap::new(),
            cost_spread: BTreeMap::new(),
            contributions: Vec::new(),
            bound_by,
            refused,
            would_change_if: Vec::new(),
            scales: BTreeMap::new(),
            induced: BTreeMap::new(),
            fidelity: BTreeMap::new(),
            breadth: BTreeMap::new(),
            reusability: BTreeMap::new(),
            cancelability: BTreeMap::new(),
            cost: BTreeMap::new(),
            links: BTreeMap::new(),
            releases: Vec::new(),
            couplings: Vec::new(),
            focus_debt: None,
        })
    }

    /// One actuator from the fields this decision stores.
    ///
    /// `spends` is the resource that actuator spends. It selects stored
    /// entries. It is not a price. The issued effort is the amount in
    /// [`Decision::efforts`]. [`Release::target`](crate::Release::target) is
    /// written when that actuator has a release, and its
    /// [`Release::bound_by`](crate::Release::bound_by) is written when a cut
    /// is named. A hint is written when the name it stores is one of those
    /// cuts or `spends`. A refusal of this actuator writes the effort it
    /// asked. Induced load is written for a resource this actuator couples
    /// to or spends when that entry is stored. The scale of such a resource
    /// is written when the factor is stored and is not 1. A contribution
    /// with no actuator is written here, because that absent name is the
    /// full pull and the claim's actuator list is not on this decision. A
    /// contribution that names an actuator is written only when the name
    /// matches. Fidelity, links, breadth, reusability, cancelability, and
    /// cost are written for a claim written here when those maps have the
    /// claim. Each amount is the stored amount. The pull is not summed, the
    /// price is not rebuilt, and a product is not recomputed. An absent
    /// entry is left off. A missing load is not filled with zero.
    pub fn explain(&self, actuator: &str, spends: &str) -> String {
        let release = self.releases.iter().find(|item| item.actuator == actuator);
        let cuts = release.map(|item| item.bound_by.as_slice()).unwrap_or(&[]);

        let mut lines = Vec::new();
        let mut head = String::new();
        head.push_str(actuator);
        if let Some((_, effort)) = self.efforts.iter().find(|(id, _)| id == actuator) {
            head.push_str(" effort ");
            push_number(&mut head, *effort);
        }
        if let Some(release) = release {
            head.push_str(" target ");
            push_number(&mut head, release.target);
            if let Some(unbought) = release.unbought {
                head.push_str(" unbought ");
                push_number(&mut head, unbought);
            }
            if !cuts.is_empty() {
                head.push_str(" bound_by");
                for name in cuts {
                    head.push(' ');
                    head.push_str(name);
                }
            }
        }
        lines.push(head);

        for hint in &self.would_change_if {
            if hint_names(hint, cuts, spends) {
                lines.push(format!("{hint:?}"));
            }
        }

        for refusal in &self.refused {
            if refusal.actuator == actuator {
                push_named(&mut lines, "asked", &refusal.constraint, refusal.effort);
            }
        }

        let mut resources = vec![spends];
        for coupling in &self.couplings {
            if coupling.actuator == actuator && !resources.contains(&coupling.resource.as_str()) {
                resources.push(coupling.resource.as_str());
            }
        }
        for resource in &resources {
            if let Some(load) = self.induced.get(*resource) {
                push_named(&mut lines, "induced", resource, *load);
            }
        }
        for resource in &resources {
            if let Some(factor) = self.scales.get(*resource).copied()
                && factor != 1.0
            {
                push_named(&mut lines, "scales", resource, factor);
            }
        }

        let mut claims = Vec::new();
        for part in &self.contributions {
            if contribution_for(part, actuator) && !claims.contains(&part.claim.as_str()) {
                claims.push(part.claim.as_str());
            }
        }
        for part in &self.contributions {
            if !contribution_for(part, actuator) {
                continue;
            }
            let mut line = String::new();
            line.push_str(&part.claim);
            line.push(' ');
            line.push_str(&format!("{:?}", part.dimension));
            line.push(' ');
            push_number(&mut line, part.amount);
            lines.push(line);
        }
        for claim in claims {
            if let Some(value) = self.fidelity.get(claim) {
                push_named(&mut lines, "fidelity", claim, *value);
            }
            if let Some(value) = self.links.get(claim) {
                push_named(&mut lines, "links", claim, *value);
            }
            if let Some(value) = self.breadth.get(claim) {
                push_named(&mut lines, "breadth", claim, *value);
            }
            if let Some(value) = self.reusability.get(claim) {
                push_named(&mut lines, "reusability", claim, *value);
            }
            if let Some(value) = self.cancelability.get(claim) {
                push_named(&mut lines, "cancelability", claim, *value);
            }
            if let Some(value) = self.cost.get(claim) {
                push_named(&mut lines, "cost", claim, *value);
            }
        }

        if let Some(price) = self.prices.get(spends) {
            let mut line = format!("price {spends} ");
            push_quantity(&mut line, *price);
            lines.push(line);
        }
        if let Some(center) = self.pressure_center.get(spends) {
            let mut line = format!("pressure_center {spends} ");
            push_number(&mut line, *center);
            lines.push(line);
        }
        if let Some(spread) = self.pressure_spread.get(spends) {
            let mut line = format!("pressure_spread {spends} ");
            push_number(&mut line, *spread);
            lines.push(line);
        }
        if let Some(center) = self.cost_center.get(spends) {
            let mut line = format!("cost_center {spends} ");
            push_number(&mut line, *center);
            lines.push(line);
        }
        if let Some(spread) = self.cost_spread.get(spends) {
            let mut line = format!("cost_spread {spends} ");
            push_number(&mut line, *spread);
            lines.push(line);
        }

        lines.join("\n")
    }
}

fn hint_names(hint: &ChangeHint, cuts: &[String], spends: &str) -> bool {
    let named = match hint {
        ChangeHint::Relax { constraint } => constraint.as_str(),
        ChangeHint::ObservePressure { resource } => resource.as_str(),
    };
    named == spends || cuts.iter().any(|cut| cut == named)
}

fn contribution_for(part: &Contribution, actuator: &str) -> bool {
    match part.actuator.as_deref() {
        Some(named) => named == actuator,
        None => true,
    }
}

fn push_named(lines: &mut Vec<String>, label: &str, name: &str, value: f64) {
    let mut line = format!("{label} {name} ");
    push_number(&mut line, value);
    lines.push(line);
}

fn push_pairs<T>(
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

fn read_effort(rest: &mut &str) -> Option<Option<(String, f64)>> {
    let actuator = read_escaped(rest, &['=', ',', ';'])?;
    let tail = rest.strip_prefix('=')?;
    *rest = tail;
    let effort = read_number(rest)?;
    // A non-finite effort is absent. A finite value, including zero, stays.
    if !effort.is_finite() {
        return Some(None);
    }
    Some(Some((actuator, effort)))
}

fn read_price(rest: &mut &str) -> Option<(String, Quantity)> {
    let resource = read_escaped(rest, &['=', ',', ';'])?;
    let tail = rest.strip_prefix('=')?;
    *rest = tail;
    let quantity = if let Some(tail) = rest.strip_prefix("absent") {
        if !(tail.is_empty() || tail.starts_with(',') || tail.starts_with(';')) {
            return None;
        }
        *rest = tail;
        Quantity::absent()
    } else if let Some(tail) = rest.strip_prefix("measured/") {
        *rest = tail;
        Quantity::measured(read_number(rest)?)
    } else if let Some(tail) = rest.strip_prefix("derived/") {
        *rest = tail;
        Quantity::derived(read_number(rest)?)
    } else {
        return None;
    };
    Some((resource, quantity))
}

fn read_bound(rest: &mut &str) -> Option<String> {
    read_escaped(rest, &[',', ';'])
}

fn read_refusal(rest: &mut &str) -> Option<Option<Refusal>> {
    let actuator = read_escaped(rest, &['=', ',', ';'])?;
    let tail = rest.strip_prefix('=')?;
    *rest = tail;
    let constraint = read_escaped(rest, &['=', ',', ';'])?;
    let tail = rest.strip_prefix('=')?;
    *rest = tail;
    let effort = read_number(rest)?;
    // A non-finite asked effort is absent. A finite value, including zero, stays.
    if !effort.is_finite() {
        return Some(None);
    }
    Some(Some(Refusal {
        actuator,
        constraint,
        effort,
    }))
}

fn read_number(rest: &mut &str) -> Option<f64> {
    let end = rest.find([',', ';']).unwrap_or(rest.len());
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
