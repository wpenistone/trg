use std::fmt::Write;

use crate::decide::Decision;
use crate::log::Log;
use crate::session::Governor;
use crate::world::Actuator;

impl Log {
    /// Replay this log against fresh `actuators` and format a compact flight-recorder timeline.
    pub fn timeline_report(&self, actuators: impl IntoIterator<Item = Actuator>) -> String {
        let mut governor = Governor::new(actuators);
        let decisions = self.replay(&mut governor);
        format_timeline(&decisions)
    }
}

/// Format a slice of decisions into a compact human-readable flight-recorder table.
pub fn format_timeline(decisions: &[Decision]) -> String {
    if decisions.is_empty() {
        return String::from("(no decisions)\n");
    }
    let mut out = String::new();
    let _ = writeln!(out, "tick | efforts | prices | bounds | focus");
    let _ = writeln!(out, "-----+---------+--------+--------+------");
    for (idx, d) in decisions.iter().enumerate() {
        let efforts = join_efforts(&d.efforts);
        let prices = join_prices(d);
        let bounds = if d.bound_by.is_empty() {
            String::from("-")
        } else {
            d.bound_by.join(",")
        };
        let focus = d
            .focus_debt
            .map_or_else(|| String::from("-"), |f| format!("{f:.2}"));
        let _ = writeln!(out, "{idx:>4} | {efforts} | {prices} | {bounds} | {focus}");
    }
    out
}

fn join_efforts(efforts: &[(String, f64)]) -> String {
    if efforts.is_empty() {
        return String::from("-");
    }
    let mut parts = Vec::with_capacity(efforts.len());
    for (id, val) in efforts {
        parts.push(format!("{id}={val:.3}"));
    }
    parts.join(" ")
}

fn join_prices(decision: &Decision) -> String {
    let mut parts = Vec::new();
    for (res, qty) in &decision.prices {
        if let Some(v) = qty.get() {
            parts.push(format!("{res}={v:.2}"));
        }
    }
    if parts.is_empty() {
        String::from("-")
    } else {
        parts.join(" ")
    }
}
