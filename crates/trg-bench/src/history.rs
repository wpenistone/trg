use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::agent::{AgentResponse, Verdict};

/// Compact history index row for trend and regression queries.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub run_id: String,
    pub project: String,
    pub suite: String,
    pub verdict: Verdict,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_sha: Option<String>,
}

/// Persistent per-project baseline and append-only run store inside `.trg/`.
#[derive(Clone, Debug)]
pub struct RunStore {
    root: PathBuf,
}

impl RunStore {
    /// Open or prepare a run store rooted at `root`.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// Save `response` as the active per-project baseline (`baseline-<project>.json`).
    pub fn save_baseline(&self, response: &AgentResponse) -> Result<PathBuf, String> {
        self.save_baseline_for(&response.project, response)
    }

    /// Save `response` as the scoped baseline for `project`.
    pub fn save_baseline_for(
        &self,
        project: &str,
        response: &AgentResponse,
    ) -> Result<PathBuf, String> {
        self.ensure_dirs()?;
        let path = self.project_baseline_path(project);
        write_json(&path, response)?;
        let _ = self.record_run(response);
        Ok(path)
    }

    /// Load the active baseline for `project`, falling back to legacy `baseline.json` if project matches.
    pub fn load_baseline_for(&self, project: &str) -> Result<Option<AgentResponse>, String> {
        let scoped = self.project_baseline_path(project);
        if scoped.exists() {
            return read_response(&scoped).map(Some);
        }
        let legacy = self.legacy_baseline_path();
        if legacy.exists() {
            let parsed = read_response(&legacy)?;
            if parsed.project == project {
                return Ok(Some(parsed));
            }
        }
        Ok(None)
    }

    /// Load the legacy unscoped `baseline.json`, if present.
    pub fn load_baseline(&self) -> Result<Option<AgentResponse>, String> {
        let path = self.legacy_baseline_path();
        if !path.exists() {
            return Ok(None);
        }
        read_response(&path).map(Some)
    }

    /// Load the most recent full [`AgentResponse`] recorded for `project`, if any.
    pub fn load_latest_run(&self, project: &str) -> Result<Option<AgentResponse>, String> {
        let entries = self.recent(200);
        for entry in entries {
            if entry.project == project {
                let run_path = self
                    .runs_dir()
                    .join(format!("{}.json", sanitize_id(&entry.run_id)));
                if run_path.exists() {
                    return read_response(&run_path).map(Some);
                }
            }
        }
        Ok(None)
    }

    /// Persist a full run report and append a summary row to `history.jsonl`.
    pub fn record_run(&self, response: &AgentResponse) -> Result<PathBuf, String> {
        self.ensure_dirs()?;
        let safe_id = sanitize_id(&response.run_id);
        let run_path = self.runs_dir().join(format!("{safe_id}.json"));
        write_json(&run_path, response)?;
        let entry = HistoryEntry {
            run_id: response.run_id.clone(),
            project: response.project.clone(),
            suite: response.suite.clone(),
            verdict: response.verdict,
            summary: response.summary.clone(),
            git_sha: response.host.git_sha.clone(),
        };
        let mut line = serde_json::to_string(&entry)
            .map_err(|e| format!("failed to encode history entry: {e}"))?;
        line.push('\n');
        let hist_path = self.history_path();
        let mut file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&hist_path)
            .map_err(|e| format!("failed to open {}: {e}", hist_path.display()))?;
        use std::io::Write;
        file.write_all(line.as_bytes())
            .map_err(|e| format!("failed to append {}: {e}", hist_path.display()))?;
        Ok(run_path)
    }

    /// Read the most recent `limit` history rows in newest-first order.
    pub fn recent(&self, limit: usize) -> Vec<HistoryEntry> {
        let Ok(raw) = std::fs::read_to_string(self.history_path()) else {
            return Vec::new();
        };
        let mut entries: Vec<HistoryEntry> = raw
            .lines()
            .filter_map(|line| serde_json::from_str::<HistoryEntry>(line).ok())
            .collect();
        entries.reverse();
        entries.truncate(limit);
        entries
    }

    fn project_baseline_path(&self, project: &str) -> PathBuf {
        self.root
            .join(format!("baseline-{}.json", sanitize_id(project)))
    }

    fn legacy_baseline_path(&self) -> PathBuf {
        self.root.join("baseline.json")
    }

    fn runs_dir(&self) -> PathBuf {
        self.root.join("runs")
    }

    fn history_path(&self) -> PathBuf {
        self.root.join("history.jsonl")
    }

    fn ensure_dirs(&self) -> Result<(), String> {
        std::fs::create_dir_all(self.runs_dir())
            .map_err(|e| format!("failed to create {}: {e}", self.root.display()))
    }
}

fn read_response(path: &Path) -> Result<AgentResponse, String> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    serde_json::from_str(&raw).map_err(|e| format!("corrupt JSON in {}: {e}", path.display()))
}

fn sanitize_id(id: &str) -> String {
    let clean: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(96)
        .collect();
    if clean.is_empty() {
        String::from("default")
    } else {
        clean
    }
}

fn write_json<T: Serialize>(path: &Path, val: &T) -> Result<(), String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    let text = serde_json::to_string_pretty(val).map_err(|e| format!("JSON encode error: {e}"))?;
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = path.with_extension(format!("json.tmp.{}.{seq}", std::process::id()));
    std::fs::write(&tmp, text).map_err(|e| format!("failed to write {}: {e}", tmp.display()))?;
    if let Err(e) = std::fs::rename(&tmp, path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("failed to replace {}: {e}", path.display()));
    }
    Ok(())
}
