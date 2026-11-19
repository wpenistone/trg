use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use trg_bench::{
    AgentResponse, BenchManifest, LoadGuard, LoadKind, RunStore, Verdict, WorkerConfig,
    WorkerJobRequest, init_project, inspect_flight_file, mcp, run_baseline, run_check,
    run_diagnose, run_doctor, serve_worker_with_config, submit_remote_with_token,
};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        print_usage();
        return ExitCode::from(2);
    };

    match cmd {
        "-h" | "--help" | "help" => {
            print_usage();
            ExitCode::SUCCESS
        }
        "doctor" => {
            let fast = !has_flag(&args, "--full-probe");
            emit_response(&run_doctor(fast))
        }
        "init" => {
            let dir = flag_value(&args, "--dir").unwrap_or(".");
            let project = flag_value(&args, "--project");
            match init_project(dir, project) {
                Ok(report) => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&report).unwrap_or_default()
                    );
                    ExitCode::SUCCESS
                }
                Err(msg) => emit_response(&AgentResponse::infra_error("init", msg)),
            }
        }
        "baseline" | "screen" | "confirm" | "resilience" => {
            let manifest_path = flag_value(&args, "--manifest").unwrap_or("bench.json");
            let suite = flag_value(&args, "--suite").unwrap_or(match cmd {
                "baseline" => "confirm",
                other => other,
            });
            let fast = !has_flag(&args, "--full-probe");
            let remote = flag_value(&args, "--remote");
            let manifest = match BenchManifest::load(manifest_path) {
                Ok(m) => m,
                Err(msg) => return emit_response(&AgentResponse::infra_error(cmd, msg)),
            };
            let mode = if cmd == "baseline" {
                "baseline"
            } else {
                "check"
            };
            let target_remote = remote.or(manifest.remote_worker.as_deref());
            let token_arg = flag_value(&args, "--token").map(str::to_owned).or_else(|| {
                std::env::var("TRG_WORKER_TOKEN")
                    .ok()
                    .filter(|t| !t.trim().is_empty())
            });
            let resp = if let Some(url) = target_remote {
                match submit_remote_with_token(
                    url,
                    &WorkerJobRequest {
                        manifest: manifest.clone(),
                        suite: suite.to_owned(),
                        mode: mode.to_owned(),
                        fast_probe: fast,
                    },
                    token_arg.as_deref(),
                ) {
                    Ok(r) => r,
                    Err(msg) => AgentResponse::infra_error(&manifest.project, msg),
                }
            } else if mode == "baseline" {
                run_baseline(&manifest, suite, fast)
            } else {
                run_check(&manifest, suite, fast)
            };
            emit_response(&resp)
        }
        "diagnose" => {
            let manifest_path = flag_value(&args, "--manifest").unwrap_or("bench.json");
            let suite = flag_value(&args, "--suite").unwrap_or("screen");
            let fast = !has_flag(&args, "--full-probe");
            let flight = flag_value(&args, "--flight").map(Path::new);
            let manifest = match BenchManifest::load(manifest_path) {
                Ok(m) => m,
                Err(msg) => return emit_response(&AgentResponse::infra_error("diagnose", msg)),
            };
            let report = run_diagnose(&manifest, suite, fast, flight);
            println!(
                "{}",
                serde_json::to_string_pretty(&report).unwrap_or_default()
            );
            if report.findings.iter().any(|f| f.severity == "critical") {
                ExitCode::from(1)
            } else {
                ExitCode::SUCCESS
            }
        }
        "history" => {
            let state_dir = flag_value(&args, "--state-dir")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(".trg"));
            let limit = flag_value(&args, "--limit")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(20);
            let entries = RunStore::new(state_dir).recent(limit);
            println!(
                "{}",
                serde_json::to_string_pretty(&entries).unwrap_or_default()
            );
            ExitCode::SUCCESS
        }
        "inspect-flight" => {
            let Some(path) = args.get(1) else {
                return emit_response(&AgentResponse::infra_error(
                    "inspect-flight",
                    "usage: trg inspect-flight <file.trgl>",
                ));
            };
            match inspect_flight_file(path) {
                Ok(report) => {
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&report).unwrap_or_default()
                    );
                    ExitCode::SUCCESS
                }
                Err(msg) => emit_response(&AgentResponse::infra_error("inspect-flight", msg)),
            }
        }
        "worker" => {
            let listen = flag_value(&args, "--listen").unwrap_or("127.0.0.1:7700");
            let mut cfg = WorkerConfig::new(listen);
            if let Some(tok) = flag_value(&args, "--token") {
                cfg = cfg.with_token(tok);
            }
            match serve_worker_with_config(cfg) {
                Ok(()) => ExitCode::SUCCESS,
                Err(msg) => emit_response(&AgentResponse::infra_error("worker", msg)),
            }
        }
        "__load-actor" => {
            let kind = match args.get(1).map(String::as_str) {
                Some("peer_cpu_light") => LoadKind::PeerCpuLight,
                Some("peer_cpu_moderate") => LoadKind::PeerCpuModerate,
                Some("peer_memory_pressure") => LoadKind::PeerMemoryPressure,
                Some("peer_io_load") => LoadKind::PeerIoLoad,
                _ => LoadKind::Quiet,
            };
            LoadGuard::run_actor_process(kind);
            ExitCode::SUCCESS
        }
        "mcp" => {
            let stdin = io::stdin();
            match mcp::run_mcp_io(stdin.lock(), io::stdout()) {
                Ok(()) => ExitCode::SUCCESS,
                Err(msg) => {
                    eprintln!("mcp error: {msg}");
                    Verdict::InfraError.exit_code()
                }
            }
        }
        other => emit_response(&AgentResponse::infra_error(
            "cli",
            format!("unknown subcommand `{other}` (run `trg --help`)"),
        )),
    }
}

fn emit_response(resp: &AgentResponse) -> ExitCode {
    println!(
        "{}",
        serde_json::to_string_pretty(resp).unwrap_or_else(|_| "{}".into())
    );
    resp.verdict.exit_code()
}

fn has_flag(args: &[String], flag: &str) -> bool {
    args.iter().any(|a| a == flag)
}

fn flag_value<'a>(args: &'a [String], flag: &str) -> Option<&'a str> {
    args.windows(2)
        .find(|w| w[0] == flag)
        .map(|w| w[1].as_str())
}

fn print_usage() {
    eprintln!(
        "trg — trustworthy paired benchmarking, root-cause diagnosis, bare-metal workers, and MCP tooling

USAGE:
  trg doctor [--full-probe]
  trg init [--dir <path>] [--project <name>]
  trg baseline [--manifest bench.json] [--suite confirm] [--remote http://host:7700] [--token <tok>]
  trg screen [--manifest bench.json] [--remote http://host:7700] [--token <tok>]
  trg confirm [--manifest bench.json] [--remote http://host:7700] [--token <tok>]
  trg resilience [--manifest bench.json] [--remote http://host:7700] [--token <tok>]
  trg diagnose [--manifest bench.json] [--suite screen] [--flight <incident.trgl>]
  trg history [--state-dir .trg] [--limit 20]
  trg inspect-flight <incident.trgl>
  trg worker [--listen 127.0.0.1:7700] [--token <tok>]
  trg mcp

EXIT CODES:
  0 = ready / baseline_recorded / promising / improve
  1 = regress / inadmissible (correctness or budget gate failed)
  2 = infra_error / configuration error
  3 = incomparable (hardware/OS mismatch vs baseline)
  4 = noisy (relative MAD exceeded noise gate)
  5 = no_signal (no statistically significant effect)"
    );
}
