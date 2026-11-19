use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use trg_host::{ProcessDelta, ProcessSnap};

use crate::manifest::{ScenarioSpec, SubjectConfig};

const DEFAULT_ITER_TIMEOUT: Duration = Duration::from_secs(60);

/// Output returned by one execution of a benchmark scenario.
#[derive(Clone, Debug, Default)]
pub struct RunOutput {
    /// Canonical correctness digest (e.g. SHA-256 of output or ranked results).
    pub digest: String,
    /// Optional subject-reported custom metrics (phase timings, cache hits, etc.).
    pub custom_metrics: BTreeMap<String, f64>,
}

/// Pluggable execution contract implemented by in-process Rust subjects and out-of-process drivers.
pub trait SubjectAdapter {
    fn prepare(&mut self, _scenario: &ScenarioSpec) -> Result<(), String> {
        Ok(())
    }

    fn run_once(&mut self, scenario: &ScenarioSpec) -> Result<RunOutput, String>;

    /// Execute iteration `iter_idx` (defaults to `run_once`; out-of-process adapters forward `iter_idx`).
    fn run_once_iter(
        &mut self,
        scenario: &ScenarioSpec,
        _iter_idx: usize,
    ) -> Result<RunOutput, String> {
        self.run_once(scenario)
    }

    /// Persistent OS child PID for exterior sensor capture (`None` for in-process subjects).
    fn target_pid(&self) -> Option<u32> {
        None
    }

    /// Exact wait-bounded wall duration in microseconds if measured internally (e.g. `ShellAdapter`).
    fn take_wall_us(&mut self) -> Option<f64> {
        None
    }

    /// Child process snapshot + delta captured during the most recent `ShellAdapter` run.
    fn take_child_telemetry(&mut self) -> Option<(ProcessSnap, ProcessDelta)> {
        None
    }

    fn teardown(&mut self) {}
}

/// Construct a concrete adapter from declarative [`SubjectConfig`].
pub fn build_adapter(config: &SubjectConfig) -> Result<Box<dyn SubjectAdapter>, String> {
    let timeout = iter_timeout();
    match config {
        SubjectConfig::Shell { command, cwd, env } => Ok(Box::new(ShellAdapter {
            command: command.clone(),
            cwd: cwd.clone(),
            env: env.clone(),
            timeout,
            last_wall_us: None,
            last_telemetry: None,
        })),
        SubjectConfig::StdioJson { command, cwd, env } => Ok(Box::new(StdioJsonAdapter::spawn(
            command,
            cwd.as_ref(),
            env,
        )?)),
    }
}

/// Zero-code adapter running a shell command per iteration and hashing stdout with SHA-256.
pub struct ShellAdapter {
    command: Vec<String>,
    cwd: Option<PathBuf>,
    env: BTreeMap<String, String>,
    timeout: Duration,
    last_wall_us: Option<f64>,
    last_telemetry: Option<(ProcessSnap, ProcessDelta)>,
}

impl SubjectAdapter for ShellAdapter {
    fn run_once(&mut self, scenario: &ScenarioSpec) -> Result<RunOutput, String> {
        self.run_once_iter(scenario, 0)
    }

    fn run_once_iter(
        &mut self,
        scenario: &ScenarioSpec,
        iter_idx: usize,
    ) -> Result<RunOutput, String> {
        self.last_wall_us = None;
        self.last_telemetry = None;
        let Some((prog, base_args)) = self.command.split_first() else {
            return Err("empty shell command".into());
        };
        let mut cmd = Command::new(prog);
        cmd.args(base_args)
            .args(&scenario.args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(ref dir) = self.cwd {
            cmd.current_dir(dir);
        }
        for (k, v) in &self.env {
            cmd.env(k, v);
        }
        cmd.env("TRG_SCENARIO", &scenario.id);
        cmd.env("TRG_UNITS", scenario.units.to_string());
        cmd.env("TRG_ITER", iter_idx.to_string());

        let t0 = Instant::now();
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to execute `{prog}`: {e}"))?;
        let pid = child.id();
        let snap0 = ProcessSnap::capture_pid(pid);

        let mut out_pipe = child.stdout.take();
        let mut err_pipe = child.stderr.take();
        let out_t = std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(ref mut r) = out_pipe {
                let _ = r.read_to_end(&mut buf);
            }
            buf
        });
        let err_t = std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(ref mut r) = err_pipe {
                let _ = r.read_to_end(&mut buf);
            }
            buf
        });

        let done_pair = Arc::new((Mutex::new(false), Condvar::new()));
        let timed_out = Arc::new(AtomicBool::new(false));
        let done_bg = Arc::clone(&done_pair);
        let timed_bg = Arc::clone(&timed_out);
        let timeout = self.timeout;
        let deadline = t0 + timeout;
        let sampler_t = std::thread::spawn(move || {
            let (lock, cv) = &*done_bg;
            let mut latest = snap0;
            let mut peak_rss = snap0.and_then(|s| s.rss_bytes);
            let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*done {
                if let Some(cur) = ProcessSnap::capture_pid(pid) {
                    if let Some(rss) = cur.rss_bytes {
                        peak_rss = Some(peak_rss.map_or(rss, |p| p.max(rss)));
                    }
                    latest = Some(cur);
                }
                let now = Instant::now();
                if now >= deadline {
                    timed_bg.store(true, Ordering::Release);
                    kill_pid(pid);
                    break;
                }
                let step = (deadline - now).min(Duration::from_millis(5));
                let (guard, _) = cv
                    .wait_timeout(done, step)
                    .unwrap_or_else(|e| e.into_inner());
                done = guard;
            }
            if let Some(ref mut s) = latest
                && let Some(pr) = peak_rss
            {
                s.rss_bytes = Some(s.rss_bytes.map_or(pr, |cur| cur.max(pr)));
            }
            latest
        });

        // Blocking wait eliminates 2ms polling jitter inside the timed window.
        let status = child
            .wait()
            .map_err(|e| format!("wait failed for `{prog}`: {e}"))?;
        let exact_wall_us = t0.elapsed().as_nanos() as f64 / 1_000.0;
        {
            let (lock, cv) = &*done_pair;
            let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
            *done = true;
            cv.notify_one();
        }
        let peak_snap = sampler_t.join().ok().flatten();
        let stdout = out_t.join().unwrap_or_default();
        let stderr = err_t.join().unwrap_or_default();

        if timed_out.load(Ordering::Acquire) {
            return Err(format!(
                "`{prog}` timed out after {}ms",
                self.timeout.as_millis()
            ));
        }
        self.last_wall_us = Some(exact_wall_us);
        if let (Some(s0), Some(s1)) = (snap0, peak_snap) {
            self.last_telemetry = Some((s1, s0.delta(&s1)));
        }

        if !status.success() {
            let err_text = String::from_utf8_lossy(&stderr);
            return Err(format!(
                "`{prog}` exited with {status}: {}",
                err_text.trim()
            ));
        }
        Ok(RunOutput {
            digest: sha256_hex(&stdout),
            custom_metrics: BTreeMap::new(),
        })
    }

    fn take_wall_us(&mut self) -> Option<f64> {
        self.last_wall_us.take()
    }

    fn take_child_telemetry(&mut self) -> Option<(ProcessSnap, ProcessDelta)> {
        self.last_telemetry.take()
    }
}

#[derive(Serialize)]
struct ProtoRequest<'a> {
    op: &'a str,
    scenario: &'a str,
    units: usize,
    iter: usize,
    #[serde(skip_serializing_if = "serde_json::Value::is_null")]
    input: &'a serde_json::Value,
}

#[derive(Deserialize)]
struct ProtoResponse {
    ok: bool,
    #[serde(default)]
    digest: String,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    metrics: BTreeMap<String, f64>,
}

/// Persistent child-process adapter speaking NDJSON over stdin/stdout (ideal for Bun/OpenCode/Go/Python/Rust).
pub struct StdioJsonAdapter {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<Result<String, String>>,
    _reader_thread: Option<JoinHandle<()>>,
    timeout: Duration,
}

impl StdioJsonAdapter {
    pub fn spawn(
        command: &[String],
        cwd: Option<&PathBuf>,
        env: &BTreeMap<String, String>,
    ) -> Result<Self, String> {
        let Some((prog, args)) = command.split_first() else {
            return Err("empty stdio_json command".into());
        };
        let mut cmd = Command::new(prog);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        if let Some(dir) = cwd {
            cmd.current_dir(dir);
        }
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn stdio_json driver `{prog}`: {e}"))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "stdio_json driver missing stdin".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "stdio_json driver missing stdout".to_string())?;

        let (tx, rx) = mpsc::channel();
        let reader_thread = std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut buf = String::with_capacity(256);
            loop {
                buf.clear();
                match reader.read_line(&mut buf) {
                    Ok(0) => {
                        let _ = tx.send(Err("stdio_json driver closed stdout unexpectedly".into()));
                        break;
                    }
                    Ok(_) => {
                        if tx.send(Ok(buf.clone())).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        let _ = tx.send(Err(format!("failed to read from stdio_json driver: {e}")));
                        break;
                    }
                }
            }
        });

        Ok(Self {
            child,
            stdin,
            lines: rx,
            _reader_thread: Some(reader_thread),
            timeout: iter_timeout(),
        })
    }

    fn exchange(&mut self, req: &ProtoRequest<'_>) -> Result<ProtoResponse, String> {
        let mut line = serde_json::to_string(req)
            .map_err(|e| format!("failed to encode driver request: {e}"))?;
        line.push('\n');
        self.stdin
            .write_all(line.as_bytes())
            .and_then(|_| self.stdin.flush())
            .map_err(|e| format!("failed to write to stdio_json driver: {e}"))?;

        let raw = self.lines.recv_timeout(self.timeout).map_err(|_| {
            let _ = self.child.kill();
            format!(
                "stdio_json driver timed out after {}ms",
                self.timeout.as_millis()
            )
        })??;
        let resp: ProtoResponse = serde_json::from_str(raw.trim()).map_err(|e| {
            format!(
                "invalid JSON from stdio_json driver (`{}`): {e}",
                raw.trim()
            )
        })?;
        if !resp.ok {
            return Err(resp
                .error
                .unwrap_or_else(|| "driver reported ok=false".into()));
        }
        Ok(resp)
    }
}

impl SubjectAdapter for StdioJsonAdapter {
    fn prepare(&mut self, scenario: &ScenarioSpec) -> Result<(), String> {
        let req = ProtoRequest {
            op: "prepare",
            scenario: &scenario.id,
            units: scenario.units,
            iter: 0,
            input: &scenario.input,
        };
        let _ = self.exchange(&req)?;
        Ok(())
    }

    fn run_once(&mut self, scenario: &ScenarioSpec) -> Result<RunOutput, String> {
        self.run_once_iter(scenario, 0)
    }

    fn run_once_iter(
        &mut self,
        scenario: &ScenarioSpec,
        iter_idx: usize,
    ) -> Result<RunOutput, String> {
        let req = ProtoRequest {
            op: "run",
            scenario: &scenario.id,
            units: scenario.units,
            iter: iter_idx,
            input: &scenario.input,
        };
        let resp = self.exchange(&req)?;
        Ok(RunOutput {
            digest: resp.digest,
            custom_metrics: resp.metrics,
        })
    }

    fn target_pid(&self) -> Option<u32> {
        Some(self.child.id())
    }

    fn teardown(&mut self) {
        let _ = self.stdin.write_all(b"{\"op\":\"shutdown\"}\n");
        let _ = self.stdin.flush();
        let deadline = Instant::now() + Duration::from_millis(100);
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl Drop for StdioJsonAdapter {
    fn drop(&mut self) {
        self.teardown();
    }
}

/// Compute a lowercase hex SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push_str(&format!("{b:02x}"));
    }
    out
}

fn iter_timeout() -> Duration {
    std::env::var("TRG_ITER_TIMEOUT_MS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&ms| ms >= 100)
        .map(Duration::from_millis)
        .unwrap_or(DEFAULT_ITER_TIMEOUT)
}

fn kill_pid(pid: u32) {
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill")
            .args(["/F", "/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(windows))]
    {
        let _ = Command::new("kill")
            .args(["-9", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}
