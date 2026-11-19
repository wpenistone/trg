use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use trg::{Actuator, Claim, Dimension, Resource};

use crate::control::YieldToken;
use crate::shared::Host;

const AGING_TAU_SECS: f64 = 10.0;
const MAX_AGE_BONUS: f64 = 2.0;

/// Incremental progress returned by one slice of a [`SpeculativeJob`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WorkStep {
    /// More slices remain; job stays queued for the next idle slack window.
    More { completed_units: usize },
    /// Job completed and should be removed from the speculative queue.
    Done { completed_units: usize },
}

/// Opportunistic background work executed during idle slack and preempted immediately on focus.
pub struct SpeculativeJob {
    /// Stable claim ID tracked by governor fidelity settlement.
    pub id: String,
    /// Underlying economic claim (e.g. from `Meter::claim_anticipatory` or `Claim::named`).
    pub claim: Claim,
    enqueued_at: Instant,
    work: Box<dyn FnMut(&YieldToken) -> WorkStep + Send>,
}

impl SpeculativeJob {
    /// Create an opportunistic job routed to the `"background_slack"` actuator.
    pub fn new(
        id: impl Into<String>,
        claim: Claim,
        work: impl FnMut(&YieldToken) -> WorkStep + Send + 'static,
    ) -> Self {
        let id = id.into();
        let mut claim = claim;
        claim.id = id.clone();
        if !claim.actuators.iter().any(|a| a == SLACK_ACTUATOR) {
            claim = claim.on(SLACK_ACTUATOR);
        }
        Self {
            id,
            claim,
            enqueued_at: Instant::now(),
            work: Box::new(work),
        }
    }

    pub(crate) fn step(&mut self, token: &YieldToken) -> WorkStep {
        (self.work)(token)
    }

    pub(crate) fn touch_enqueued(&mut self) {
        self.enqueued_at = Instant::now();
    }
}

/// Summary of one speculative slice executed during idle slack.
#[derive(Clone, Debug, PartialEq)]
pub struct HarvestOutcome {
    /// ID of the speculative job that ran.
    pub job_id: String,
    /// Effort granted by the governor for this slack window.
    pub effort: f64,
    /// Units completed during this slice.
    pub completed_units: usize,
    /// `true` if the job finished and was retired from the queue.
    pub finished: bool,
    /// OS priority tier dynamically selected for this slack slice.
    pub qos: crate::qos::PriorityClass,
}

/// Managed background thread that harvests idle slack and enforces memory budgets; stops on drop.
pub struct SlackWorker {
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl SlackWorker {
    /// Stop the background slack worker and join its thread.
    pub fn stop(mut self) {
        self.stop_inner();
    }

    fn stop_inner(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for SlackWorker {
    fn drop(&mut self) {
        self.stop_inner();
    }
}

pub(crate) const SLACK_ACTUATOR: &str = "background_slack";

pub(crate) fn default_slack_actuator() -> Actuator {
    Actuator::new(SLACK_ACTUATOR, Resource::CPU, 0.0, 0.25)
        .overhead(0.1, 0.25)
        .couples(Resource::MEMORY, 0.0)
        .couples(Resource::IO, 0.0)
        .couples(Resource::POWER, 0.5)
}

pub(crate) fn pick_best_job(jobs: &[SpeculativeJob], decision: &trg::Decision) -> Option<usize> {
    let now = Instant::now();
    let mut best: Option<(usize, f64)> = None;
    for (idx, job) in jobs.iter().enumerate() {
        let pull: f64 = decision
            .contributions
            .iter()
            .filter(|c| c.claim == job.id && c.dimension != Dimension::Deadline)
            .map(|c| c.amount)
            .sum();
        let deadline = job.claim.deadline.get().unwrap_or(0.0).max(0.0);
        let base_score = pull + deadline;
        if !base_score.is_finite() || base_score <= 0.0 {
            continue;
        }
        let waited_secs = now.saturating_duration_since(job.enqueued_at).as_secs_f64();
        let age_bonus = (waited_secs / AGING_TAU_SECS).min(MAX_AGE_BONUS);
        let score = base_score * (1.0 + age_bonus);
        let replace = match best {
            None => true,
            Some((_, best_score)) => score > best_score,
        };
        if replace {
            best = Some((idx, score));
        }
    }
    best.map(|(idx, _)| idx)
}

pub(crate) fn spawn_worker(host: Host, idle_poll: Duration) -> SlackWorker {
    let stop = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&stop);
    let poll = idle_poll.max(Duration::from_millis(1));
    let handle = std::thread::Builder::new()
        .name("trg-slack".into())
        .spawn(move || {
            let _ = crate::qos::apply_thread_qos(crate::qos::PriorityClass::Efficient);
            let mut last_housekeep = Instant::now() - Duration::from_secs(1);
            let housekeep_interval = Duration::from_millis(100);
            let braking_horizon_ns = 2_000_000_000.0;
            while !flag.load(Ordering::Acquire) {
                if last_housekeep.elapsed() >= housekeep_interval {
                    last_housekeep = Instant::now();
                    host.heartbeat_peer();
                    host.enforce_memory_budget(braking_horizon_ns);
                }
                if host.harvest_slack_once().is_none() {
                    std::thread::sleep(poll);
                } else {
                    std::thread::yield_now();
                }
            }
        })
        .expect("spawn trg-slack thread");
    SlackWorker {
        stop,
        handle: Some(handle),
    }
}
