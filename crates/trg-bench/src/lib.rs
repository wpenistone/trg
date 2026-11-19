pub mod adapter;
pub mod agent;
pub mod diagnose;
pub mod history;
pub mod load;
pub mod manifest;
pub mod mcp;
pub mod runner;
pub mod scaffold;
pub mod stats;
pub mod worker;

pub use adapter::{RunOutput, ShellAdapter, StdioJsonAdapter, SubjectAdapter, sha256_hex};
pub use agent::{
    AgentResponse, HostIdentity, Recommendation, ScenarioReport, SensorSummary, Verdict,
    compare_sensors,
};
pub use diagnose::{
    DiagnosticFinding, DiagnosticReport, FlightInspection, inspect_flight_file, run_diagnose,
};
pub use history::{HistoryEntry, RunStore};
pub use load::LoadGuard;
pub use manifest::{BenchManifest, GateConfig, LoadKind, ScenarioSpec, SubjectConfig, SuiteConfig};
pub use runner::{
    export_governor_calibration, export_governor_calibration_with_probe, run_baseline, run_check,
    run_doctor, run_in_process_paired,
};
pub use scaffold::{InitReport, ProjectKind, init_project};
pub use stats::{Dist, PairedComparison, SensorComparison, thermal_drift_ratio};
pub use worker::{
    WorkerConfig, WorkerHandle, WorkerJobRequest, serve_worker_blocking, serve_worker_with_config,
    spawn_worker, spawn_worker_with_config, submit_remote, submit_remote_with_token,
};
