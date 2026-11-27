use std::process::ExitCode;

use serde::{Deserialize, Serialize};

use crate::stats::{Dist, PairedComparison, SensorComparison};

/// Machine-readable verdict guiding coding agents and CI gates.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    Ready,
    BaselineRecorded,
    Improve,
    Promising,
    Regress,
    Inadmissible,
    Incomparable,
    Noisy,
    NoSignal,
    InfraError,
}

impl Verdict {
    /// Deterministic exit code contract: 0=good, 1=fail, 2=infra, 3=incomparable, 4=noisy, 5=no-signal.
    pub fn exit_code(self) -> ExitCode {
        match self {
            Self::Ready | Self::BaselineRecorded | Self::Improve | Self::Promising => {
                ExitCode::SUCCESS
            }
            Self::Regress | Self::Inadmissible => ExitCode::from(1),
            Self::InfraError => ExitCode::from(2),
            Self::Incomparable => ExitCode::from(3),
            Self::Noisy => ExitCode::from(4),
            Self::NoSignal => ExitCode::from(5),
        }
    }
}

/// Suggested follow-up step attached to a benchmark response.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Recommendation {
    pub code: String,
    pub priority: String,
    pub message: String,
}

/// Hardware + OS + git environment fingerprint for comparability enforcement.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HostIdentity {
    pub os: String,
    pub arch: String,
    pub logical_cores: usize,
    pub physical_cores: usize,
    #[serde(default)]
    pub performance_cores: usize,
    #[serde(default)]
    pub efficiency_cores: usize,
    #[serde(default)]
    pub e_core_speed_ratio: f64,
    pub llc_bytes: usize,
    #[serde(default)]
    pub clock_hz: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ac_power: Option<bool>,
    pub mem_latency_ns: f64,
    pub fork_join_ns: u64,
    pub bandwidth_knee: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_sha: Option<String>,
    #[serde(default)]
    pub git_dirty: bool,
}

impl HostIdentity {
    /// Capture current host hardware identity from `trg_host::HardwareProfile` and git.
    pub fn capture(fast: bool) -> Self {
        let hw = if fast {
            trg_host::HardwareProfile::current()
        } else {
            trg_host::HardwareProfile::probe()
        };
        let sys = trg_host::SystemSnap::capture();
        let (git_sha, git_dirty) = git_identity();
        Self {
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
            logical_cores: hw.logical_cores,
            physical_cores: hw.physical_cores,
            performance_cores: hw.performance_cores,
            efficiency_cores: hw.efficiency_cores,
            e_core_speed_ratio: hw.effective_e_speed(),
            llc_bytes: hw.llc_bytes,
            clock_hz: hw.clock_hz,
            ac_power: sys.ac_power,
            mem_latency_ns: hw.mem_latency_ns,
            fork_join_ns: hw.fork_join_ns,
            bandwidth_knee: hw.bandwidth_knee,
            git_sha,
            git_dirty,
        }
    }

    /// Returns `true` when two runs executed on compatible hardware, cache topology, and power state.
    pub fn hardware_compatible(&self, other: &Self) -> bool {
        let p_match = self.performance_cores == 0
            || other.performance_cores == 0
            || self.performance_cores == other.performance_cores;
        let llc_match =
            self.llc_bytes == 0 || other.llc_bytes == 0 || self.llc_bytes == other.llc_bytes;
        let power_match = match (self.ac_power, other.ac_power) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        };
        self.os == other.os
            && self.arch == other.arch
            && self.physical_cores == other.physical_cores
            && self.logical_cores == other.logical_cores
            && p_match
            && llc_match
            && power_match
    }
}

/// Exterior OS sensor summary for one scenario run (honest `None` when unavailable).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct SensorSummary {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_us_p50: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cpu_ms_total: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rss_peak_mb: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub io_bytes_total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub page_faults_total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub major_page_faults_total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub energy_uj_total: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub energy_scope: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub joules_per_op: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watts: Option<f64>,
}

/// Compute candidate-minus-baseline sensor deltas for multi-objective comparison.
pub fn compare_sensors(baseline: &SensorSummary, candidate: &SensorSummary) -> SensorComparison {
    let rss_delta_mb = match (baseline.rss_peak_mb, candidate.rss_peak_mb) {
        (Some(b), Some(c)) => Some(c - b),
        _ => None,
    };
    let cpu_ms_delta = match (baseline.cpu_us_p50, candidate.cpu_us_p50) {
        (Some(b), Some(c)) => Some((c - b) / 1_000.0),
        _ => None,
    };
    let joules_per_op_delta = match (baseline.joules_per_op, candidate.joules_per_op) {
        (Some(b), Some(c)) => Some(c - b),
        _ => None,
    };
    let major_page_faults_delta = match (
        baseline.major_page_faults_total,
        candidate.major_page_faults_total,
    ) {
        (Some(b), Some(c)) => Some(c as i64 - b as i64),
        _ => None,
    };
    SensorComparison {
        rss_delta_mb,
        cpu_ms_delta,
        joules_per_op_delta,
        major_page_faults_delta,
    }
}

/// Measured result for one `(scenario, load_profile)` pair.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ScenarioReport {
    pub scenario_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub actuator: Option<String>,
    pub load_profile: String,
    pub units: usize,
    pub wall_us: Dist,
    pub digest: String,
    pub correctness_ok: bool,
    pub sensors: SensorSummary,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub baseline_sensors: Option<SensorSummary>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub contention_degradation: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paired: Option<PairedComparison>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub raw_wall_us: Vec<f64>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub custom_metrics: std::collections::BTreeMap<String, f64>,
}

/// Top-level structured response emitted by every `trg` CLI command, worker, and MCP tool.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AgentResponse {
    pub schema_version: u32,
    pub run_id: String,
    pub project: String,
    pub suite: String,
    pub verdict: Verdict,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reason_codes: Vec<String>,
    pub next_action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recommendations: Vec<Recommendation>,
    pub host: HostIdentity,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scenarios: Vec<ScenarioReport>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub calibration_path: Option<String>,
}

impl AgentResponse {
    /// Construct a structured infrastructure/usage error response.
    pub fn infra_error(project: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            schema_version: 1,
            run_id: String::from("error"),
            project: project.into(),
            suite: String::new(),
            verdict: Verdict::InfraError,
            summary: message.into(),
            reason_codes: vec![String::from("infra_error")],
            next_action: String::from("fix_configuration"),
            next_command: Some(String::from("trg doctor")),
            recommendations: Vec::new(),
            host: HostIdentity::capture(true),
            scenarios: Vec::new(),
            calibration_path: None,
        }
    }
}

fn git_identity() -> (Option<String>, bool) {
    let sha = std::process::Command::new("git")
        .args(["rev-parse", "--short=12", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| String::from_utf8(o.stdout).ok())
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    let dirty = std::process::Command::new("git")
        .args(["status", "--porcelain"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| !o.stdout.is_empty())
        .unwrap_or(false);
    (sha, dirty)
}
