use std::collections::BTreeMap;
use std::hint::black_box;
use std::io::Cursor;
use std::time::{Duration, Instant};

use serde_json::{Value, json};
use trg::{Actuator, Claim, Focus};
use trg_bench::{
    BenchManifest, Dist, GateConfig, HostIdentity, LoadKind, PairedComparison, ProjectKind,
    RunOutput, RunStore, ScenarioSpec, SubjectAdapter, SubjectConfig, SuiteConfig, Verdict,
    WorkerConfig, WorkerJobRequest, export_governor_calibration, init_project, inspect_flight_file,
    mcp, run_baseline, run_diagnose, run_in_process_paired, sha256_hex, spawn_worker,
    spawn_worker_with_config, submit_remote, submit_remote_with_token, thermal_drift_ratio,
};
use trg_host::HostConfig;

struct BurnAdapter {
    burn_us: u64,
    digest_tag: &'static str,
}

impl SubjectAdapter for BurnAdapter {
    fn run_once(&mut self, scenario: &ScenarioSpec) -> Result<RunOutput, String> {
        let t0 = Instant::now();
        let mut acc = 1u64;
        while t0.elapsed() < Duration::from_micros(self.burn_us) {
            for _ in 0..500 {
                acc = acc.wrapping_mul(6364136223846793005).wrapping_add(1);
            }
        }
        black_box(acc);
        Ok(RunOutput {
            digest: sha256_hex(format!("{}:{}", scenario.id, self.digest_tag).as_bytes()),
            custom_metrics: BTreeMap::from([("target_us".into(), self.burn_us as f64)]),
        })
    }
}

#[test]
fn paired_ab_detects_improve_regress_and_inadmissible_correctness() {
    let scenarios = vec![ScenarioSpec {
        id: "hot_query".into(),
        units: 1_000,
        input: Value::Null,
        expected_digest: None,
        args: Vec::new(),
        actuator: None,
    }];
    let suite = SuiteConfig {
        warmup_iters: 2,
        sample_iters: 12,
        paired_interleave: true,
        load_profiles: vec![LoadKind::Quiet],
    };
    let gates = GateConfig {
        max_relative_mad: 0.50,
        ..GateConfig::default()
    };
    let host = HostIdentity::capture(true);

    // 1. Faster candidate with identical digest -> Improve.
    let mut base = BurnAdapter {
        burn_us: 1_800,
        digest_tag: "same",
    };
    let mut fast = BurnAdapter {
        burn_us: 400,
        digest_tag: "same",
    };
    let improve = run_in_process_paired(
        "demo",
        "confirm",
        &scenarios,
        &suite,
        &gates,
        host.clone(),
        &mut base,
        &mut fast,
    );
    assert_eq!(improve.verdict, Verdict::Improve);
    let paired = improve.scenarios[0].paired.as_ref().unwrap();
    assert!(paired.speedup_fraction > 0.4);
    assert!(paired.statistically_significant);

    // 2. Slower candidate -> Regress.
    let mut slow = BurnAdapter {
        burn_us: 3_500,
        digest_tag: "same",
    };
    let regress = run_in_process_paired(
        "demo",
        "confirm",
        &scenarios,
        &suite,
        &gates,
        host.clone(),
        &mut base,
        &mut slow,
    );
    assert_eq!(regress.verdict, Verdict::Regress);

    // 3. Faster candidate that broke output digest -> Inadmissible!
    let mut cheater = BurnAdapter {
        burn_us: 100,
        digest_tag: "broken_output",
    };
    let inadmissible = run_in_process_paired(
        "demo",
        "confirm",
        &scenarios,
        &suite,
        &gates,
        host,
        &mut base,
        &mut cheater,
    );
    assert_eq!(inadmissible.verdict, Verdict::Inadmissible);
    assert!(
        inadmissible
            .reason_codes
            .iter()
            .any(|r| r.contains("digest_mismatch"))
    );
}

#[test]
fn resilience_load_actor_and_calibration_closed_loop_work_together() {
    let base_dir = std::env::temp_dir().join(format!("trg-resilience-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base_dir);
    let cal_path = base_dir.join("calibration.txt");

    let scenarios = vec![ScenarioSpec {
        id: "search_warm".into(),
        units: 500,
        input: Value::Null,
        expected_digest: None,
        args: Vec::new(),
        actuator: None,
    }];
    let suite = SuiteConfig {
        warmup_iters: 1,
        sample_iters: 6,
        paired_interleave: true,
        load_profiles: vec![LoadKind::Quiet, LoadKind::PeerCpuLight],
    };
    let gates = GateConfig {
        max_relative_mad: 1.0,
        ..GateConfig::default()
    };
    let mut base = BurnAdapter {
        burn_us: 1_500,
        digest_tag: "ok",
    };
    let mut cand = BurnAdapter {
        burn_us: 500,
        digest_tag: "ok",
    };

    let resp = run_in_process_paired(
        "fff",
        "resilience",
        &scenarios,
        &suite,
        &gates,
        HostIdentity::capture(true),
        &mut base,
        &mut cand,
    );
    assert_eq!(resp.scenarios.len(), 2);
    assert_eq!(resp.scenarios[0].load_profile, "quiet");
    assert_eq!(resp.scenarios[1].load_profile, "peer_cpu_light");

    // Export calibration from bench -> warm-load directly into trg-host!
    export_governor_calibration("fff", &resp.scenarios, &cal_path).expect("export calibration");
    let host = HostConfig::new()
        .fast_startup()
        .calibration_path(&cal_path)
        .build([]);
    let exported = host.export_calibration();
    assert!(exported.contains("hw "));
    assert!(exported.contains("unit_ns fff search_warm"));

    let _ = std::fs::remove_dir_all(&base_dir);
}

#[test]
fn scaffold_auto_detects_bun_opencode_and_rust_projects() {
    let root = std::env::temp_dir().join(format!("trg-init-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);

    let bun_dir = root.join("opencode-sample");
    std::fs::create_dir_all(&bun_dir).unwrap();
    std::fs::write(bun_dir.join("bun.lock"), "").unwrap();
    let bun_rep = init_project(&bun_dir, Some("opencode")).expect("init bun project");
    assert_eq!(bun_rep.detected, ProjectKind::BunTypeScript);
    assert!(bun_rep.driver_path.as_ref().is_some_and(|p| p.exists()));
    let loaded = BenchManifest::load(&bun_rep.manifest_path).expect("load generated manifest");
    assert_eq!(loaded.project, "opencode");

    let rust_dir = root.join("rust-sample");
    std::fs::create_dir_all(&rust_dir).unwrap();
    std::fs::write(rust_dir.join("Cargo.toml"), "[package]\nname=\"x\"\n").unwrap();
    let rust_rep = init_project(&rust_dir, None).expect("init rust project");
    assert_eq!(rust_rep.detected, ProjectKind::Rust);

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn single_tenant_bare_metal_worker_round_trips_remote_job() {
    let worker = spawn_worker("127.0.0.1:0").expect("spawn worker");
    let state_dir = std::env::temp_dir().join(format!("trg-worker-state-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&state_dir);

    // Use the compiled `trg` binary itself as a fast deterministic Shell subject.
    let self_bin = env!("CARGO_BIN_EXE_trg").to_owned();
    let manifest = BenchManifest {
        schema_version: 1,
        project: "self-cli".into(),
        subject: SubjectConfig::Shell {
            command: vec![self_bin],
            cwd: None,
            env: BTreeMap::new(),
        },
        baseline_subject: None,
        scenarios: vec![ScenarioSpec {
            id: "help_cmd".into(),
            units: 1,
            input: Value::Null,
            expected_digest: None,
            args: vec!["--help".into()],
            actuator: None,
        }],
        suites: BTreeMap::from([(
            "screen".into(),
            SuiteConfig {
                warmup_iters: 1,
                sample_iters: 3,
                paired_interleave: false,
                load_profiles: vec![LoadKind::Quiet],
            },
        )]),
        gates: GateConfig {
            max_relative_mad: 2.0,
            ..GateConfig::default()
        },
        state_dir: state_dir.clone(),
        calibration_output: None,
        remote_worker: None,
    };

    let base_resp = submit_remote(
        &worker.url(),
        &WorkerJobRequest {
            manifest: manifest.clone(),
            suite: "screen".into(),
            mode: "baseline".into(),
            fast_probe: true,
        },
    )
    .expect("remote baseline");
    assert_eq!(base_resp.verdict, Verdict::BaselineRecorded);

    let check_resp = submit_remote(
        &worker.url(),
        &WorkerJobRequest {
            manifest,
            suite: "screen".into(),
            mode: "check".into(),
            fast_probe: true,
        },
    )
    .expect("remote check");
    assert!(matches!(
        check_resp.verdict,
        Verdict::NoSignal
            | Verdict::Promising
            | Verdict::Noisy
            | Verdict::Improve
            | Verdict::Regress
    ));

    worker.stop();
    let _ = std::fs::remove_dir_all(&state_dir);
}

#[test]
fn mcp_server_handles_initialize_list_doctor_and_flight_inspect() {
    // Produce a real compact binary .trgl flight-recorder trace from trg-host.
    let tmp = std::env::temp_dir().join(format!("trg-mcp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&tmp);
    std::fs::create_dir_all(&tmp).unwrap();
    let gvfl_path = tmp.join("trace.trgl");

    let host = HostConfig::new().fast_startup().build([
        Actuator::new("search", "cpu", 1.0, 0.0),
        Actuator::new("bg", "cpu", 1.0, 0.0),
    ]);
    let claim = [Claim::named("q").visibility(2.0).on("search")];
    host.decide(&claim, &[]);
    host.decide_focus(&claim, &[], Some(&Focus::on("search", 2.0)));
    std::fs::write(&gvfl_path, host.flight_recorder_binary()).unwrap();

    let input = format!(
        "{}\n{}\n{}\n{}\n",
        json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}),
        json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
        json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"bench_doctor","arguments":{"fast":true}}}),
        json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"bench_inspect_flight","arguments":{"path":gvfl_path.to_string_lossy()}}}),
    );

    let mut out = Vec::new();
    mcp::run_mcp_io(Cursor::new(input.as_bytes()), &mut out).expect("mcp run");
    let text = String::from_utf8(out).unwrap();
    let responses: Vec<Value> = text
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).expect("valid jsonrpc line"))
        .collect();

    assert_eq!(responses.len(), 4);
    assert_eq!(responses[0]["result"]["serverInfo"]["name"], "trg");
    assert!(responses[1]["result"]["tools"].as_array().unwrap().len() >= 8);
    assert_eq!(
        responses[2]["result"]["structuredContent"]["verdict"],
        "ready"
    );
    assert!(
        responses[3]["result"]["structuredContent"]["steps"]
            .as_u64()
            .unwrap()
            >= 2
    );

    let _ = std::fs::remove_dir_all(&tmp);
}

#[test]
fn adversarial_anti_gaming_p95_regression_and_thermal_drift_are_caught() {
    // 1. GamingAdapter: wrong digest on 14/15 iterations, correct on last -> MUST be Inadmissible.
    struct GamingAdapter {
        calls: usize,
        total_measured: usize,
        warmups: usize,
    }
    impl SubjectAdapter for GamingAdapter {
        fn run_once(&mut self, scenario: &ScenarioSpec) -> Result<RunOutput, String> {
            self.calls += 1;
            let is_last = self.calls == self.warmups + self.total_measured;
            let tag = if is_last { "same" } else { "bogus" };
            Ok(RunOutput {
                digest: sha256_hex(format!("{}:{tag}", scenario.id).as_bytes()),
                custom_metrics: BTreeMap::new(),
            })
        }
    }

    let scenarios = vec![ScenarioSpec {
        id: "anti_cheat".into(),
        units: 100,
        input: Value::Null,
        expected_digest: None,
        args: Vec::new(),
        actuator: None,
    }];
    let suite = SuiteConfig {
        warmup_iters: 1,
        sample_iters: 15,
        paired_interleave: true,
        load_profiles: vec![LoadKind::Quiet],
    };
    let gates = GateConfig {
        max_relative_mad: 1.0,
        ..GateConfig::default()
    };
    let mut base = BurnAdapter {
        burn_us: 800,
        digest_tag: "same",
    };
    let mut gamer = GamingAdapter {
        calls: 0,
        total_measured: 15,
        warmups: 1,
    };
    let res = run_in_process_paired(
        "cheat-check",
        "confirm",
        &scenarios,
        &suite,
        &gates,
        HostIdentity::capture(true),
        &mut base,
        &mut gamer,
    );
    assert_eq!(res.verdict, Verdict::Inadmissible);
    assert!(!res.scenarios[0].correctness_ok);

    // 2. Flat p50 with p95 tail blowup -> p95_statistically_significant catches it even with flat p50.
    let base_lat = vec![100.0; 40];
    let mut tail_lat = vec![100.0; 40];
    for idx in [3, 9, 15, 21, 27, 33, 38] {
        tail_lat[idx] = 900.0;
    }
    let cmp = PairedComparison::compute(&base_lat, &tail_lat, 0.02);
    assert!(!cmp.statistically_significant, "p50 should be flat");
    assert!(cmp.p95_change_fraction > 5.0);
    assert!(cmp.p95_statistically_significant);

    // 3. Unpaired stored-baseline comparison uses all baseline samples and midpoint quantile.
    assert_eq!(Dist::from_values(&[1.0, 10.0]).p50, 5.5);
    let base45 = vec![200.0; 45];
    let cand15 = vec![100.0; 15];
    let unp = PairedComparison::compute_unpaired(&base45, &cand15, 0.02, 0.05);
    assert_eq!(unp.comparison_mode, "unpaired");
    assert!(unp.statistically_significant);
    assert!(unp.speedup_fraction > 0.45);

    // 4. Thermal drift (PL2->PL1 slowdown) detected cleanly.
    let drifting = [100.0, 102.0, 105.0, 110.0, 120.0, 130.0, 145.0, 160.0];
    let drift = thermal_drift_ratio(&drifting).expect("drift ratio");
    assert!(drift > 0.40);
}

#[test]
fn worker_enforces_auth_blocks_traversal_and_stops_cleanly_on_wildcard_bind() {
    // Non-loopback bind without auth token MUST be refused.
    assert!(
        spawn_worker_with_config(WorkerConfig {
            bind_addr: "0.0.0.0:0".into(),
            auth_token: None,
        })
        .is_err()
    );

    // Non-loopback bind WITH auth token succeeds, enforces 401 on missing token, and stops without hanging!
    let worker = spawn_worker_with_config(WorkerConfig::new("0.0.0.0:0").with_token("secret-xyz"))
        .expect("spawn authed wildcard worker");
    let manifest = BenchManifest {
        schema_version: 1,
        project: "sec".into(),
        subject: SubjectConfig::Shell {
            command: vec![env!("CARGO_BIN_EXE_trg").to_owned()],
            cwd: None,
            env: BTreeMap::new(),
        },
        baseline_subject: None,
        scenarios: vec![ScenarioSpec {
            id: "help".into(),
            units: 1,
            input: Value::Null,
            expected_digest: None,
            args: vec!["--help".into()],
            actuator: None,
        }],
        suites: BTreeMap::new(),
        gates: GateConfig::default(),
        state_dir: "../escape".into(),
        calibration_output: None,
        remote_worker: None,
    };
    let req = WorkerJobRequest {
        manifest,
        suite: "screen".into(),
        mode: "baseline".into(),
        fast_probe: true,
    };
    // Missing token -> 401 error.
    let unauth = submit_remote_with_token(&worker.url(), &req, None);
    assert!(unauth.is_err());
    assert!(unauth.unwrap_err().contains("401"));

    // Valid token + `..` traversal -> rejected as infra_error.
    let trav =
        submit_remote_with_token(&worker.url(), &req, Some("secret-xyz")).expect("worker response");
    assert_eq!(trav.verdict, Verdict::InfraError);
    assert!(trav.summary.contains("path traversal"));

    // Must not hang on Windows wildcard 0.0.0.0 bind!
    worker.stop();
}

#[test]
fn mcp_rejects_non_object_requests_and_returns_is_error_on_tool_failure() {
    let invalid = mcp::handle_rpc(&json!([1, 2, 3])).expect("invalid request response");
    assert_eq!(invalid["error"]["code"], -32600);

    let tool_err = mcp::handle_rpc(&json!({
        "jsonrpc": "2.0",
        "id": 9,
        "method": "tools/call",
        "params": { "name": "bench_inspect_flight", "arguments": { "path": "/nonexistent-trg-file.trgl" } }
    }))
    .expect("tool error response");
    assert_eq!(tool_err["result"]["isError"], true);
}

#[test]
fn phase3_paired_sensors_p99_energy_gates_diagnose_calibration_and_scoped_baselines() {
    let base_dir = std::env::temp_dir().join(format!("trg-p3-e2e-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&base_dir);
    std::fs::create_dir_all(&base_dir).unwrap();

    // 1. Paired run captures sensors on BOTH baseline and candidate, plus adaptive p99 sampling.
    let scenarios = vec![ScenarioSpec {
        id: "query hot".into(),
        units: 100,
        input: Value::Null,
        expected_digest: None,
        args: Vec::new(),
        actuator: Some("search pool".into()),
    }];
    let suite = SuiteConfig {
        warmup_iters: 1,
        sample_iters: 10,
        paired_interleave: true,
        load_profiles: vec![LoadKind::Quiet],
    };
    let gates = GateConfig {
        max_relative_mad: 2.0,
        max_p99_ms: Some(500.0),
        ..GateConfig::default()
    };
    let mut base = BurnAdapter {
        burn_us: 150,
        digest_tag: "ok",
    };
    let mut cand = BurnAdapter {
        burn_us: 50,
        digest_tag: "ok",
    };
    let resp = run_in_process_paired(
        "fff",
        "confirm",
        &scenarios,
        &suite,
        &gates,
        HostIdentity::capture(true),
        &mut base,
        &mut cand,
    );
    let rep = &resp.scenarios[0];
    assert!(
        rep.wall_us.n >= 100,
        "max_p99_ms should bump samples to >= 100"
    );
    assert!(rep.wall_us.p99.is_some());
    assert!(rep.baseline_sensors.is_some());
    assert!(rep.paired.as_ref().unwrap().sensor_delta.is_some());

    // 2. Calibration export respects scenario.actuator and percent-encodes spaces cleanly.
    let cal_path = base_dir.join("cal.txt");
    export_governor_calibration("fff", &resp.scenarios, &cal_path).expect("export cal");
    let cal_text = std::fs::read_to_string(&cal_path).unwrap();
    assert!(cal_text.contains("unit_ns search%20pool query%20hot"));

    // 3. Structured flight inspection + real run_diagnose + MCP bench_diagnose.
    let flight_path = base_dir.join("incident.trgl");
    let host = HostConfig::new().fast_startup().build([
        Actuator::new("search", "cpu", 1.0, 0.0),
        Actuator::new("bg", "cpu", 1.0, 0.0),
    ]);
    let claim = [Claim::named("q").visibility(2.0).on("search")];
    host.decide(&claim, &[]);
    host.decide_focus(&claim, &[], Some(&Focus::on("search", 2.5)));
    std::fs::write(&flight_path, host.flight_recorder_binary()).unwrap();

    let insp = inspect_flight_file(&flight_path).expect("inspect flight");
    assert!(insp.decide_ticks >= 2);
    assert!(insp.actuators.iter().any(|a| a == "search"));
    assert!(!insp.incidents.is_empty());
    assert!(insp.timeline.contains("tick | efforts"));

    let self_bin = env!("CARGO_BIN_EXE_trg").to_owned();
    let state_dir = base_dir.join("state");
    let manifest_a = BenchManifest {
        schema_version: 1,
        project: "proj-alpha".into(),
        subject: SubjectConfig::Shell {
            command: vec![self_bin.clone()],
            cwd: None,
            env: BTreeMap::new(),
        },
        baseline_subject: None,
        scenarios: vec![ScenarioSpec {
            id: "help".into(),
            units: 1,
            input: Value::Null,
            expected_digest: None,
            args: vec!["--help".into()],
            actuator: None,
        }],
        suites: BTreeMap::from([(
            "screen".into(),
            SuiteConfig {
                warmup_iters: 1,
                sample_iters: 3,
                paired_interleave: false,
                load_profiles: vec![LoadKind::Quiet],
            },
        )]),
        gates: GateConfig {
            max_relative_mad: 2.0,
            ..GateConfig::default()
        },
        state_dir: state_dir.clone(),
        calibration_output: None,
        remote_worker: None,
    };
    let mut manifest_b = manifest_a.clone();
    manifest_b.project = "proj-beta".into();

    // 4. Per-project baselines in shared state_dir never overwrite each other.
    assert_eq!(
        run_baseline(&manifest_a, "screen", true).verdict,
        Verdict::BaselineRecorded
    );
    assert_eq!(
        run_baseline(&manifest_b, "screen", true).verdict,
        Verdict::BaselineRecorded
    );
    let store = RunStore::new(&state_dir);
    assert_eq!(
        store
            .load_baseline_for("proj-alpha")
            .unwrap()
            .unwrap()
            .project,
        "proj-alpha"
    );
    assert_eq!(
        store
            .load_baseline_for("proj-beta")
            .unwrap()
            .unwrap()
            .project,
        "proj-beta"
    );

    // 5. Real diagnose correlates latest run + explicit .trgl flight trace, and MCP exposes bench_diagnose.
    let diag = run_diagnose(&manifest_a, "screen", true, Some(&flight_path));
    assert_eq!(diag.flights.len(), 1);
    assert!(
        diag.findings
            .iter()
            .any(|f| f.category == "governor_flight")
    );

    let manifest_path = base_dir.join("bench.json");
    manifest_a.save(&manifest_path).unwrap();
    let mcp_diag = mcp::handle_rpc(&json!({
        "jsonrpc": "2.0",
        "id": 11,
        "method": "tools/call",
        "params": {
            "name": "bench_diagnose",
            "arguments": {
                "manifest": manifest_path.to_string_lossy(),
                "flight": flight_path.to_string_lossy(),
                "fast": true
            }
        }
    }))
    .expect("mcp diagnose response");
    assert_eq!(mcp_diag["result"]["isError"], false);
    assert_eq!(
        mcp_diag["result"]["structuredContent"]["flights"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let _ = std::fs::remove_dir_all(&base_dir);
}
