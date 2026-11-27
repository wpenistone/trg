use std::cell::Cell;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use trg::{Actuator, Cap, Claim, Decision, FlightConfig, Focus, Log, Policy, Quantity};

pub(crate) const DEFAULT_SENSOR_TTL: Duration = Duration::from_millis(15);
const FAST_SPAN_THRESHOLD_NS: f64 = 500_000.0;

use crate::artifact::ArtifactSlot;
use crate::background::{
    HarvestOutcome, SLACK_ACTUATOR, SlackWorker, SpeculativeJob, WorkStep, default_slack_actuator,
    pick_best_job, spawn_worker,
};
use crate::control::{ControlState, FocusGuard, Pacer, Reclaimable, YieldToken};
use crate::dispatch::{DecisionTrace, PathEntry, RunContext, Task};
use crate::hardware::{HardwareProfile, WorkClass};
use crate::peer::{PeerMesh, PeerSummary};
use crate::process::{ProcessDelta, ProcessSnap};
use crate::qos::{PriorityClass, QosGuard};
use crate::sensors::SensorSource;
use crate::session::{
    GovernedHost, SpanTicket, TIER_ALL_CORES, TIER_P_CORES, qos_router_name, tier_router_name,
    trim_reclaimables_by_deficit, trim_reclaimables_to_limit,
};
use crate::system::SystemSnap;

/// Backwards-compatible alias for [`Host`].
pub type SharedHost = Host;

/// Backwards-compatible alias for [`Span`].
pub type DetachedSpan = Span;

/// Process-wide shared host controller usable from any thread without setup.
pub fn global() -> &'static Host {
    static GLOBAL: LazyLock<Host> = LazyLock::new(Host::empty);
    &GLOBAL
}

struct AutoSaveGuard {
    inner: Arc<Mutex<GovernedHost>>,
    path: PathBuf,
}

impl Drop for AutoSaveGuard {
    fn drop(&mut self) {
        let snap = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.export_calibration()
        };
        let _ = write_calibration_atomic(&self.path, &snap);
    }
}

struct SensorCache {
    ttl_ns: AtomicU64,
    entry: Mutex<Option<(Instant, SystemSnap, Vec<trg::Observation>)>>,
}

impl SensorCache {
    fn new(ttl: Duration) -> Self {
        Self {
            ttl_ns: AtomicU64::new(ttl.as_nanos().min(u64::MAX as u128) as u64),
            entry: Mutex::new(None),
        }
    }

    fn set_ttl(&self, ttl: Duration) {
        self.ttl_ns.store(
            ttl.as_nanos().min(u64::MAX as u128) as u64,
            Ordering::Relaxed,
        );
    }

    fn invalidate(&self) {
        if let Ok(mut guard) = self.entry.lock() {
            *guard = None;
        }
    }

    fn get_fresh(&self) -> Option<(SystemSnap, Vec<trg::Observation>)> {
        let ttl_ns = self.ttl_ns.load(Ordering::Relaxed);
        if ttl_ns == 0 {
            return None;
        }
        let guard = self.entry.lock().unwrap_or_else(|e| e.into_inner());
        let (ts, sys, extra) = guard.as_ref()?;
        if (ts.elapsed().as_nanos() as u64) < ttl_ns {
            Some((*sys, extra.clone()))
        } else {
            None
        }
    }

    fn store(&self, sys: &SystemSnap, extra: &[trg::Observation]) {
        if self.ttl_ns.load(Ordering::Relaxed) == 0 {
            return;
        }
        let mut guard = self.entry.lock().unwrap_or_else(|e| e.into_inner());
        *guard = Some((Instant::now(), *sys, extra.to_vec()));
    }
}

/// Primary thread-safe TRG runtime that never holds its lock across OS sensors, disk I/O, or work spans.
#[derive(Clone)]
pub struct Host {
    inner: Arc<Mutex<GovernedHost>>,
    control: Arc<ControlState>,
    slack_queue: Arc<Mutex<Vec<SpeculativeJob>>>,
    sensor_cache: Arc<SensorCache>,
    span_counter: Arc<AtomicU64>,
    _auto_save: Option<Arc<AutoSaveGuard>>,
}

impl fmt::Debug for Host {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let queued = self.slack_queue.lock().map(|q| q.len()).unwrap_or(0);
        f.debug_struct("Host")
            .field("control", &self.control)
            .field("queued_speculative_jobs", &queued)
            .finish()
    }
}

impl Host {
    /// Create a thread-safe runtime that auto-registers actuators and routers on first use.
    pub fn empty() -> Self {
        Self::new([])
    }

    /// Create a thread-safe runtime using [`HardwareProfile::fast`] with zero startup probing.
    pub fn fast(actuators: impl IntoIterator<Item = Actuator>) -> Self {
        Self::with_profile(actuators, HardwareProfile::fast())
    }

    /// Create a thread-safe runtime with initial `actuators`.
    pub fn new(actuators: impl IntoIterator<Item = Actuator>) -> Self {
        Self::with_profile(actuators, HardwareProfile::probe())
    }

    /// Create a thread-safe runtime with an explicit hardware profile.
    pub fn with_profile(
        actuators: impl IntoIterator<Item = Actuator>,
        profile: &'static HardwareProfile,
    ) -> Self {
        Self::from_parts(
            actuators,
            profile,
            None,
            Some(FlightConfig::default()),
            None,
            Policy::default(),
            None,
            DEFAULT_SENSOR_TTL,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn from_parts(
        actuators: impl IntoIterator<Item = Actuator>,
        profile: &'static HardwareProfile,
        peer: Option<Arc<PeerMesh>>,
        flight_config: Option<FlightConfig>,
        incident_dir: Option<PathBuf>,
        policy: Policy,
        auto_save_path: Option<PathBuf>,
        sensor_ttl: Duration,
    ) -> Self {
        let host = GovernedHost::from_parts(
            actuators,
            profile,
            peer,
            flight_config,
            incident_dir,
            policy,
        );
        let control = host.control_state();
        let inner = Arc::new(Mutex::new(host));
        let auto_save = auto_save_path.map(|path| {
            Arc::new(AutoSaveGuard {
                inner: Arc::clone(&inner),
                path,
            })
        });
        Self {
            inner,
            control,
            slack_queue: Arc::new(Mutex::new(Vec::new())),
            sensor_cache: Arc::new(SensorCache::new(sensor_ttl)),
            span_counter: Arc::new(AtomicU64::new(0)),
            _auto_save: auto_save,
        }
    }

    /// Update the TTL for cached OS system sensor snapshots (`Duration::ZERO` disables caching).
    pub fn set_sensor_ttl(&self, ttl: Duration) {
        self.sensor_cache.set_ttl(ttl);
    }

    /// Force an immediate fresh OS sensor capture and refresh the TTL cache.
    pub fn refresh_sensors(&self) -> SystemSnap {
        self.sensor_cache.invalidate();
        let (sys, _) = self.capture_sensors_fresh();
        sys
    }

    /// Current active operating [`Policy`].
    pub fn policy(&self) -> Policy {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.policy()
    }

    /// Update the operating [`Policy`] live at runtime.
    pub fn set_policy(&self, policy: Policy) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.set_policy(policy);
    }

    /// Lock-free cooperative yield handle (~1ns atomic check) for background tasks.
    pub fn yield_token(&self) -> YieldToken {
        self.control.token()
    }

    /// Lock-free RAII guard marking an interactive focus period; preempts local and peer slack immediately.
    pub fn enter_focus(&self) -> FocusGuard {
        self.control.enter_focus()
    }

    /// Create an interruptible [`Pacer`] bound to this host's yield signal.
    pub fn pacer(&self) -> Pacer {
        Pacer::new(self.yield_token())
    }

    /// Immediately preempt all currently issued background [`YieldToken`]s.
    pub fn preempt_background(&self) {
        self.control.preempt_background();
    }

    /// Inspect live peer instances if this host joined a cross-process [`PeerMesh`].
    pub fn peer_summary(&self) -> Option<PeerSummary> {
        self.control.peer().map(|p| p.summary())
    }

    /// Create a self-settling [`ArtifactSlot`] tied to `claim_id` on this host.
    pub fn artifact_slot<T>(
        &self,
        claim_id: impl Into<String>,
        expected_saving: f64,
    ) -> Arc<ArtifactSlot<T>> {
        ArtifactSlot::new(self.clone(), claim_id, expected_saving)
    }

    /// Register a [`Reclaimable`] resident cache/pool for proactive memory-cliff trimming.
    pub fn register_reclaimable(&self, cache: Arc<dyn Reclaimable>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.register_reclaimable(cache);
    }

    /// Register a custom [`SensorSource`] (e.g. GPU, network, DB pool) into the price loop.
    pub fn register_sensor_source(&self, source: Arc<dyn SensorSource>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.register_sensor_source(source);
        self.sensor_cache.invalidate();
    }

    /// Install an optional post-trim allocator purge hook (e.g. `malloc_trim(0)` / `mi_collect(true)`).
    pub fn set_on_reclaim(&self, hook: Arc<dyn Fn(usize) + Send + Sync>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.set_on_reclaim(hook);
    }

    /// Install a causal observability listener invoked outside locks after each governed dispatch.
    pub fn set_on_trace(&self, hook: Arc<dyn Fn(&DecisionTrace) + Send + Sync>) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.set_on_trace(hook);
    }

    pub(crate) fn heartbeat_peer(&self) {
        let _ = self.control.refresh_peer_status();
    }

    /// Sample live memory trajectory and trim registered [`Reclaimable`] caches ahead of pressure cliffs.
    pub fn enforce_memory_budget(&self, horizon_ns: f64) -> usize {
        let sys = SystemSnap::capture();
        let (deficit, reclaimables, hook) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let deficit = guard.evaluate_memory_budget(&sys, horizon_ns);
            if deficit == 0 {
                return 0;
            }
            let (reclaimables, hook) = guard.snapshot_reclaimables();
            (deficit, reclaimables, hook)
        };
        let freed = trim_reclaimables_by_deficit(&reclaimables, deficit, hook.as_deref());
        let dump = if freed > 0 {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.record_reclaim_result(freed)
        } else {
            None
        };
        if let Some(d) = dump {
            d.write();
        }
        freed
    }

    /// Trim registered [`Reclaimable`] caches so combined residency fits within `max_total_bytes`.
    pub fn enforce_memory_limit(&self, max_total_bytes: usize) -> usize {
        let (reclaimables, hook) = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.snapshot_reclaimables()
        };
        let freed = trim_reclaimables_to_limit(&reclaimables, max_total_bytes, hook.as_deref());
        if freed > 0 {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.publish_memory_footprint();
        }
        freed
    }

    /// Sample live sensors and decide efforts under a short lock (all OS/sensor I/O runs unlocked).
    pub fn decide(&self, claims: &[Claim], caps: &[Cap]) -> Decision {
        self.decide_focus(claims, caps, None)
    }

    /// Sample live sensors and decide efforts with optional human focus lateness.
    pub fn decide_focus(&self, claims: &[Claim], caps: &[Cap], focus: Option<&Focus>) -> Decision {
        let _ = self.control.refresh_peer_status();
        let (sys, extra) = self.capture_sensors_unlocked();
        let (decision, dump) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let obs = guard.observe_and_track(&sys, extra);
            guard.decide_with_observations(&obs, claims, caps, focus)
        };
        if let Some(d) = dump {
            d.write();
        }
        decision
    }

    /// Settle a named claim's realized saving to update governor fidelity beliefs.
    pub fn settle(&self, claim: impl Into<String>, realized: f64) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.settle(claim, realized);
    }

    /// Decay accumulated belief inertia using wall-clock `dt_secs` and `half_life_secs`.
    pub fn decay_elapsed(&self, dt_secs: f64, half_life_secs: f64) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.decay_elapsed(dt_secs, half_life_secs);
    }

    /// Export the surviving bounded flight-recorder buffer as a replayable [`Log`].
    pub fn flight_recorder_log(&self) -> Log {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.flight_recorder_log()
    }

    /// Export the surviving bounded flight-recorder buffer in compact binary delta format.
    pub fn flight_recorder_binary(&self) -> Vec<u8> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.flight_recorder_binary()
    }

    /// Export a JSON summary of ring-buffer stats and captured incidents.
    pub fn flight_summary_json(&self) -> String {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.flight_summary_json()
    }

    /// Enqueue opportunistic background work to run during idle slack windows.
    pub fn submit_speculative(&self, mut job: SpeculativeJob) {
        job.touch_enqueued();
        let mut q = self.slack_queue.lock().unwrap_or_else(|e| e.into_inner());
        q.push(job);
    }

    /// Number of opportunistic jobs currently queued for idle slack harvesting.
    pub fn pending_speculative(&self) -> usize {
        self.slack_queue.lock().map(|q| q.len()).unwrap_or_default()
    }

    /// Execute one incremental slice of the highest-ROI speculative job if real idle slack exists.
    pub fn harvest_slack_once(&self) -> Option<HarvestOutcome> {
        if self
            .control
            .refresh_peer_status()
            .is_some_and(|s| s.peer_focus_active || s.peer_memory_critical)
        {
            return None;
        }
        let token = self.yield_token();
        if token.should_yield() {
            return None;
        }

        let (sys, extra) = self.capture_sensors_unlocked();

        let (mut job, effort, chosen_qos, dump) = {
            let mut q = self.slack_queue.lock().unwrap_or_else(|e| e.into_inner());
            if q.is_empty() {
                return None;
            }
            let claims: Vec<Claim> = q.iter().map(|j| j.claim.clone()).collect();
            let (decision, obs, dump) = {
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                guard.governor.ensure_actuator(default_slack_actuator());
                let obs = guard.observe_and_track(&sys, extra);
                let (decision, dump) = guard.decide_with_observations(&obs, &claims, &[], None);
                (decision, obs, dump)
            };
            let effort = decision.effort_of(SLACK_ACTUATOR).unwrap_or(0.0);
            if !effort.is_finite() || effort <= 0.0 {
                if let Some(d) = dump {
                    d.write();
                }
                return None;
            }
            let Some(idx) = pick_best_job(&q, &decision) else {
                if let Some(d) = dump {
                    d.write();
                }
                return None;
            };
            let job = q.swap_remove(idx);
            let chosen_qos = {
                let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
                guard.choose_qos(&job.id, false, &decision, &obs, &job.claim)
            };
            (job, effort, chosen_qos, dump)
        };
        if let Some(d) = dump {
            d.write();
        }

        if token.should_yield() {
            let mut q = self.slack_queue.lock().unwrap_or_else(|e| e.into_inner());
            q.push(job);
            return None;
        }

        let job_id = job.id.clone();
        let _qos = QosGuard::enter(chosen_qos);
        let span = self.start_span_scoped(
            SLACK_ACTUATOR.to_owned(),
            None,
            job_id.clone(),
            1,
            Some((qos_router_name(&job_id), chosen_qos)),
            None,
            false,
        );
        let step_res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| job.step(&token)));
        let (completed_units, finished) = match step_res {
            Ok(WorkStep::More { completed_units }) => (completed_units, false),
            Ok(WorkStep::Done { completed_units }) => (completed_units, true),
            Err(_) => {
                span.finish(1);
                return None;
            }
        };
        span.finish(completed_units.max(1));

        if !finished {
            let mut q = self.slack_queue.lock().unwrap_or_else(|e| e.into_inner());
            q.push(job);
        }

        Some(HarvestOutcome {
            job_id,
            effort,
            completed_units,
            finished,
            qos: chosen_qos,
        })
    }

    /// Spawn a managed background thread that harvests idle slack and enforces memory budgets.
    pub fn spawn_slack_worker(&self, idle_poll: Duration) -> SlackWorker {
        spawn_worker(self.clone(), idle_poll)
    }

    /// Start a lock-free work [`Span`]; the internal mutex is not held while the span runs.
    pub fn start_span(
        &self,
        actuator: impl Into<String>,
        op: impl Into<String>,
        threads: usize,
    ) -> Span {
        self.start_span_scoped(actuator.into(), None, op.into(), threads, None, None, false)
    }

    #[allow(clippy::too_many_arguments)]
    fn start_span_scoped(
        &self,
        actuator: String,
        router: Option<String>,
        op: String,
        threads: usize,
        qos_feedback: Option<(String, PriorityClass)>,
        tier_feedback: Option<(String, String)>,
        allow_stride: bool,
    ) -> Span {
        let threads = threads.max(1);
        let seq = self.span_counter.fetch_add(1, Ordering::Relaxed);
        let (ticket, lightweight) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let lightweight = if allow_stride {
                guard
                    .meter
                    .get(&op)
                    .and_then(|c| c.duration_center())
                    .is_some_and(|dur| {
                        if dur < FAST_SPAN_THRESHOLD_NS {
                            let stride = (FAST_SPAN_THRESHOLD_NS / dur.max(100.0))
                                .ceil()
                                .clamp(2.0, 64.0) as u64;
                            !seq.is_multiple_of(stride)
                        } else {
                            false
                        }
                    })
            } else {
                false
            };
            let ticket = guard.begin_span(&actuator, &op, Instant::now());
            (ticket, lightweight)
        };
        let start = if lightweight {
            ProcessSnap::wall_only()
        } else {
            ProcessSnap::capture()
        };
        self.control.add_thread_demand(threads);
        Span {
            host: self.clone(),
            actuator,
            router,
            op,
            threads,
            qos_feedback,
            tier_feedback,
            ticket,
            start,
            lightweight,
            finished: false,
            last_sys_check: Cell::new(None),
        }
    }

    /// Decide effort/threads/QoS with zero lock-held I/O, run `f` unlocked, and fold telemetry on completion.
    pub fn run<R>(&self, task: Task, f: impl FnOnce(&RunContext) -> R) -> R {
        let _focus = task.is_interactive.then(|| self.enter_focus());
        let _ = self.control.refresh_peer_status();
        let (sys, extra) = self.capture_sensors_unlocked();
        let (ctx, dump, trace, trace_hook) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let (ctx, dump, trace) = guard.prepare_run_from(&task, &sys, extra);
            let hook = guard.snapshot_trace_hook();
            (ctx, dump, trace, hook)
        };
        if let Some(d) = dump {
            d.write();
        }
        if let Some(hook) = trace_hook {
            hook(&trace);
        }
        let qos_fb = task
            .qos
            .is_none()
            .then(|| (qos_router_name(&task.op), ctx.qos));
        let tier_fb = (task.work_class == WorkClass::Elastic
            && matches!(ctx.variant.as_str(), TIER_P_CORES | TIER_ALL_CORES))
        .then(|| (tier_router_name(&task.op), ctx.variant.clone()));
        let allow_stride = tier_fb.is_none();
        let span = self.start_span_scoped(
            task.actuator.clone(),
            None,
            task.op.clone(),
            ctx.threads,
            qos_fb,
            tier_fb,
            allow_stride,
        );
        // Skip kernel QoS transitions on strided sub-ms micro-ops unless explicitly pinned.
        let _qos = (!span.lightweight || task.qos.is_some()).then(|| QosGuard::enter(ctx.qos));
        let out = f(&ctx);
        span.finish(task.units.max(1));
        out
    }

    /// Decide the winning path variant + QoS with zero lock-held I/O, run unlocked, and fold telemetry.
    pub fn run_paths<R>(&self, task: Task, paths: &mut [PathEntry<'_, R>]) -> R {
        assert!(!paths.is_empty(), "run_paths requires at least one path");
        let _focus = task.is_interactive.then(|| self.enter_focus());
        let _ = self.control.refresh_peer_status();
        let names: Vec<&str> = paths.iter().map(|(n, _)| *n).collect();
        let (sys, extra) = self.capture_sensors_unlocked();
        let (ctx, idx, dump, trace, trace_hook) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let (ctx, idx, dump, trace) = guard.prepare_run_paths_from(&task, &names, &sys, extra);
            let hook = guard.snapshot_trace_hook();
            (ctx, idx, dump, trace, hook)
        };
        if let Some(d) = dump {
            d.write();
        }
        if let Some(hook) = trace_hook {
            hook(&trace);
        }
        let qos_fb = task
            .qos
            .is_none()
            .then(|| (qos_router_name(&task.op), ctx.qos));
        let span = self.start_span_scoped(
            task.actuator.clone(),
            Some(task.op.clone()),
            ctx.variant.clone(),
            ctx.threads,
            qos_fb,
            None,
            true,
        );
        let _qos = (!span.lightweight || task.qos.is_some()).then(|| QosGuard::enter(ctx.qos));
        let out = (paths[idx].1)(&ctx);
        span.finish(task.units.max(1));
        out
    }

    /// Decide effort/threads/QoS unlocked, run an async future with poll-scoped QoS, and fold telemetry.
    pub fn run_async<F, R>(
        &self,
        task: Task,
        f: impl FnOnce(RunContext) -> F,
    ) -> impl std::future::Future<Output = R>
    where
        F: std::future::Future<Output = R>,
    {
        let focus = task.is_interactive.then(|| self.enter_focus());
        let _ = self.control.refresh_peer_status();
        let (sys, extra) = self.capture_sensors_unlocked();
        let (ctx, dump, trace, trace_hook) = {
            let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            let (ctx, dump, trace) = guard.prepare_run_from(&task, &sys, extra);
            let hook = guard.snapshot_trace_hook();
            (ctx, dump, trace, hook)
        };
        if let Some(d) = dump {
            d.write();
        }
        if let Some(hook) = trace_hook {
            hook(&trace);
        }
        let qos = ctx.qos;
        let qos_fb = task.qos.is_none().then(|| (qos_router_name(&task.op), qos));
        let tier_fb = (task.work_class == WorkClass::Elastic
            && matches!(ctx.variant.as_str(), TIER_P_CORES | TIER_ALL_CORES))
        .then(|| (tier_router_name(&task.op), ctx.variant.clone()));
        let allow_stride = tier_fb.is_none();
        let span = self.start_span_scoped(
            task.actuator.clone(),
            None,
            task.op.clone(),
            ctx.threads,
            qos_fb,
            tier_fb,
            allow_stride,
        );
        let units = task.units.max(1);
        let fut = f(ctx);
        async move {
            let _focus = focus;
            let out = crate::async_rt::with_qos(qos, fut).await;
            span.finish(units);
            out
        }
    }

    /// Execute `work` across contiguous chunks of `items`, propagating governed threads, QoS, and [`YieldToken`].
    pub fn par_chunks<T, F>(&self, mut task: Task, items: &[T], work: F)
    where
        T: Sync,
        F: Fn(&[T], &YieldToken) + Sync,
    {
        if items.is_empty() {
            return;
        }
        task.units = items.len();
        let token = self.yield_token();
        self.run(task, |ctx| {
            let item_bytes = std::mem::size_of::<T>().max(1);
            let chunk_size = ctx.chunk_units(item_bytes).max(1);
            let num_chunks = items.len().div_ceil(chunk_size);
            let workers = ctx.threads.max(1).min(num_chunks);
            if workers <= 1 {
                for chunk in items.chunks(chunk_size) {
                    work(chunk, &token);
                }
                return;
            }
            let next_chunk = AtomicUsize::new(0);
            let qos = ctx.qos;
            let run_worker = || {
                let _qos = QosGuard::enter(qos);
                loop {
                    let idx = next_chunk.fetch_add(1, Ordering::Relaxed);
                    let start = idx.saturating_mul(chunk_size);
                    if start >= items.len() {
                        break;
                    }
                    let end = (start + chunk_size).min(items.len());
                    work(&items[start..end], &token);
                }
            };
            std::thread::scope(|scope| {
                for _ in 1..workers {
                    scope.spawn(run_worker);
                }
                run_worker();
            });
        });
    }

    /// Export learned calibration state as a compact text snapshot.
    pub fn export_calibration(&self) -> String {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.export_calibration()
    }

    /// Import learned calibration state from [`Host::export_calibration`].
    pub fn import_calibration(&self, snapshot: &str) {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        guard.import_calibration(snapshot);
    }

    /// Save hardware profile and learned calibration snapshot atomically to `path`.
    pub fn save_calibration(&self, path: impl AsRef<Path>) -> std::io::Result<()> {
        write_calibration_atomic(path.as_ref(), &self.export_calibration())
    }

    /// Persist calibration to the configured `calibration_path` if auto-save is enabled.
    pub fn flush_calibration(&self) -> std::io::Result<bool> {
        let Some(ref guard) = self._auto_save else {
            return Ok(false);
        };
        write_calibration_atomic(&guard.path, &self.export_calibration())?;
        Ok(true)
    }

    /// Load learned calibration snapshot from `path`.
    pub fn load_calibration(&self, path: impl AsRef<Path>) -> std::io::Result<()> {
        let text = std::fs::read_to_string(path)?;
        self.import_calibration(&text);
        Ok(())
    }

    fn capture_sensors_unlocked(&self) -> (SystemSnap, Vec<trg::Observation>) {
        if let Some(cached) = self.sensor_cache.get_fresh() {
            return cached;
        }
        self.capture_sensors_fresh()
    }

    fn capture_sensors_fresh(&self) -> (SystemSnap, Vec<trg::Observation>) {
        let sys = SystemSnap::capture();
        let sources = {
            let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.snapshot_sensor_sources()
        };
        let mut extra = Vec::new();
        for src in &sources {
            extra.extend(src.sample());
        }
        self.sensor_cache.store(&sys, &extra);
        (sys, extra)
    }
}

/// Unified lock-free active work span handle returned by [`Host::start_span`].
pub struct Span {
    host: Host,
    actuator: String,
    router: Option<String>,
    op: String,
    threads: usize,
    qos_feedback: Option<(String, PriorityClass)>,
    tier_feedback: Option<(String, String)>,
    ticket: SpanTicket,
    start: ProcessSnap,
    lightweight: bool,
    finished: bool,
    last_sys_check: Cell<Option<Instant>>,
}

impl Drop for Span {
    fn drop(&mut self) {
        if !self.finished {
            self.host.control.sub_thread_demand(self.threads);
            let mut guard = self.host.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.cancel_span(&self.actuator);
        }
    }
}

impl Span {
    /// Derive remaining-work cancelability from unit progress or elapsed time vs cadence center.
    pub fn progress_cancelability(&self, completed_units: usize, total_units: usize) -> Quantity {
        if total_units > 0 {
            let rem = total_units.saturating_sub(completed_units) as f64;
            return Quantity::derived(rem / (total_units as f64));
        }
        let expected_ns = {
            let guard = self.host.inner.lock().unwrap_or_else(|e| e.into_inner());
            guard.meter.get(&self.op).and_then(|c| c.duration_center())
        };
        if let Some(expected) = expected_ns
            && expected > 0.0
        {
            let elapsed_ns = self.start.wall.elapsed().as_nanos() as f64;
            let rem = (expected - elapsed_ns).max(0.0);
            return Quantity::derived(rem / expected);
        }
        Quantity::absent()
    }

    /// Check whether this in-flight span should yield to interactive focus debt or memory exhaustion.
    pub fn should_yield(&self, focus: Option<&Focus>) -> bool {
        if let Some(f) = focus
            && f.actuator.as_deref() != Some(self.actuator.as_str())
            && f.debt.get().is_some_and(|d| d > 0.0)
        {
            return true;
        }
        let token = self.host.yield_token();
        if token.memory_critical() {
            return true;
        }
        let now = Instant::now();
        let should_poll = self
            .last_sys_check
            .get()
            .is_none_or(|prev| now.saturating_duration_since(prev) >= Duration::from_millis(10));
        if should_poll {
            self.last_sys_check.set(Some(now));
            let sys = SystemSnap::capture();
            let exhausted = sys.mem_avail_bytes == Some(0) || sys.commit_avail_bytes == Some(0);
            self.host.control.set_memory_critical(exhausted);
            if exhausted {
                return true;
            }
        }
        false
    }

    /// Complete the span and fold measurements back into the host under a short lock.
    pub fn finish(mut self, completed_units: usize) -> ProcessDelta {
        self.finished = true;
        self.host.control.sub_thread_demand(self.threads);
        let (end_opt, delta) = if self.lightweight {
            let wall_ns = self.start.wall.elapsed().as_nanos() as f64;
            (None, ProcessDelta::wall_only(wall_ns))
        } else {
            let end = ProcessSnap::capture();
            let delta = self.start.delta(&end);
            (Some(end), delta)
        };
        let mut guard = self.host.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(ref end) = end_opt {
            guard.sensors.record_process_snap(end);
        }
        let isolated = guard.end_span_isolated(&self.actuator, self.ticket);
        let qos_fb = self.qos_feedback.as_ref().map(|(r, c)| (r.as_str(), *c));
        let tier_fb = self
            .tier_feedback
            .as_ref()
            .map(|(r, v)| (r.as_str(), v.as_str()));
        guard.finish_delta(
            &self.actuator,
            self.router.as_deref(),
            qos_fb,
            tier_fb,
            &self.op,
            self.threads,
            self.ticket.interval_ns,
            &delta,
            completed_units,
            isolated,
        );
        delta
    }
}

fn write_calibration_atomic(path: &Path, content: &str) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("cal.tmp.{}", std::process::id()));
    std::fs::write(&tmp, content)?;
    if std::fs::rename(&tmp, path).is_err() {
        let _ = std::fs::remove_file(&tmp);
        std::fs::write(path, content)?;
    }
    Ok(())
}
