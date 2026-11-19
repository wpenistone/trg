use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Top-level declarative `bench.json` configuration for any project.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BenchManifest {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    /// Project name (e.g. `"opencode"`, `"fff"`, `"my-service"`).
    pub project: String,
    /// Subject execution adapter definition.
    pub subject: SubjectConfig,
    /// Optional baseline subject command for direct paired A/B execution.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_subject: Option<SubjectConfig>,
    /// Named benchmark scenarios to evaluate.
    pub scenarios: Vec<ScenarioSpec>,
    /// Named suites (`screen`, `confirm`, `resilience`, or custom).
    #[serde(default = "default_suites")]
    pub suites: BTreeMap<String, SuiteConfig>,
    /// Hard admissibility and regression gates.
    #[serde(default)]
    pub gates: GateConfig,
    /// Directory for run history and baselines (defaults to `.trg`).
    #[serde(default = "default_state_dir")]
    pub state_dir: PathBuf,
    /// Optional path where verified `trg-host` calibration snapshots are exported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calibration_output: Option<PathBuf>,
    /// Optional default bare-metal worker URL (e.g. `"http://10.0.0.5:7700"`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_worker: Option<String>,
}

/// How the benchmark harness launches and communicates with a subject under test.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SubjectConfig {
    /// Run a fresh shell command per iteration; stdout SHA-256 serves as correctness digest.
    Shell {
        command: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<PathBuf>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
    },
    /// Persistent child process speaking NDJSON over stdin/stdout (zero spawn overhead).
    StdioJson {
        command: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<PathBuf>,
        #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
        env: BTreeMap<String, String>,
    },
}

/// One benchmark scenario with optional fixture input, actuator mapping, and work-unit count.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScenarioSpec {
    pub id: String,
    #[serde(default = "default_units")]
    pub units: usize,
    #[serde(default, skip_serializing_if = "serde_json::Value::is_null")]
    pub input: serde_json::Value,
    /// Expected correctness digest; if omitted, compared against baseline's recorded digest.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_digest: Option<String>,
    /// Optional command-line arguments appended for `Shell` subjects.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    /// Optional `trg-host` actuator ID mapped during calibration export (defaults to `project`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actuator: Option<String>,
}

/// Execution parameters for a named suite (`screen`, `confirm`, `resilience`).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SuiteConfig {
    #[serde(default = "default_warmup")]
    pub warmup_iters: usize,
    #[serde(default = "default_samples")]
    pub sample_iters: usize,
    /// Interleave baseline and candidate (`A, B, B, A, ...`) to cancel thermal/OS drift.
    #[serde(default = "default_true")]
    pub paired_interleave: bool,
    /// Controlled interference load profiles to execute during this suite.
    #[serde(default)]
    pub load_profiles: Vec<LoadKind>,
}

/// Controlled interference profile for contention and governor resilience testing.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoadKind {
    Quiet,
    PeerCpuLight,
    PeerCpuModerate,
    PeerMemoryPressure,
    PeerIoLoad,
}

impl LoadKind {
    /// Canonical lowercase name of this load profile.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Quiet => "quiet",
            Self::PeerCpuLight => "peer_cpu_light",
            Self::PeerCpuModerate => "peer_cpu_moderate",
            Self::PeerMemoryPressure => "peer_memory_pressure",
            Self::PeerIoLoad => "peer_io_load",
        }
    }
}

/// Hard admissibility, tail-latency, energy, contention, noise, and improvement thresholds.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GateConfig {
    /// Reject candidate as `inadmissible` if any scenario's correctness digest diverges.
    #[serde(default = "default_true")]
    pub require_exact_digest: bool,
    /// Minimum relative speedup (e.g. `0.02` = 2%) required to call an `improve` verdict.
    #[serde(default = "default_min_effect")]
    pub min_effect_fraction: f64,
    /// Maximum allowed relative MAD (`mad / p50`) before flagging the run as `noisy`.
    #[serde(default = "default_max_rel_mad")]
    pub max_relative_mad: f64,
    /// Optional hard ceiling on peak RSS in MiB (`inadmissible` if exceeded).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_rss_mb: Option<f64>,
    /// Optional hard ceiling on p95 latency in milliseconds (`inadmissible` if exceeded).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_p95_ms: Option<f64>,
    /// Optional hard ceiling on p99 latency in milliseconds (`inadmissible` if exceeded).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_p99_ms: Option<f64>,
    /// Optional hard ceiling on energy per operation in joules (`inadmissible` if exceeded).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_joules_per_op: Option<f64>,
    /// Optional hard ceiling on sustained power draw in watts (`inadmissible` if exceeded).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_watts: Option<f64>,
    /// Optional ceiling on contention degradation ratio `busy_p95 / quiet_p95` (`inadmissible` if exceeded).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_contention_degradation: Option<f64>,
    /// Maximum tolerated p95 regression fraction on any scenario when p50 improves.
    #[serde(default = "default_max_p95_regress")]
    pub max_p95_regression: f64,
}

impl Default for GateConfig {
    fn default() -> Self {
        Self {
            require_exact_digest: true,
            min_effect_fraction: default_min_effect(),
            max_relative_mad: default_max_rel_mad(),
            max_rss_mb: None,
            max_p95_ms: None,
            max_p99_ms: None,
            max_joules_per_op: None,
            max_watts: None,
            max_contention_degradation: None,
            max_p95_regression: default_max_p95_regress(),
        }
    }
}

impl BenchManifest {
    /// Load and validate a `bench.json` file from `path`.
    pub fn load(path: impl AsRef<Path>) -> Result<Self, String> {
        let raw = std::fs::read_to_string(path.as_ref())
            .map_err(|e| format!("failed to read {}: {e}", path.as_ref().display()))?;
        let manifest: Self = serde_json::from_str(&raw)
            .map_err(|e| format!("invalid manifest JSON in {}: {e}", path.as_ref().display()))?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Save this manifest to `path` as pretty-printed JSON.
    pub fn save(&self, path: impl AsRef<Path>) -> Result<(), String> {
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| format!("failed to serialize manifest: {e}"))?;
        std::fs::write(path.as_ref(), json)
            .map_err(|e| format!("failed to write {}: {e}", path.as_ref().display()))
    }

    /// Validate required fields and positive sample budgets.
    pub fn validate(&self) -> Result<(), String> {
        if self.project.trim().is_empty() {
            return Err("manifest.project must not be empty".into());
        }
        if self.scenarios.is_empty() {
            return Err("manifest.scenarios must contain at least one scenario".into());
        }
        match &self.subject {
            SubjectConfig::Shell { command, .. } | SubjectConfig::StdioJson { command, .. }
                if command.is_empty() =>
            {
                return Err("manifest.subject.command must not be empty".into());
            }
            _ => {}
        }
        Ok(())
    }

    /// Resolve a suite by name, falling back to `screen` defaults if unnamed.
    pub fn suite(&self, name: &str) -> SuiteConfig {
        self.suites.get(name).cloned().unwrap_or_else(|| {
            default_suites()
                .remove(name)
                .unwrap_or_else(SuiteConfig::screen)
        })
    }
}

impl SuiteConfig {
    /// Fast developer/agent screening suite.
    pub fn screen() -> Self {
        Self {
            warmup_iters: 3,
            sample_iters: 15,
            paired_interleave: true,
            load_profiles: vec![LoadKind::Quiet],
        }
    }

    /// High-confidence confirmation suite.
    pub fn confirm() -> Self {
        Self {
            warmup_iters: 5,
            sample_iters: 60,
            paired_interleave: true,
            load_profiles: vec![LoadKind::Quiet],
        }
    }

    /// Contention and adaptive-governor resilience suite.
    pub fn resilience() -> Self {
        Self {
            warmup_iters: 3,
            sample_iters: 20,
            paired_interleave: true,
            load_profiles: vec![
                LoadKind::Quiet,
                LoadKind::PeerCpuLight,
                LoadKind::PeerCpuModerate,
                LoadKind::PeerMemoryPressure,
            ],
        }
    }
}

pub(crate) fn default_suites() -> BTreeMap<String, SuiteConfig> {
    let mut map = BTreeMap::new();
    map.insert("screen".into(), SuiteConfig::screen());
    map.insert("confirm".into(), SuiteConfig::confirm());
    map.insert("resilience".into(), SuiteConfig::resilience());
    map
}

fn default_schema_version() -> u32 {
    1
}

fn default_state_dir() -> PathBuf {
    PathBuf::from(".trg")
}

fn default_units() -> usize {
    1
}

fn default_warmup() -> usize {
    3
}

fn default_samples() -> usize {
    15
}

fn default_true() -> bool {
    true
}

fn default_min_effect() -> f64 {
    0.02
}

fn default_max_rel_mad() -> f64 {
    0.15
}

fn default_max_p95_regress() -> f64 {
    0.05
}
