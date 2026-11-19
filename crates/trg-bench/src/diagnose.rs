use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use trg::{Actuator, Governor, Log, Reason, Resource, format_timeline};

use crate::agent::{AgentResponse, ScenarioReport, Verdict};
use crate::history::RunStore;
use crate::manifest::BenchManifest;
use crate::runner::run_check;
use crate::stats::thermal_drift_ratio;

const MAX_FLIGHT_FILE_BYTES: u64 = 16 * 1024 * 1024;
const MAX_TIMELINE_ROWS: usize = 64;

/// Decoded and replayed `.trgl` flight-recorder summary with incidents and causal root causes.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct FlightInspection {
    pub path: String,
    pub binary_bytes: usize,
    pub steps: usize,
    pub decide_ticks: usize,
    pub actuators: Vec<String>,
    pub incidents: Vec<String>,
    pub root_causes: Vec<String>,
    pub timeline: String,
}

/// One prioritized root-cause finding emitted by `trg diagnose`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DiagnosticFinding {
    pub severity: String,
    pub category: String,
    pub scenario: String,
    pub evidence: String,
    pub action: String,
}

/// Structured root-cause diagnosis correlating benchmark telemetry with `.trgl` flight traces.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DiagnosticReport {
    pub schema_version: u32,
    pub project: String,
    pub run_id: String,
    pub verdict: Verdict,
    pub summary: String,
    pub findings: Vec<DiagnosticFinding>,
    pub flights: Vec<FlightInspection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_command: Option<String>,
}

/// Decode, replay, and extract structured incidents, root causes, and timeline from a `.trgl` file.
pub fn inspect_flight_file(path: impl AsRef<Path>) -> Result<FlightInspection, String> {
    let path = path.as_ref();
    let meta = std::fs::metadata(path).map_err(|e| format!("stat failed: {e}"))?;
    if meta.len() > MAX_FLIGHT_FILE_BYTES {
        return Err(format!(
            "flight file exceeds {} byte safety cap",
            MAX_FLIGHT_FILE_BYTES
        ));
    }
    let bytes = std::fs::read(path).map_err(|e| format!("read failed: {e}"))?;
    let log = Log::decode_compact(&bytes)
        .ok_or_else(|| "invalid or oversized .trgl compact flight-recorder binary".to_string())?;

    let text = log.encode();
    let actuators = discover_actuators(&text);
    let mut gov = Governor::new(actuators.iter().map(|id| {
        Actuator::new(id, Resource::CPU, 1.0, 0.25)
            .couples(Resource::MEMORY, 0.0)
            .couples(Resource::IO, 0.0)
            .couples(Resource::POWER, 0.25)
    }));
    let decisions = log.replay(&mut gov);

    let mut incidents = Vec::new();
    let mut cause_set = BTreeSet::new();
    let mut prev_efforts: Vec<(String, f64)> = Vec::new();
    for (tick, dec) in decisions.iter().enumerate() {
        if !dec.bound_by.is_empty() {
            incidents.push(format!("tick {tick}: bound_by={}", dec.bound_by.join(",")));
        }
        if let Some(debt) = dec.focus_debt
            && debt > 0.0
        {
            incidents.push(format!("tick {tick}: focus_debt={debt:.3}"));
        }
        for (act, eff) in &dec.efforts {
            if let Some((_, prev)) = prev_efforts.iter().find(|(a, _)| a == act) {
                let swing = (eff - prev).abs() / prev.abs().max(1.0);
                if swing >= 0.35 {
                    incidents.push(format!(
                        "tick {tick}: effort_swing {act} {prev:.3} -> {eff:.3}"
                    ));
                }
            }
            for reason in dec.reasons(act) {
                if !matches!(reason, Reason::Nominal) {
                    cause_set.insert(format!("{act}: {reason}"));
                }
            }
        }
        prev_efforts = dec.efforts.clone();
    }

    let timeline_full = format_timeline(&decisions);
    let timeline = timeline_full
        .lines()
        .take(MAX_TIMELINE_ROWS + 2)
        .collect::<Vec<_>>()
        .join("\n");

    Ok(FlightInspection {
        path: path.display().to_string(),
        binary_bytes: bytes.len(),
        steps: log.len(),
        decide_ticks: decisions.len(),
        actuators,
        incidents,
        root_causes: cause_set.into_iter().collect(),
        timeline,
    })
}

/// Diagnose regressions, tail spikes, noise, energy, or contention from latest run + `.trgl` traces.
pub fn run_diagnose(
    manifest: &BenchManifest,
    suite_name: &str,
    fast: bool,
    explicit_flight: Option<&Path>,
) -> DiagnosticReport {
    if let Err(msg) = manifest.validate() {
        return DiagnosticReport {
            schema_version: 1,
            project: manifest.project.clone(),
            run_id: String::from("error"),
            verdict: Verdict::InfraError,
            summary: msg,
            findings: Vec::new(),
            flights: Vec::new(),
            next_command: Some(String::from("trg doctor")),
        };
    }

    let store = RunStore::new(&manifest.state_dir);
    let latest = store
        .load_latest_run(&manifest.project)
        .ok()
        .flatten()
        .unwrap_or_else(|| run_check(manifest, suite_name, fast));

    let flight_paths = collect_flight_paths(manifest, explicit_flight);
    let mut flights = Vec::new();
    for path in flight_paths {
        if let Ok(insp) = inspect_flight_file(&path) {
            flights.push(insp);
        }
    }

    let findings = analyze_run(manifest, &latest, &flights);
    let summary = if findings.is_empty() {
        format!(
            "{} diagnosed clean ({} scenarios, {} flight traces)",
            manifest.project,
            latest.scenarios.len(),
            flights.len()
        )
    } else {
        format!(
            "{} diagnosis found {} issue(s) across {} scenario(s) and {} flight trace(s)",
            manifest.project,
            findings.len(),
            latest.scenarios.len(),
            flights.len()
        )
    };
    let next_command = if findings.iter().any(|f| f.category == "thermal_drift") {
        Some(String::from("trg confirm --remote <bare-metal-worker>"))
    } else if findings.is_empty() {
        Some(String::from("trg confirm"))
    } else {
        Some(String::from("trg screen"))
    };

    DiagnosticReport {
        schema_version: 1,
        project: manifest.project.clone(),
        run_id: latest.run_id,
        verdict: latest.verdict,
        summary,
        findings,
        flights,
        next_command,
    }
}

fn analyze_run(
    manifest: &BenchManifest,
    run: &AgentResponse,
    flights: &[FlightInspection],
) -> Vec<DiagnosticFinding> {
    let mut findings = Vec::new();
    for rep in &run.scenarios {
        diagnose_scenario(manifest, rep, &mut findings);
    }
    for fl in flights {
        if !fl.incidents.is_empty() || !fl.root_causes.is_empty() {
            findings.push(DiagnosticFinding {
                severity: "medium".into(),
                category: "governor_flight".into(),
                scenario: fl.path.clone(),
                evidence: format!(
                    "{} incidents; causes: {}",
                    fl.incidents.len(),
                    fl.root_causes
                        .iter()
                        .take(4)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(" | ")
                ),
                action: "Review bound constraints, focus debt cuts, or policy budgets in `.trgl` timeline.".into(),
            });
        }
    }
    findings
}

fn diagnose_scenario(
    manifest: &BenchManifest,
    rep: &ScenarioReport,
    out: &mut Vec<DiagnosticFinding>,
) {
    let gates = &manifest.gates;
    if !rep.correctness_ok {
        out.push(DiagnosticFinding {
            severity: "critical".into(),
            category: "correctness".into(),
            scenario: rep.scenario_id.clone(),
            evidence: format!("digest `{}` diverged from baseline/expected", rep.digest),
            action: "Fix semantic output divergence before trusting any performance result.".into(),
        });
    }
    if let Some(drift) = thermal_drift_ratio(&rep.raw_wall_us)
        && drift > gates.max_relative_mad.max(0.15)
    {
        out.push(DiagnosticFinding {
            severity: "high".into(),
            category: "thermal_drift".into(),
            scenario: rep.scenario_id.clone(),
            evidence: format!(
                "last quarter slowed {:.1}% vs first quarter under `{}`",
                drift * 100.0,
                rep.load_profile
            ),
            action: "Increase warmup or run on a frequency-pinned bare-metal worker.".into(),
        });
    }
    if rep.wall_us.relative_mad > gates.max_relative_mad {
        out.push(DiagnosticFinding {
            severity: "high".into(),
            category: "noise".into(),
            scenario: rep.scenario_id.clone(),
            evidence: format!(
                "relative MAD {:.3} exceeded gate {:.3}",
                rep.wall_us.relative_mad, gates.max_relative_mad
            ),
            action: "Close background apps, plug into AC, or confirm on an isolated worker.".into(),
        });
    }
    if rep.sensors.major_page_faults_total.is_some_and(|m| m > 0) {
        out.push(DiagnosticFinding {
            severity: "high".into(),
            category: "major_page_faults".into(),
            scenario: rep.scenario_id.clone(),
            evidence: format!(
                "{} major page faults recorded (disk/swap stall)",
                rep.sensors.major_page_faults_total.unwrap_or(0)
            ),
            action: "Pre-fault working set, reduce RSS, or disable swap on benchmark host.".into(),
        });
    }
    if rep.wall_us.p50 > 0.0 && rep.wall_us.p95 / rep.wall_us.p50 > 2.5 {
        out.push(DiagnosticFinding {
            severity: "medium".into(),
            category: "tail_latency".into(),
            scenario: rep.scenario_id.clone(),
            evidence: format!(
                "p95/p50 tail ratio is {:.2}x (p50={:.1}us, p95={:.1}us)",
                rep.wall_us.p95 / rep.wall_us.p50,
                rep.wall_us.p50,
                rep.wall_us.p95
            ),
            action: "Inspect allocator pauses, GC, lock contention, or governor thread churn."
                .into(),
        });
    }
    if let Some(deg) = rep.contention_degradation
        && deg > gates.max_contention_degradation.unwrap_or(1.5)
    {
        out.push(DiagnosticFinding {
            severity: "high".into(),
            category: "contention".into(),
            scenario: rep.scenario_id.clone(),
            evidence: format!(
                "p95 degraded {:.2}x under `{}` vs quiet baseline",
                deg, rep.load_profile
            ),
            action:
                "Attach `trg-host` `Task::slo` / `WorkClass` and `PeerMesh` cooperative yielding."
                    .into(),
        });
    }
    if let Some(ref paired) = rep.paired
        && let Some(ref sd) = paired.sensor_delta
    {
        if sd.rss_delta_mb.is_some_and(|d| d > 16.0) {
            out.push(DiagnosticFinding {
                severity: "medium".into(),
                category: "rss_growth".into(),
                scenario: rep.scenario_id.clone(),
                evidence: format!(
                    "candidate peak RSS grew +{:.1} MiB vs baseline",
                    sd.rss_delta_mb.unwrap_or(0.0)
                ),
                action: "Check buffer retention or register caches with `Reclaimable`.".into(),
            });
        }
        if sd.joules_per_op_delta.is_some_and(|d| d > 0.0)
            && rep
                .baseline_sensors
                .as_ref()
                .and_then(|b| b.joules_per_op)
                .is_some_and(|bj| bj > 0.0 && sd.joules_per_op_delta.unwrap_or(0.0) / bj > 0.15)
        {
            out.push(DiagnosticFinding {
                severity: "medium".into(),
                category: "energy_regression".into(),
                scenario: rep.scenario_id.clone(),
                evidence: format!(
                    "energy/op increased +{:.4} J vs baseline",
                    sd.joules_per_op_delta.unwrap_or(0.0)
                ),
                action:
                    "Profile thread over-subscription or E-core Race-to-Sleep energy crossover."
                        .into(),
            });
        }
    }
}

fn collect_flight_paths(manifest: &BenchManifest, explicit: Option<&Path>) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(p) = explicit
        && p.exists()
    {
        paths.push(p.to_path_buf());
    }
    if let Ok(env_p) = std::env::var("TRG_FLIGHT_OUT") {
        let p = PathBuf::from(env_p);
        if p.exists() && !paths.contains(&p) {
            paths.push(p);
        }
    }
    let inc_dir = manifest.state_dir.join("incidents");
    if let Ok(rd) = std::fs::read_dir(inc_dir) {
        let mut found: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.extension().and_then(|s| s.to_str()) == Some("trgl"))
            .collect();
        found.sort();
        for p in found.into_iter().rev().take(4) {
            if !paths.contains(&p) {
                paths.push(p);
            }
        }
    }
    paths
}

fn discover_actuators(encoded_log: &str) -> Vec<String> {
    let mut set = BTreeSet::new();
    for line in encoded_log.lines() {
        if let Some(rest) = line.strip_prefix("report ")
            && let Some((act, _)) = rest.split_once('=')
            && !act.is_empty()
        {
            set.insert(unescape_log_token(act));
        } else if let Some(rest) = line.strip_prefix("measure ")
            && let Some(act) = rest.split_whitespace().next()
            && !act.is_empty()
        {
            set.insert(unescape_log_token(act));
        } else {
            for tok in line.split([' ', ';', ',']) {
                if let Some(act) = tok
                    .strip_prefix("on=")
                    .or_else(|| tok.strip_prefix("actuator="))
                    && !act.is_empty()
                {
                    set.insert(unescape_log_token(act));
                }
            }
        }
    }
    set.into_iter().collect()
}

fn unescape_log_token(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                match next {
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    other => out.push(other),
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}
