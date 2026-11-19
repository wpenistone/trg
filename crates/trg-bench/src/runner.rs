use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use trg_host::{EnergyScope, HardwareProfile, ProcessSnap, live_clock_ratio};

use crate::adapter::{SubjectAdapter, build_adapter};
use crate::agent::{
    AgentResponse, HostIdentity, Recommendation, ScenarioReport, SensorSummary, Verdict,
    compare_sensors,
};
use crate::history::RunStore;
use crate::load::LoadGuard;
use crate::manifest::{BenchManifest, GateConfig, LoadKind, ScenarioSpec, SuiteConfig};
use crate::stats::{Dist, PairedComparison, thermal_drift_ratio};

const DEFAULT_TDP_WATTS: f64 = 45.0;
const MIN_P99_SAMPLES: usize = 100;

/// Inspect host hardware, OS sensors, and isolation readiness for trustworthy benchmarking.
pub fn run_doctor(fast: bool) -> AgentResponse {
    let host = HostIdentity::capture(fast);
    let p0 = ProcessSnap::capture();
    let sys = trg_host::SystemSnap::capture();
    let mut recs = Vec::new();
    let mut reasons = Vec::new();

    if sys.ac_power == Some(false) {
        reasons.push("on_battery".into());
        recs.push(Recommendation {
            code: "ac_power".into(),
            priority: "high".into(),
            message: "Plug into AC power or submit to a dedicated bare-metal worker (`--remote`) to avoid DVFS noise.".into(),
        });
    }
    if p0.cpu_ns.is_none() {
        reasons.push("missing_cpu_sensor".into());
    }
    if p0.energy_uj.is_none() {
        recs.push(Recommendation {
            code: "energy_sensor_unavailable".into(),
            priority: "low".into(),
            message: "Hardware energy counter unavailable; falling back to DVFS-estimated energy alongside wall/CPU/RSS.".into(),
        });
    }
    if host.git_dirty {
        reasons.push("git_dirty".into());
        recs.push(Recommendation {
            code: "clean_git".into(),
            priority: "medium".into(),
            message: "Working tree has uncommitted changes; confirm runs should target a clean commit or remote worker.".into(),
        });
    }

    AgentResponse {
        schema_version: 1,
        run_id: make_run_id("doctor"),
        project: String::from("host"),
        suite: String::from("doctor"),
        verdict: Verdict::Ready,
        summary: format!(
            "host ready: {}/{} {}p ({}P+{}E)/{}l cores, LLC={}MiB, fork_join={}ns, mem_avail={:?}MiB",
            host.os,
            host.arch,
            host.physical_cores,
            host.performance_cores,
            host.efficiency_cores,
            host.logical_cores,
            host.llc_bytes / (1024 * 1024),
            host.fork_join_ns,
            sys.mem_avail_bytes.map(|b| b / (1024 * 1024))
        ),
        reason_codes: reasons,
        next_action: String::from("record_baseline_or_run_screen"),
        next_command: Some(String::from("trg baseline")),
        recommendations: recs,
        host,
        scenarios: Vec::new(),
        calibration_path: None,
    }
}

/// Record a verified per-project baseline into `.trg/baseline-<project>.json` and optionally export calibration.
pub fn run_baseline(manifest: &BenchManifest, suite_name: &str, fast: bool) -> AgentResponse {
    if let Err(msg) = manifest.validate() {
        return AgentResponse::infra_error(&manifest.project, msg);
    }
    let suite = effective_suite(&manifest.suite(suite_name), &manifest.gates);
    let mut adapter = match build_adapter(&manifest.subject) {
        Ok(a) => a,
        Err(msg) => return AgentResponse::infra_error(&manifest.project, msg),
    };
    let host = HostIdentity::capture(fast);
    let scenarios =
        match measure_single(&manifest.scenarios, &suite, host.clock_hz, adapter.as_mut()) {
            Ok(s) => s,
            Err(msg) => return AgentResponse::infra_error(&manifest.project, msg),
        };
    adapter.teardown();

    let cal_path = maybe_export_calibration(manifest, &scenarios, fast);
    let response = AgentResponse {
        schema_version: 1,
        run_id: make_run_id("base"),
        project: manifest.project.clone(),
        suite: suite_name.to_owned(),
        verdict: Verdict::BaselineRecorded,
        summary: format!(
            "baseline recorded for {} ({} scenario runs)",
            manifest.project,
            scenarios.len()
        ),
        reason_codes: Vec::new(),
        next_action: String::from("edit_and_screen"),
        next_command: Some(String::from("trg screen")),
        recommendations: Vec::new(),
        host,
        scenarios,
        calibration_path: cal_path,
    };

    let store = RunStore::new(&manifest.state_dir);
    if let Err(msg) = store.save_baseline_for(&manifest.project, &response) {
        return AgentResponse::infra_error(&manifest.project, msg);
    }
    response
}

/// Execute `screen`, `confirm`, or `resilience` against either live paired baseline or stored baseline.
pub fn run_check(manifest: &BenchManifest, suite_name: &str, fast: bool) -> AgentResponse {
    if let Err(msg) = manifest.validate() {
        return AgentResponse::infra_error(&manifest.project, msg);
    }
    let suite = effective_suite(&manifest.suite(suite_name), &manifest.gates);
    let host = HostIdentity::capture(fast);
    let store = RunStore::new(&manifest.state_dir);

    let response = if let Some(ref base_cfg) = manifest.baseline_subject {
        let mut base_adapter = match build_adapter(base_cfg) {
            Ok(a) => a,
            Err(msg) => return AgentResponse::infra_error(&manifest.project, msg),
        };
        let mut cand_adapter = match build_adapter(&manifest.subject) {
            Ok(a) => a,
            Err(msg) => return AgentResponse::infra_error(&manifest.project, msg),
        };
        let res = run_in_process_paired(
            &manifest.project,
            suite_name,
            &manifest.scenarios,
            &suite,
            &manifest.gates,
            host,
            base_adapter.as_mut(),
            cand_adapter.as_mut(),
        );
        base_adapter.teardown();
        cand_adapter.teardown();
        res
    } else {
        let stored_base = match store.load_baseline_for(&manifest.project) {
            Ok(Some(b)) => b,
            Ok(None) => {
                return AgentResponse {
                    schema_version: 1,
                    run_id: make_run_id("nobase"),
                    project: manifest.project.clone(),
                    suite: suite_name.to_owned(),
                    verdict: Verdict::InfraError,
                    summary: "no baseline recorded yet and no baseline_subject configured".into(),
                    reason_codes: vec!["baseline_required".into()],
                    next_action: "record_baseline".into(),
                    next_command: Some("trg baseline".into()),
                    recommendations: Vec::new(),
                    host,
                    scenarios: Vec::new(),
                    calibration_path: None,
                };
            }
            Err(msg) => return AgentResponse::infra_error(&manifest.project, msg),
        };

        if !host.hardware_compatible(&stored_base.host) {
            return AgentResponse {
                schema_version: 1,
                run_id: make_run_id("incomp"),
                project: manifest.project.clone(),
                suite: suite_name.to_owned(),
                verdict: Verdict::Incomparable,
                summary: format!(
                    "host mismatch vs baseline ({}/{} {}p vs {}/{} {}p)",
                    host.os,
                    host.arch,
                    host.physical_cores,
                    stored_base.host.os,
                    stored_base.host.arch,
                    stored_base.host.physical_cores
                ),
                reason_codes: vec!["hardware_mismatch".into()],
                next_action: "record_baseline_on_same_host".into(),
                next_command: Some("trg baseline".into()),
                recommendations: Vec::new(),
                host,
                scenarios: Vec::new(),
                calibration_path: None,
            };
        }

        let mut cand_adapter = match build_adapter(&manifest.subject) {
            Ok(a) => a,
            Err(msg) => return AgentResponse::infra_error(&manifest.project, msg),
        };
        let mut scenarios = match measure_single(
            &manifest.scenarios,
            &suite,
            host.clock_hz,
            cand_adapter.as_mut(),
        ) {
            Ok(s) => s,
            Err(msg) => return AgentResponse::infra_error(&manifest.project, msg),
        };
        cand_adapter.teardown();

        let alpha = 0.05 / (scenarios.len().max(1) as f64);
        for report in &mut scenarios {
            if let Some(base_rep) = stored_base.scenarios.iter().find(|b| {
                b.scenario_id == report.scenario_id && b.load_profile == report.load_profile
            }) {
                let expected = manifest
                    .scenarios
                    .iter()
                    .find(|s| s.id == report.scenario_id)
                    .and_then(|s| s.expected_digest.as_deref())
                    .unwrap_or(&base_rep.digest);
                report.correctness_ok =
                    report.correctness_ok && !report.digest.is_empty() && report.digest == expected;
                report.baseline_sensors = Some(base_rep.sensors.clone());
                if !base_rep.raw_wall_us.is_empty() && !report.raw_wall_us.is_empty() {
                    let mut cmp = PairedComparison::compute_unpaired(
                        &base_rep.raw_wall_us,
                        &report.raw_wall_us,
                        manifest.gates.min_effect_fraction,
                        alpha,
                    );
                    cmp.sensor_delta = Some(compare_sensors(&base_rep.sensors, &report.sensors));
                    report.paired = Some(cmp);
                }
            }
        }

        evaluate_reports(
            &manifest.project,
            suite_name,
            &manifest.gates,
            host,
            scenarios,
        )
    };

    let mut response = response;
    if matches!(
        response.verdict,
        Verdict::Improve | Verdict::Promising | Verdict::BaselineRecorded
    ) {
        response.calibration_path = maybe_export_calibration(manifest, &response.scenarios, fast);
    }
    let _ = store.record_run(&response);
    response
}

/// Embeddable in-process interleaved paired A/B runner for microsecond Rust libraries.
#[allow(clippy::too_many_arguments)]
pub fn run_in_process_paired(
    project: &str,
    suite_name: &str,
    scenarios: &[ScenarioSpec],
    suite: &SuiteConfig,
    gates: &GateConfig,
    host: HostIdentity,
    baseline: &mut dyn SubjectAdapter,
    candidate: &mut dyn SubjectAdapter,
) -> AgentResponse {
    let suite = effective_suite(suite, gates);
    let profiles = if suite.load_profiles.is_empty() {
        vec![LoadKind::Quiet]
    } else {
        suite.load_profiles.clone()
    };

    let total_tests = scenarios.len().saturating_mul(profiles.len()).max(1);
    let alpha = 0.05 / (total_tests as f64);
    let mut reports = Vec::new();
    for load in profiles {
        let load_guard = LoadGuard::start(load);
        for spec in scenarios {
            if let Err(msg) = baseline.prepare(spec) {
                return AgentResponse::infra_error(project, format!("baseline prepare: {msg}"));
            }
            if let Err(msg) = candidate.prepare(spec) {
                return AgentResponse::infra_error(project, format!("candidate prepare: {msg}"));
            }
            for w in 0..suite.warmup_iters {
                if let Err(msg) = baseline.run_once_iter(spec, w) {
                    return AgentResponse::infra_error(project, format!("baseline warmup: {msg}"));
                }
                if let Err(msg) = candidate.run_once_iter(spec, w) {
                    return AgentResponse::infra_error(project, format!("candidate warmup: {msg}"));
                }
            }

            let mut base_us = Vec::with_capacity(suite.sample_iters);
            let mut cand_us = Vec::with_capacity(suite.sample_iters);
            let mut last_cand_digest = String::new();
            let mut all_digests_ok = suite.sample_iters > 0;
            let mut custom_metrics = BTreeMap::new();
            let mut base_acc = SensorAcc::new(host.clock_hz);
            let mut cand_acc = SensorAcc::new(host.clock_hz);

            for i in 0..suite.sample_iters {
                // ABBA interleaving cancels linear thermal drift across iterations.
                let cand_first = suite.paired_interleave && (i % 2 == 1);
                let (t_b, out_b, t_c, out_c) = if cand_first {
                    let (t_c, out_c) = match timed_run(candidate, spec, i, Some(&mut cand_acc)) {
                        Ok(v) => v,
                        Err(msg) => return AgentResponse::infra_error(project, msg),
                    };
                    let (t_b, out_b) = match timed_run(baseline, spec, i, Some(&mut base_acc)) {
                        Ok(v) => v,
                        Err(msg) => return AgentResponse::infra_error(project, msg),
                    };
                    (t_b, out_b, t_c, out_c)
                } else {
                    let (t_b, out_b) = match timed_run(baseline, spec, i, Some(&mut base_acc)) {
                        Ok(v) => v,
                        Err(msg) => return AgentResponse::infra_error(project, msg),
                    };
                    let (t_c, out_c) = match timed_run(candidate, spec, i, Some(&mut cand_acc)) {
                        Ok(v) => v,
                        Err(msg) => return AgentResponse::infra_error(project, msg),
                    };
                    (t_b, out_b, t_c, out_c)
                };
                base_us.push(t_b);
                cand_us.push(t_c);
                let expected = spec.expected_digest.as_deref().unwrap_or(&out_b.digest);
                if out_c.digest.is_empty() || out_c.digest != expected {
                    all_digests_ok = false;
                }
                last_cand_digest = out_c.digest;
                custom_metrics = out_c.custom_metrics;
            }

            let base_sensors = base_acc.finish();
            let cand_sensors = cand_acc.finish();
            let mut paired = PairedComparison::compute_with_alpha(
                &base_us,
                &cand_us,
                gates.min_effect_fraction,
                alpha,
            );
            paired.sensor_delta = Some(compare_sensors(&base_sensors, &cand_sensors));
            reports.push(ScenarioReport {
                scenario_id: spec.id.clone(),
                actuator: spec.actuator.clone(),
                load_profile: load.as_str().to_owned(),
                units: spec.units,
                wall_us: Dist::from_values(&cand_us),
                digest: last_cand_digest,
                correctness_ok: all_digests_ok,
                sensors: cand_sensors,
                baseline_sensors: Some(base_sensors),
                contention_degradation: None,
                paired: Some(paired),
                raw_wall_us: cand_us,
                custom_metrics,
            });
        }
        let _ = load_guard.drain();
    }

    evaluate_reports(project, suite_name, gates, host, reports)
}

/// Export verified per-scenario DVFS-normalized timings + `HardwareProfile` for `trg_host`.
pub fn export_governor_calibration(
    project: &str,
    scenarios: &[ScenarioReport],
    path: impl AsRef<Path>,
) -> Result<(), String> {
    export_governor_calibration_with_probe(project, scenarios, path, true)
}

/// Export calibration snapshot honoring `fast` (`true` uses `HardwareProfile::current()`, avoiding blocking probe).
pub fn export_governor_calibration_with_probe(
    project: &str,
    scenarios: &[ScenarioReport],
    path: impl AsRef<Path>,
    fast: bool,
) -> Result<(), String> {
    let hw = if fast {
        HardwareProfile::current()
    } else {
        HardwareProfile::probe()
    };
    let clock_scale = live_clock_ratio(hw.clock_hz).unwrap_or(1.0);
    let mut out = format!("{}\n", hw.to_snapshot());
    for rep in scenarios {
        if rep.load_profile != "quiet" || !rep.correctness_ok {
            continue;
        }
        let ref_us = rep
            .sensors
            .cpu_us_p50
            .filter(|&c| c.is_finite() && c > 0.0)
            .unwrap_or(rep.wall_us.p50);
        if !ref_us.is_finite() || ref_us <= 0.0 {
            continue;
        }
        let ns_per_unit = (ref_us * 1_000.0 * clock_scale) / (rep.units.max(1) as f64);
        let actuator = rep.actuator.as_deref().unwrap_or(project);
        out.push_str(&format!(
            "unit_ns {} {} {ns_per_unit}\n",
            encode_cal_token(actuator),
            encode_cal_token(&rep.scenario_id)
        ));
    }
    let path = path.as_ref();
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("failed to create {}: {e}", parent.display()))?;
    }
    std::fs::write(path, out).map_err(|e| format!("failed to write {}: {e}", path.display()))
}

fn effective_suite(suite: &SuiteConfig, gates: &GateConfig) -> SuiteConfig {
    let mut out = suite.clone();
    if gates.max_p99_ms.is_some() && out.sample_iters < MIN_P99_SAMPLES {
        out.sample_iters = MIN_P99_SAMPLES;
    }
    out
}

fn maybe_export_calibration(
    manifest: &BenchManifest,
    scenarios: &[ScenarioReport],
    fast: bool,
) -> Option<String> {
    let path = manifest.calibration_output.as_ref()?;
    export_governor_calibration_with_probe(&manifest.project, scenarios, path, fast)
        .ok()
        .map(|()| path.display().to_string())
}

fn measure_single(
    scenarios: &[ScenarioSpec],
    suite: &SuiteConfig,
    clock_hz: f64,
    adapter: &mut dyn SubjectAdapter,
) -> Result<Vec<ScenarioReport>, String> {
    let profiles = if suite.load_profiles.is_empty() {
        vec![LoadKind::Quiet]
    } else {
        suite.load_profiles.clone()
    };
    let mut reports = Vec::new();
    for load in profiles {
        let load_guard = LoadGuard::start(load);
        for spec in scenarios {
            adapter.prepare(spec)?;
            for w in 0..suite.warmup_iters {
                let _ = adapter.run_once_iter(spec, w)?;
            }
            let mut wall_us = Vec::with_capacity(suite.sample_iters);
            let mut first_digest: Option<String> = None;
            let mut all_digests_ok = suite.sample_iters > 0;
            let mut custom_metrics = BTreeMap::new();
            let mut sensor_acc = SensorAcc::new(clock_hz);
            for i in 0..suite.sample_iters {
                let (us, out) = timed_run(adapter, spec, i, Some(&mut sensor_acc))?;
                wall_us.push(us);
                if out.digest.is_empty() {
                    all_digests_ok = false;
                } else if let Some(exp) = spec.expected_digest.as_deref() {
                    if out.digest != exp {
                        all_digests_ok = false;
                    }
                } else if let Some(ref prev) = first_digest {
                    if prev != &out.digest {
                        all_digests_ok = false;
                    }
                } else {
                    first_digest = Some(out.digest.clone());
                }
                custom_metrics = out.custom_metrics;
            }
            let digest = first_digest.unwrap_or_default();
            reports.push(ScenarioReport {
                scenario_id: spec.id.clone(),
                actuator: spec.actuator.clone(),
                load_profile: load.as_str().to_owned(),
                units: spec.units,
                wall_us: Dist::from_values(&wall_us),
                digest,
                correctness_ok: all_digests_ok,
                sensors: sensor_acc.finish(),
                baseline_sensors: None,
                contention_degradation: None,
                paired: None,
                raw_wall_us: wall_us,
                custom_metrics,
            });
        }
        let _ = load_guard.drain();
    }
    Ok(reports)
}

fn timed_run(
    adapter: &mut dyn SubjectAdapter,
    spec: &ScenarioSpec,
    iter_idx: usize,
    sensors: Option<&mut SensorAcc>,
) -> Result<(f64, crate::adapter::RunOutput), String> {
    let target_pid = adapter.target_pid();
    let t0 = Instant::now();
    let s0 = match target_pid {
        Some(pid) => ProcessSnap::capture_pid(pid),
        None => Some(ProcessSnap::capture()),
    };
    let out = adapter.run_once_iter(spec, iter_idx)?;
    let elapsed_us = adapter
        .take_wall_us()
        .unwrap_or_else(|| t0.elapsed().as_nanos() as f64 / 1_000.0);
    if let Some(acc) = sensors {
        if let Some((child_end, child_delta)) = adapter.take_child_telemetry() {
            acc.fold(&child_end, &child_delta);
        } else if let Some(s0) = s0 {
            let s1 = match target_pid {
                Some(pid) => ProcessSnap::capture_pid(pid),
                None => Some(ProcessSnap::capture()),
            };
            if let Some(s1) = s1 {
                let delta = s0.delta(&s1);
                acc.fold(&s1, &delta);
            }
        }
    }
    Ok((elapsed_us, out))
}

fn evaluate_reports(
    project: &str,
    suite_name: &str,
    gates: &GateConfig,
    host: HostIdentity,
    mut scenarios: Vec<ScenarioReport>,
) -> AgentResponse {
    // Compute contention degradation ratio `busy_p95 / quiet_p95` across resilience load profiles.
    let quiet_p95: BTreeMap<String, f64> = scenarios
        .iter()
        .filter(|r| r.load_profile == "quiet" && r.wall_us.p95 > 0.0)
        .map(|r| (r.scenario_id.clone(), r.wall_us.p95))
        .collect();
    for rep in &mut scenarios {
        if rep.load_profile != "quiet"
            && let Some(&q95) = quiet_p95.get(&rep.scenario_id)
        {
            rep.contention_degradation = Some(rep.wall_us.p95 / q95);
        }
    }

    let mut reason_codes = Vec::new();
    let mut recs = Vec::new();
    let mut inadmissible = false;
    let mut noisy = false;
    let mut improved_count = 0usize;
    let mut regressed_count = 0usize;

    for rep in &scenarios {
        if gates.require_exact_digest && !rep.correctness_ok {
            inadmissible = true;
            reason_codes.push(format!("digest_mismatch:{}", rep.scenario_id));
            recs.push(Recommendation {
                code: "fix_correctness".into(),
                priority: "critical".into(),
                message: format!(
                    "Scenario `{}` output digest diverged from baseline/expected digest.",
                    rep.scenario_id
                ),
            });
        }
        if let Some(max_rss) = gates.max_rss_mb
            && rep.sensors.rss_peak_mb.is_some_and(|r| r > max_rss)
        {
            inadmissible = true;
            reason_codes.push(format!("rss_budget_exceeded:{}", rep.scenario_id));
        }
        if let Some(max_p95_ms) = gates.max_p95_ms
            && (rep.wall_us.p95 / 1_000.0) > max_p95_ms
        {
            inadmissible = true;
            reason_codes.push(format!("p95_budget_exceeded:{}", rep.scenario_id));
        }
        if let Some(max_p99_ms) = gates.max_p99_ms
            && rep
                .wall_us
                .p99
                .is_some_and(|p99| (p99 / 1_000.0) > max_p99_ms)
        {
            inadmissible = true;
            reason_codes.push(format!("p99_budget_exceeded:{}", rep.scenario_id));
        }
        if let Some(max_j) = gates.max_joules_per_op
            && rep.sensors.joules_per_op.is_some_and(|j| j > max_j)
        {
            inadmissible = true;
            reason_codes.push(format!("joules_budget_exceeded:{}", rep.scenario_id));
        }
        if let Some(max_w) = gates.max_watts
            && rep.sensors.watts.is_some_and(|w| w > max_w)
        {
            inadmissible = true;
            reason_codes.push(format!("watts_budget_exceeded:{}", rep.scenario_id));
        }
        if let Some(max_deg) = gates.max_contention_degradation
            && rep.contention_degradation.is_some_and(|d| d > max_deg)
        {
            inadmissible = true;
            reason_codes.push(format!(
                "contention_degradation_exceeded:{}:{}",
                rep.scenario_id, rep.load_profile
            ));
        }
        if rep.wall_us.relative_mad > gates.max_relative_mad {
            noisy = true;
            reason_codes.push(format!(
                "high_noise:{}:{}",
                rep.scenario_id, rep.load_profile
            ));
        }
        let drift_limit = gates.max_relative_mad.max(0.15);
        if let Some(drift) = thermal_drift_ratio(&rep.raw_wall_us)
            && drift > drift_limit
        {
            noisy = true;
            reason_codes.push(format!(
                "thermal_drift:{}:{}",
                rep.scenario_id, rep.load_profile
            ));
            recs.push(Recommendation {
                code: "thermal_drift".into(),
                priority: "high".into(),
                message: format!(
                    "Scenario `{}` slowed by {:.1}% from first to last quarter (likely PL2->PL1 thermal soak); increase warmup or run on a cooled/pinned worker.",
                    rep.scenario_id,
                    drift * 100.0
                ),
            });
        }
        if let Some(ref p) = rep.paired {
            let severe_tail_blowup =
                p.pairs >= 10 && p.p95_change_fraction > (gates.max_p95_regression * 4.0).max(0.50);
            let p95_regressed = p.p95_change_fraction > gates.max_p95_regression
                && (p.p95_statistically_significant || severe_tail_blowup);
            let p50_regressed = (p.statistically_significant
                && -p.speedup_fraction >= gates.min_effect_fraction)
                || (p.ci95_ratio.0 > 1.0 && -p.speedup_fraction >= gates.min_effect_fraction * 0.5);
            if p95_regressed {
                regressed_count += 1;
                reason_codes.push(format!("p95_regressed:{}", rep.scenario_id));
            } else if p50_regressed {
                regressed_count += 1;
                reason_codes.push(format!("p50_regressed:{}", rep.scenario_id));
            } else if p.statistically_significant && p.speedup_fraction >= gates.min_effect_fraction
            {
                improved_count += 1;
            }
        }
    }

    let (verdict, next_action, next_command, summary) = if inadmissible {
        (
            Verdict::Inadmissible,
            "revert_or_fix_correctness",
            Some("trg diagnose".into()),
            format!("{project} failed hard admissibility gates ({reason_codes:?})"),
        )
    } else if regressed_count > 0 {
        (
            Verdict::Regress,
            "reject_candidate_and_diagnose",
            Some("trg diagnose".into()),
            format!(
                "{project} regressed on {regressed_count} scenario(s) (improved={improved_count})"
            ),
        )
    } else if noisy {
        recs.push(Recommendation {
            code: "reduce_noise".into(),
            priority: "high".into(),
            message: "High relative MAD observed; re-run on an isolated bare-metal worker (`trg confirm --remote <url>`).".into(),
        });
        (
            Verdict::Noisy,
            "rerun_on_isolated_worker",
            Some("trg confirm".into()),
            format!(
                "{project} measurements exceeded noise ceiling (relative_mad > {:.2})",
                gates.max_relative_mad
            ),
        )
    } else if improved_count > 0 {
        if suite_name == "screen" {
            (
                Verdict::Promising,
                "run_confirm_suite",
                Some("trg confirm".into()),
                format!(
                    "{project} showed promising speedup on {improved_count}/{} scenario(s); confirm next",
                    scenarios.len()
                ),
            )
        } else {
            (
                Verdict::Improve,
                "accept_candidate",
                None,
                format!(
                    "{project} confirmed statistically significant improvement on {improved_count}/{} scenario(s)",
                    scenarios.len()
                ),
            )
        }
    } else {
        (
            Verdict::NoSignal,
            "iterate_hypothesis",
            Some("trg diagnose".into()),
            format!(
                "{project} showed no statistically significant change beyond {:.1}%",
                gates.min_effect_fraction * 100.0
            ),
        )
    };

    AgentResponse {
        schema_version: 1,
        run_id: make_run_id(suite_name),
        project: project.to_owned(),
        suite: suite_name.to_owned(),
        verdict,
        summary,
        reason_codes,
        next_action: next_action.to_owned(),
        next_command,
        recommendations: recs,
        host,
        scenarios,
        calibration_path: None,
    }
}

struct SensorAcc {
    clock_hz: f64,
    ops: usize,
    wall_ns_total: f64,
    cpu_us: Vec<f64>,
    cpu_ns_total: Option<u64>,
    rss_peak_mb: Option<f64>,
    io_bytes: Option<u64>,
    page_faults: Option<u64>,
    major_page_faults: Option<u64>,
    energy_uj: Option<u64>,
    energy_scope: EnergyScope,
}

impl SensorAcc {
    fn new(clock_hz: f64) -> Self {
        Self {
            clock_hz,
            ops: 0,
            wall_ns_total: 0.0,
            cpu_us: Vec::new(),
            cpu_ns_total: None,
            rss_peak_mb: None,
            io_bytes: None,
            page_faults: None,
            major_page_faults: None,
            energy_uj: None,
            energy_scope: EnergyScope::Unavailable,
        }
    }

    fn fold(&mut self, end: &ProcessSnap, delta: &trg_host::ProcessDelta) {
        self.ops = self.ops.saturating_add(1);
        if delta.wall_ns.is_finite() && delta.wall_ns > 0.0 {
            self.wall_ns_total += delta.wall_ns;
        }
        // Prefer whole-process cpu_ns so multithreaded worker CPU time is never dropped.
        if let Some(cpu_ns) = delta.cpu_ns.or(delta.thread_cpu_ns) {
            self.cpu_us.push(cpu_ns as f64 / 1_000.0);
            self.cpu_ns_total = Some(self.cpu_ns_total.unwrap_or(0).saturating_add(cpu_ns));
        }
        if let Some(rss) = end.rss_bytes {
            let mb = rss as f64 / (1024.0 * 1024.0);
            self.rss_peak_mb = Some(self.rss_peak_mb.map_or(mb, |cur| cur.max(mb)));
        }
        let io = match (delta.io_read_bytes, delta.io_write_bytes) {
            (Some(r), Some(w)) => Some(r.saturating_add(w)),
            (Some(r), None) => Some(r),
            (None, Some(w)) => Some(w),
            (None, None) => None,
        };
        if let Some(b) = io {
            self.io_bytes = Some(self.io_bytes.unwrap_or(0).saturating_add(b));
        }
        if let Some(pf) = delta.page_faults {
            self.page_faults = Some(self.page_faults.unwrap_or(0).saturating_add(pf));
        }
        if let Some(mpf) = delta.major_page_faults {
            self.major_page_faults = Some(self.major_page_faults.unwrap_or(0).saturating_add(mpf));
        }
        if let Some((e, scope)) = delta.energy_uj_or_estimated(DEFAULT_TDP_WATTS, self.clock_hz) {
            self.energy_uj = Some(self.energy_uj.unwrap_or(0).saturating_add(e));
            if self.energy_scope == EnergyScope::Unavailable {
                self.energy_scope = scope;
            }
        }
    }

    fn finish(self) -> SensorSummary {
        let cpu_us_p50 = (!self.cpu_us.is_empty()).then(|| Dist::from_values(&self.cpu_us).p50);
        let cpu_ms_total = self.cpu_ns_total.map(|ns| ns as f64 / 1_000_000.0);
        let joules_per_op = self
            .energy_uj
            .filter(|_| self.ops > 0)
            .map(|uj| (uj as f64 * 1e-6) / (self.ops as f64));
        let watts = self
            .energy_uj
            .filter(|_| self.wall_ns_total > 0.0)
            .map(|uj| (uj as f64 * 1e-6) / (self.wall_ns_total * 1e-9));
        let energy_scope = match self.energy_scope {
            EnergyScope::Unavailable => None,
            EnergyScope::Process => Some("process".into()),
            EnergyScope::Package => Some("package".into()),
            EnergyScope::Estimated => Some("estimated".into()),
        };
        SensorSummary {
            cpu_us_p50,
            cpu_ms_total,
            rss_peak_mb: self.rss_peak_mb,
            io_bytes_total: self.io_bytes,
            page_faults_total: self.page_faults,
            major_page_faults_total: self.major_page_faults,
            energy_uj_total: self.energy_uj,
            energy_scope,
            joules_per_op,
            watts,
        }
    }
}

fn encode_cal_token(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b <= b' ' || b == b'%' || b == b'=' {
            out.push_str(&format!("%{b:02X}"));
        } else {
            out.push(b as char);
        }
    }
    out
}

fn make_run_id(prefix: &str) -> String {
    static RUN_SEQ: AtomicU64 = AtomicU64::new(0);
    let ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let seq = RUN_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{ms}-{}-{seq}", std::process::id())
}
