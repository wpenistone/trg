use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::manifest::{BenchManifest, GateConfig, ScenarioSpec, SubjectConfig, default_suites};

/// Detected project ecosystem used to scaffold a working starter adapter.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectKind {
    Rust,
    BunTypeScript,
    Go,
    Python,
    GenericShell,
}

/// Files created by `trg init`.
#[derive(Clone, Debug, Serialize)]
pub struct InitReport {
    pub detected: ProjectKind,
    pub manifest_path: PathBuf,
    pub driver_path: Option<PathBuf>,
    pub agent_guide_path: PathBuf,
}

/// Auto-detect stack in `dir` and scaffold `bench.json`, a starter driver, and an agent guide.
pub fn init_project(
    dir: impl AsRef<Path>,
    project_name: Option<&str>,
) -> Result<InitReport, String> {
    let dir = dir.as_ref();
    let kind = detect_kind(dir);
    let project = project_name
        .map(str::to_owned)
        .or_else(|| dir.file_name().and_then(|s| s.to_str()).map(str::to_owned))
        .unwrap_or_else(|| "project".into());

    let state_dir = dir.join(".trg");
    std::fs::create_dir_all(&state_dir)
        .map_err(|e| format!("failed to create {}: {e}", state_dir.display()))?;

    let (subject, driver_path) = match kind {
        ProjectKind::BunTypeScript => {
            let drv = state_dir.join("driver.ts");
            if !drv.exists() {
                std::fs::write(&drv, BUN_DRIVER_TEMPLATE)
                    .map_err(|e| format!("failed to write {}: {e}", drv.display()))?;
            }
            (
                SubjectConfig::StdioJson {
                    command: vec!["bun".into(), "run".into(), ".trg/driver.ts".into()],
                    cwd: None,
                    env: BTreeMap::new(),
                },
                Some(drv),
            )
        }
        ProjectKind::Python => {
            let drv = state_dir.join("driver.py");
            if !drv.exists() {
                std::fs::write(&drv, PYTHON_DRIVER_TEMPLATE)
                    .map_err(|e| format!("failed to write {}: {e}", drv.display()))?;
            }
            (
                SubjectConfig::StdioJson {
                    command: vec!["python3".into(), ".trg/driver.py".into()],
                    cwd: None,
                    env: BTreeMap::new(),
                },
                Some(drv),
            )
        }
        ProjectKind::Rust => {
            let drv = state_dir.join("driver.rs");
            if !drv.exists() {
                std::fs::write(&drv, RUST_DRIVER_TEMPLATE)
                    .map_err(|e| format!("failed to write {}: {e}", drv.display()))?;
            }
            (
                SubjectConfig::StdioJson {
                    command: vec![format!("./target/release/{project}")],
                    cwd: None,
                    env: BTreeMap::new(),
                },
                Some(drv),
            )
        }
        ProjectKind::Go => (
            SubjectConfig::Shell {
                command: vec![
                    "go".into(),
                    "test".into(),
                    "-run=^$".into(),
                    "-bench=.".into(),
                ],
                cwd: None,
                env: BTreeMap::new(),
            },
            None,
        ),
        ProjectKind::GenericShell => (
            SubjectConfig::Shell {
                command: vec!["echo".into(), "replace-with-your-command".into()],
                cwd: None,
                env: BTreeMap::new(),
            },
            None,
        ),
    };

    let manifest = BenchManifest {
        schema_version: 1,
        project,
        subject,
        baseline_subject: None,
        scenarios: vec![ScenarioSpec {
            id: "default_hot_path".into(),
            units: 1_000,
            input: serde_json::json!({"query": "example"}),
            expected_digest: None,
            args: Vec::new(),
            actuator: None,
        }],
        suites: default_suites(),
        gates: GateConfig::default(),
        state_dir: PathBuf::from(".trg"),
        calibration_output: Some(PathBuf::from(".trg/calibration.txt")),
        remote_worker: None,
    };

    let manifest_path = dir.join("bench.json");
    manifest.save(&manifest_path)?;

    let agent_guide_path = state_dir.join("AGENT_WORKFLOW.md");
    std::fs::write(&agent_guide_path, AGENT_WORKFLOW_TEMPLATE)
        .map_err(|e| format!("failed to write {}: {e}", agent_guide_path.display()))?;

    Ok(InitReport {
        detected: kind,
        manifest_path,
        driver_path,
        agent_guide_path,
    })
}

fn detect_kind(dir: &Path) -> ProjectKind {
    if dir.join("bun.lock").exists()
        || dir.join("bun.lockb").exists()
        || dir.join("package.json").exists()
    {
        ProjectKind::BunTypeScript
    } else if dir.join("Cargo.toml").exists() {
        ProjectKind::Rust
    } else if dir.join("go.mod").exists() {
        ProjectKind::Go
    } else if dir.join("pyproject.toml").exists() || dir.join("requirements.txt").exists() {
        ProjectKind::Python
    } else {
        ProjectKind::GenericShell
    }
}

const BUN_DRIVER_TEMPLATE: &str = r#"// Persistent NDJSON stdio driver for Bun / TypeScript apps (e.g. OpenCode).
// Protocol: reads one JSON line per request, writes one JSON line per response.
import { createHash } from "crypto";

const decoder = new TextDecoder();
let buf = "";

for await (const chunk of Bun.stdin.stream()) {
  buf += decoder.decode(chunk, { stream: true });
  let idx: number;
  while ((idx = buf.indexOf("\n")) !== -1) {
    const line = buf.slice(0, idx).trim();
    buf = buf.slice(idx + 1);
    if (!line) continue;
    const req = JSON.parse(line);
    if (req.op === "shutdown") process.exit(0);
    if (req.op === "prepare") {
      console.log(JSON.stringify({ ok: true }));
      continue;
    }
    if (req.op === "run") {
      // TODO: call your real hot-path function with req.scenario / req.input.
      const result = `${req.scenario}:${JSON.stringify(req.input ?? null)}`;
      const digest = createHash("sha256").update(result).digest("hex");
      console.log(JSON.stringify({ ok: true, digest, metrics: {} }));
    }
  }
}
"#;

const RUST_DRIVER_TEMPLATE: &str = r#"// Starter NDJSON stdio driver for Rust binaries (add as a [[bin]] or example).
// Reads `{"op":"prepare"|"run"|"shutdown",...}` lines on stdin and writes JSON responses on stdout.
use std::io::{self, BufRead, Write};

fn main() {
    let stdin = io::stdin();
    let mut stdout = io::stdout().lock();
    for line in stdin.lock().lines().map_while(Result::ok) {
        let t = line.trim();
        if t.is_empty() { continue; }
        if t.contains("\"shutdown\"") { break; }
        if t.contains("\"prepare\"") {
            let _ = writeln!(stdout, "{{\"ok\":true}}");
        } else {
            // TODO: invoke your hot path and emit SHA-256 hex digest of its output.
            let _ = writeln!(stdout, "{{\"ok\":true,\"digest\":\"replace-with-sha256\",\"metrics\":{{}}}}");
        }
        let _ = stdout.flush();
    }
}
"#;

const PYTHON_DRIVER_TEMPLATE: &str = r#"import hashlib, json, sys

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    req = json.loads(line)
    op = req.get("op")
    if op == "shutdown":
        break
    if op == "prepare":
        print(json.dumps({"ok": True}), flush=True)
    elif op == "run":
        payload = f"{req.get('scenario')}:{req.get('input')}".encode()
        digest = hashlib.sha256(payload).hexdigest()
        print(json.dumps({"ok": True, "digest": digest, "metrics": {}}), flush=True)
"#;

const AGENT_WORKFLOW_TEMPLATE: &str = r#"# Agentic Optimization Workflow (`trg`)

1. Run `trg doctor` to verify sensors and host cleanliness.
2. Run `trg baseline` before making changes to lock hardware identity and correctness digests.
3. Edit code and run `trg screen` for fast paired feedback:
   - Exit 0 (`promising` / `improve`): statistically significant win with intact correctness.
   - Exit 1 (`regress` / `inadmissible`): run `trg diagnose` to pinpoint root causes.
   - Exit 3 (`incomparable`): hardware mismatch vs baseline; re-record baseline on same host.
   - Exit 4 (`noisy`): high variance; confirm on an isolated bare-metal worker (`--remote`).
   - Exit 5 (`no_signal`): change did not clear the effect threshold; run `trg diagnose` or try a stronger hypothesis.
4. Run `trg confirm` (ideally `--remote http://<bare-metal-worker>:7700`) and `trg resilience` before accepting any optimization.
5. Configure your coding agent with MCP: `{"command": "trg", "args": ["mcp"]}`.
"#;
