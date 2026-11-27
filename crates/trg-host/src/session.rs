use std::cell::Cell;
use std::collections::BTreeMap;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use trg::{
    Actuator, CacheStats, Cap, Claim, Decision, FlightConfig, FlightRecorder, Focus, Governor, Log,
    Meter, Observation, Outcome, Policy, PolicyPreset, Quantity, Resource, RouteChoice, Router,
    UslModel, Variant,
};

use crate::control::{ControlState, FocusGuard, Pacer, Reclaimable, YieldToken};
use crate::dispatch::{DecisionTrace, PathEntry, RunContext, Task};
use crate::hardware::{HardwareProfile, WorkClass};
use crate::peer::PeerMesh;
use crate::process::{EnergyScope, ProcessDelta, ProcessSnap, live_clock_ratio};
use crate::qos::{PriorityClass, QosGuard};
use crate::sensors::{HostSensors, SensorSource, effective_memory_pool};
use crate::system::SystemSnap;
use crate::topology::cgroup_memory_limit;

const REF_TICK_SECS: f64 = 0.05;
const DEFAULT_BRAKING_HORIZON_NS: f64 = 1_000_000_000.0;
const DEFAULT_TDP_WATTS: f64 = 45.0;

type ReclaimHook = Arc<dyn Fn(usize) + Send + Sync>;
pub(crate) type TraceHook = Arc<dyn Fn(&DecisionTrace) + Send + Sync>;

pub(crate) struct IncidentDump {
    dir: PathBuf,
    tick: u64,
    binary: Vec<u8>,
    summary: String,
}

impl IncidentDump {
    pub(crate) fn write(self) {
        if std::fs::create_dir_all(&self.dir).is_err() {
            return;
        }
        let bin_path = self.dir.join(format!("incident-{}.trgl", self.tick));
        let json_path = self.dir.join(format!("incident-{}.json", self.tick));
        let _ = std::fs::write(bin_path, self.binary);
        let _ = std::fs::write(json_path, self.summary);
    }
}

/// Combined governor solver, cadence meter, host sensors, policy, and calibrated hardware profile.
#[derive(Clone)]
pub struct GovernedHost {
    /// Underlying economic/constraint solver.
    pub governor: Governor,
    /// Online execution cadence and dirty-backlog tracker.
    pub meter: Meter,
    /// OS/process sensor reader.
    pub sensors: HostSensors,
    /// Cached hardware topology and probe measurements.
    pub profile: &'static HardwareProfile,
    policy: Policy,
    last_decide: Option<Instant>,
    last_started: BTreeMap<String, Instant>,
    baseline_unit_ns: BTreeMap<(String, String), f64>,
    recent_unit_ns: BTreeMap<(String, String), f64>,
    default_unit_ns: BTreeMap<String, f64>,
    baseline_energy_uj: BTreeMap<String, f64>,
    baseline_tier_wall_ns: BTreeMap<String, f64>,
    baseline_tier_cpu: BTreeMap<String, f64>,
    usl_models: BTreeMap<(String, String), UslModel>,
    routers: BTreeMap<String, Router>,
    active_spans: usize,
    active_by_actuator: BTreeMap<String, usize>,
    span_seq: u64,
    control: Arc<ControlState>,
    reclaimables: Vec<Arc<dyn Reclaimable>>,
    sensor_sources: Vec<Arc<dyn SensorSource>>,
    on_reclaim: Option<ReclaimHook>,
    on_trace: Option<TraceHook>,
    last_mem_sample: Option<Instant>,
    recorder: Option<FlightRecorder>,
    incident_dir: Option<PathBuf>,
}

impl fmt::Debug for GovernedHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("GovernedHost")
            .field("governor", &self.governor)
            .field("meter", &self.meter)
            .field("sensors", &self.sensors)
            .field("profile", &self.profile)
            .field("policy", &self.policy)
            .field("routers", &self.routers)
            .field("active_spans", &self.active_spans)
            .field("reclaimables_count", &self.reclaimables.len())
            .finish()
    }
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct SpanTicket {
    pub(crate) interval_ns: Option<f64>,
    start_active: usize,
    start_seq: u64,
}

impl GovernedHost {
    /// Construct an empty host controller that auto-registers actuators and routers on first use.
    pub fn empty() -> Self {
        Self::new([])
    }

    /// Construct a host controller using [`HardwareProfile::fast`] with zero startup microbenchmarking.
    pub fn fast(actuators: impl IntoIterator<Item = Actuator>) -> Self {
        Self::with_profile(actuators, HardwareProfile::fast())
    }

    /// Construct a host controller using [`HardwareProfile::probe`].
    pub fn new(actuators: impl IntoIterator<Item = Actuator>) -> Self {
        Self::with_profile(actuators, HardwareProfile::probe())
    }

    /// Construct a host controller with an explicit hardware profile.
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
        )
    }

    pub(crate) fn from_parts(
        actuators: impl IntoIterator<Item = Actuator>,
        profile: &'static HardwareProfile,
        peer: Option<Arc<PeerMesh>>,
        flight_config: Option<FlightConfig>,
        incident_dir: Option<PathBuf>,
        policy: Policy,
    ) -> Self {
        Self {
            governor: Governor::new(actuators),
            meter: Meter::new(),
            sensors: HostSensors::new(),
            profile,
            policy,
            last_decide: None,
            last_started: BTreeMap::new(),
            baseline_unit_ns: BTreeMap::new(),
            recent_unit_ns: BTreeMap::new(),
            default_unit_ns: BTreeMap::new(),
            baseline_energy_uj: BTreeMap::new(),
            baseline_tier_wall_ns: BTreeMap::new(),
            baseline_tier_cpu: BTreeMap::new(),
            usl_models: BTreeMap::new(),
            routers: BTreeMap::new(),
            active_spans: 0,
            active_by_actuator: BTreeMap::new(),
            span_seq: 0,
            control: ControlState::with_peer(peer),
            reclaimables: Vec::new(),
            sensor_sources: Vec::new(),
            on_reclaim: None,
            on_trace: None,
            last_mem_sample: None,
            recorder: flight_config.map(FlightRecorder::new),
            incident_dir,
        }
    }

    /// Current operating [`Policy`] shaping budgets, urgency, and routing weights.
    pub fn policy(&self) -> Policy {
        self.policy
    }

    /// Update the active operating [`Policy`] at runtime.
    pub fn set_policy(&mut self, policy: Policy) {
        self.policy = policy;
    }

    /// Inspect the bounded delta-state [`FlightRecorder`] if enabled.
    pub fn flight_recorder(&self) -> Option<&FlightRecorder> {
        self.recorder.as_ref()
    }

    /// Export the surviving ring buffer as a replayable [`Log`].
    pub fn flight_recorder_log(&self) -> Log {
        self.recorder
            .as_ref()
            .map(FlightRecorder::to_log)
            .unwrap_or_default()
    }

    /// Export the surviving ring buffer in compact interned binary delta format.
    pub fn flight_recorder_binary(&self) -> Vec<u8> {
        self.recorder
            .as_ref()
            .map(FlightRecorder::encode_binary)
            .unwrap_or_default()
    }

    /// Export a JSON summary of ring-buffer tick count and captured incidents.
    pub fn flight_summary_json(&self) -> String {
        self.recorder
            .as_ref()
            .map(FlightRecorder::summary_json)
            .unwrap_or_else(|| String::from("{\"total_ticks\":0,\"frames\":0,\"incidents\":[]}"))
    }

    pub(crate) fn control_state(&self) -> Arc<ControlState> {
        Arc::clone(&self.control)
    }

    /// Obtain a lock-free [`YieldToken`] (~1ns atomic check) for cooperative background work.
    pub fn yield_token(&self) -> YieldToken {
        self.control.token()
    }

    /// Enter an interactive focus section that immediately signals all background [`YieldToken`]s.
    pub fn enter_focus(&self) -> FocusGuard {
        self.control.enter_focus()
    }

    /// Create an interruptible [`Pacer`] bound to this host's yield signal.
    pub fn pacer(&self) -> Pacer {
        Pacer::new(self.yield_token())
    }

    /// Preempt all currently issued background [`YieldToken`]s immediately.
    pub fn preempt_background(&self) {
        self.control.preempt_background();
    }

    /// Register a [`Reclaimable`] resident cache/pool for proactive memory-cliff trimming.
    pub fn register_reclaimable(&mut self, cache: Arc<dyn Reclaimable>) {
        if !self.reclaimables.iter().any(|c| c.id() == cache.id()) {
            self.reclaimables.push(cache);
            self.publish_memory_footprint();
        }
    }

    /// Register a custom [`SensorSource`] (e.g. GPU, network, DB pool) into the price loop.
    pub fn register_sensor_source(&mut self, source: Arc<dyn SensorSource>) {
        if !self
            .sensor_sources
            .iter()
            .any(|s| s.name() == source.name())
        {
            self.sensor_sources.push(source);
        }
    }

    /// Install an optional post-trim hook (e.g. `malloc_trim(0)` / `mi_collect(true)`) called after bytes are reclaimed.
    pub fn set_on_reclaim(&mut self, hook: Arc<dyn Fn(usize) + Send + Sync>) {
        self.on_reclaim = Some(hook);
    }

    /// Install a causal observability listener invoked after each governed dispatch.
    pub fn set_on_trace(&mut self, hook: Arc<dyn Fn(&DecisionTrace) + Send + Sync>) {
        self.on_trace = Some(hook);
    }

    pub(crate) fn snapshot_sensor_sources(&self) -> Vec<Arc<dyn SensorSource>> {
        self.sensor_sources.clone()
    }

    pub(crate) fn snapshot_reclaimables(&self) -> (Vec<Arc<dyn Reclaimable>>, Option<ReclaimHook>) {
        (self.reclaimables.clone(), self.on_reclaim.clone())
    }

    pub(crate) fn snapshot_trace_hook(&self) -> Option<TraceHook> {
        self.on_trace.clone()
    }

    pub(crate) fn publish_memory_footprint(&self) {
        let reclaimable: u64 = self
            .reclaimables
            .iter()
            .map(|c| c.resident_bytes() as u64)
            .sum();
        let mem_demand = self.sensors.last_rss_bytes().unwrap_or(reclaimable);
        self.control
            .update_advertised_memory(reclaimable, mem_demand);
    }

    pub(crate) fn evaluate_memory_budget(&mut self, sys: &SystemSnap, horizon_ns: f64) -> usize {
        self.record_memory_tick(sys);
        self.publish_memory_footprint();

        let cg_lim = sys
            .cgroup_mem_limit_bytes
            .map(|n| n as usize)
            .or_else(cgroup_memory_limit);
        let Some((avail_bytes, used_bytes)) = effective_memory_pool(
            sys,
            cg_lim,
            self.policy.budget.max_memory_bytes,
            self.sensors.last_rss_bytes(),
        ) else {
            return 0;
        };
        let eff_total = avail_bytes.saturating_add(used_bytes).max(1) as f64;
        let calm = trg::reserve_geometric(eff_total, self.profile.memory_quantum_bytes() as f64);
        let braking = if horizon_ns.is_finite() && horizon_ns > 0.0 {
            self.sensors
                .memory_trajectory()
                .braking_distance(horizon_ns)
        } else {
            0.0
        };
        let reserve = calm + braking;

        let critical = avail_bytes == 0 || (avail_bytes as f64) < reserve;
        self.control.set_memory_critical(critical);
        if !critical || self.reclaimables.is_empty() {
            return 0;
        }
        (reserve - avail_bytes as f64).max(0.0).round() as usize
    }

    pub(crate) fn record_reclaim_result(&mut self, freed: usize) -> Option<IncidentDump> {
        if freed == 0 {
            return None;
        }
        self.publish_memory_footprint();
        let tick = self.recorder.as_mut().map(|rec| {
            rec.record_memory_reclaim(freed);
            rec.total_ticks()
        })?;
        self.prepare_incident_dump(tick)
    }

    /// Sample live memory trajectory and trim registered [`Reclaimable`] caches if headroom falls below reserve.
    pub fn enforce_memory_budget(&mut self, horizon_ns: f64) -> usize {
        let sys = self.sensors.capture_system();
        let deficit = self.evaluate_memory_budget(&sys, horizon_ns);
        if deficit == 0 {
            return 0;
        }
        let (reclaimables, hook) = self.snapshot_reclaimables();
        let freed = trim_reclaimables_by_deficit(&reclaimables, deficit, hook.as_deref());
        if let Some(dump) = self.record_reclaim_result(freed) {
            dump.write();
        }
        freed
    }

    /// Trim registered [`Reclaimable`] caches so combined residency fits within `max_total_bytes`.
    pub fn enforce_memory_limit(&self, max_total_bytes: usize) -> usize {
        let freed = trim_reclaimables_to_limit(
            &self.reclaimables,
            max_total_bytes,
            self.on_reclaim.as_deref(),
        );
        if freed > 0 {
            self.publish_memory_footprint();
        }
        freed
    }

    /// Register a multi-path `Router` under `name`.
    pub fn register_router(&mut self, name: impl Into<String>, router: Router) {
        self.routers.insert(name.into(), router);
    }

    /// Inspect a registered `Router` by `name`.
    pub fn router(&self, name: &str) -> Option<&Router> {
        self.routers.get(name)
    }

    /// Inspect the learned online [`UslModel`] for `(actuator, op)` if present.
    pub fn usl_model(&self, actuator: &str, op: &str) -> Option<&UslModel> {
        self.usl_models.get(&(actuator.to_owned(), op.to_owned()))
    }

    /// Choose the lowest-resistance path variant in `router` for `decision` and `claim`.
    pub fn choose_variant(
        &mut self,
        router: &str,
        decision: &Decision,
        claim: &Claim,
    ) -> Option<RouteChoice> {
        let observations = self.observe();
        let choice = self.routers.get_mut(router)?.choose_with_policy(
            decision,
            &observations,
            claim,
            &self.policy,
            None,
        )?;
        if choice.switched
            && let Some(ref mut rec) = self.recorder
        {
            rec.record_route_switch(router, &choice.chosen);
        }
        Some(choice)
    }

    /// Seed or override the default reference ns-per-unit for an actuator across ops.
    pub fn set_baseline_unit_ns(&mut self, actuator: impl Into<String>, unit_ns: f64) {
        if unit_ns.is_finite() && unit_ns > 0.0 {
            self.default_unit_ns.insert(actuator.into(), unit_ns);
        }
    }

    /// Seed or override the reference ns-per-unit for one `(actuator, op)` pair.
    pub fn set_op_baseline_unit_ns(
        &mut self,
        actuator: impl Into<String>,
        op: impl Into<String>,
        unit_ns: f64,
    ) {
        if unit_ns.is_finite() && unit_ns > 0.0 {
            self.baseline_unit_ns
                .insert((actuator.into(), op.into()), unit_ns);
        }
    }

    /// Sample live OS observations for `cpu`, `memory`, `io`, `power`, and registered custom sensors.
    pub fn observe(&self) -> Vec<Observation> {
        let sys = self.sensors.capture_system();
        let mut extra = Vec::new();
        for src in &self.sensor_sources {
            extra.extend(src.sample());
        }
        self.observe_from(&sys, extra)
    }

    pub(crate) fn observe_from(
        &self,
        sys: &SystemSnap,
        extra: Vec<Observation>,
    ) -> Vec<Observation> {
        let mut obs = self.sensors.observations_with_budget(
            self.profile,
            sys,
            DEFAULT_BRAKING_HORIZON_NS,
            Some(&self.policy.budget),
        );
        obs.extend(extra);
        obs
    }

    pub(crate) fn observe_and_track(
        &mut self,
        sys: &SystemSnap,
        extra: Vec<Observation>,
    ) -> Vec<Observation> {
        self.record_memory_tick(sys);
        self.observe_from(sys, extra)
    }

    /// Sample live sensors and decide actuator efforts for `claims` and `caps`.
    pub fn decide(&mut self, claims: &[Claim], caps: &[Cap]) -> Decision {
        self.decide_focus(claims, caps, None)
    }

    /// [`GovernedHost::decide`] with optional human focus lateness.
    pub fn decide_focus(
        &mut self,
        claims: &[Claim],
        caps: &[Cap],
        focus: Option<&Focus>,
    ) -> Decision {
        let sys = self.sensors.capture_system();
        let mut extra = Vec::new();
        for src in &self.sensor_sources {
            extra.extend(src.sample());
        }
        let observations = self.observe_and_track(&sys, extra);
        let (decision, dump) = self.decide_with_observations(&observations, claims, caps, focus);
        if let Some(d) = dump {
            d.write();
        }
        decision
    }

    pub(crate) fn decide_with_observations(
        &mut self,
        observations: &[Observation],
        claims: &[Claim],
        caps: &[Cap],
        focus: Option<&Focus>,
    ) -> (Decision, Option<IncidentDump>) {
        let now = Instant::now();
        let dt_secs = self.last_decide.replace(now).map_or(REF_TICK_SECS, |prev| {
            now.saturating_duration_since(prev)
                .as_secs_f64()
                .clamp(1e-3, 10.0)
        });
        let decision =
            self.governor
                .decide_dt(dt_secs, REF_TICK_SECS, observations, claims, caps, focus);
        let incident_tick = self
            .recorder
            .as_mut()
            .and_then(|rec| rec.record_decide(observations, claims, caps, focus, &decision))
            .map(|inc| inc.tick);
        let dump = incident_tick.and_then(|tick| self.prepare_incident_dump(tick));
        (decision, dump)
    }

    fn record_memory_tick(&mut self, sys: &SystemSnap) {
        let now = Instant::now();
        let dt_ns = self
            .last_mem_sample
            .replace(now)
            .map(|prev| now.saturating_duration_since(prev).as_nanos() as f64);
        self.sensors.record_memory_sample(sys, dt_ns);
    }

    fn prepare_incident_dump(&self, tick: u64) -> Option<IncidentDump> {
        let (Some(dir), Some(rec)) = (&self.incident_dir, &self.recorder) else {
            return None;
        };
        Some(IncidentDump {
            dir: dir.clone(),
            tick,
            binary: rec.encode_binary(),
            summary: rec.summary_json(),
        })
    }

    /// Decay accumulated belief inertia across solver, meter, routers, and USL models using wall-clock half-life.
    pub fn decay_elapsed(&mut self, dt_secs: f64, half_life_secs: f64) {
        if let Some(retention) = trg::retention_for_elapsed(dt_secs, half_life_secs) {
            self.decay(retention);
        }
    }

    /// Decay accumulated belief inertia across solver, cadence meter, routers, and USL models.
    pub fn decay(&mut self, retention: f64) {
        self.governor.decay(retention);
        self.meter.decay(retention);
        for router in self.routers.values_mut() {
            router.decay(retention);
        }
        for model in self.usl_models.values_mut() {
            model.decay(retention);
        }
    }

    /// Record a claim settlement on both the solver and flight recorder.
    pub fn settle(&mut self, claim_id: impl Into<String>, realized: f64) {
        let id = claim_id.into();
        self.governor.settle(id.clone(), realized);
        if let Some(ref mut rec) = self.recorder {
            rec.record_settle(id, realized, None);
        }
    }

    /// Settle a named cache claim using observed hit/miss `stats` and `cold_op`/`warm_op`/`build_op` cadences.
    pub fn settle_cache(
        &mut self,
        claim_id: &str,
        stats: &CacheStats,
        cold_op: &str,
        warm_op: &str,
        build_op: &str,
    ) -> Option<f64> {
        let realized = self
            .meter
            .realized_cache_saving(stats, cold_op, warm_op, build_op)?;
        self.settle(claim_id, realized);
        Some(realized)
    }

    /// Export hardware profile, learned I/O bandwidth, op/energy baselines, USL models, and routers.
    pub fn export_calibration(&self) -> String {
        let hw = if std::ptr::eq(self.profile, HardwareProfile::fast()) {
            HardwareProfile::current()
        } else {
            self.profile
        };
        let mut out = format!("{}\n", hw.to_snapshot());
        if let Some(bw) = self.sensors.learned_io_bytes_per_ns() {
            out.push_str(&format!("io_bytes_per_ns {bw}\n"));
        }
        for (act, ns) in &self.default_unit_ns {
            out.push_str(&format!("default_unit_ns {} {ns}\n", encode_cal_token(act)));
        }
        for ((act, op), ns) in &self.baseline_unit_ns {
            out.push_str(&format!(
                "unit_ns {} {} {ns}\n",
                encode_cal_token(act),
                encode_cal_token(op)
            ));
        }
        for (op, uj) in &self.baseline_energy_uj {
            out.push_str(&format!("energy_uj {} {uj}\n", encode_cal_token(op)));
        }
        for (op, ns) in &self.baseline_tier_wall_ns {
            out.push_str(&format!("tier_wall_ns {} {ns}\n", encode_cal_token(op)));
        }
        for (op, cpu) in &self.baseline_tier_cpu {
            out.push_str(&format!("tier_cpu {} {cpu}\n", encode_cal_token(op)));
        }
        for ((act, op), model) in &self.usl_models {
            out.push_str(&format!(
                "usl {} {} {} {}\n",
                encode_cal_token(act),
                encode_cal_token(op),
                model.alpha(),
                model.beta()
            ));
        }
        for (r_name, router) in &self.routers {
            for v in router.variants() {
                let Some(wall) = v.wall_center() else {
                    continue;
                };
                out.push_str(&format!(
                    "variant {} {} {} {wall}",
                    encode_cal_token(r_name),
                    encode_cal_token(&v.id),
                    v.switch_cost
                ));
                for (res, load) in v.load_centers() {
                    out.push_str(&format!(" {}={load}", encode_cal_token(res)));
                }
                out.push('\n');
            }
        }
        out
    }

    /// Import learned I/O bandwidth, op/energy baselines, USL models, and router models from snapshot text.
    pub fn import_calibration(&mut self, snapshot: &str) {
        for line in snapshot.lines() {
            let parts: Vec<&str> = line.split_whitespace().collect();
            match parts.as_slice() {
                ["io_bytes_per_ns", bw] => {
                    if let Ok(v) = bw.parse::<f64>() {
                        self.sensors.set_learned_io_bytes_per_ns(v);
                    }
                }
                ["default_unit_ns", act, ns] => {
                    if let Ok(v) = ns.parse::<f64>() {
                        self.set_baseline_unit_ns(decode_cal_token(act), v);
                    }
                }
                ["unit_ns", act, op, ns] => {
                    if let Ok(v) = ns.parse::<f64>() {
                        self.set_op_baseline_unit_ns(
                            decode_cal_token(act),
                            decode_cal_token(op),
                            v,
                        );
                    }
                }
                ["energy_uj", op, uj] => {
                    if let Ok(v) = uj.parse::<f64>()
                        && v.is_finite()
                        && v > 0.0
                    {
                        self.baseline_energy_uj.insert(decode_cal_token(op), v);
                    }
                }
                ["tier_wall_ns", op, ns] => {
                    if let Ok(v) = ns.parse::<f64>()
                        && v.is_finite()
                        && v > 0.0
                    {
                        self.baseline_tier_wall_ns.insert(decode_cal_token(op), v);
                    }
                }
                ["tier_cpu", op, cpu] => {
                    if let Ok(v) = cpu.parse::<f64>()
                        && v.is_finite()
                        && v > 0.0
                    {
                        self.baseline_tier_cpu.insert(decode_cal_token(op), v);
                    }
                }
                ["usl", act, op, alpha, beta] => {
                    if let (Ok(a), Ok(b)) = (alpha.parse::<f64>(), beta.parse::<f64>()) {
                        self.usl_models.insert(
                            (decode_cal_token(act), decode_cal_token(op)),
                            UslModel::new(a, b),
                        );
                    }
                }
                ["variant", r_name, v_id, sw, wall, rest @ ..] => {
                    let (Ok(sw_v), Ok(wall_v)) = (sw.parse::<f64>(), wall.parse::<f64>()) else {
                        continue;
                    };
                    let r_dec = decode_cal_token(r_name);
                    let v_dec = decode_cal_token(v_id);
                    let router = self.routers.entry(r_dec).or_default();
                    router.ensure_variant(Variant::new(v_dec.clone()).switch_cost(sw_v));
                    let mut owned_loads: Vec<(String, f64)> = Vec::new();
                    for tok in rest {
                        if let Some((res, val_s)) = tok.split_once('=')
                            && let Ok(val) = val_s.parse::<f64>()
                        {
                            owned_loads.push((decode_cal_token(res), val));
                        }
                    }
                    let loads: Vec<(&str, f64)> =
                        owned_loads.iter().map(|(k, v)| (k.as_str(), *v)).collect();
                    router.observe(&v_dec, wall_v, &loads);
                }
                _ => {}
            }
        }
    }

    /// Dynamically choose an OS [`PriorityClass`] for `op` using IIA-invariant log-space policy routing.
    pub fn choose_qos(
        &mut self,
        op: &str,
        is_interactive: bool,
        decision: &Decision,
        observations: &[Observation],
        claim: &Claim,
    ) -> PriorityClass {
        let router_id = qos_router_name(op);
        let has_e_cores = self.profile.efficiency_cores > 0;
        let e_speed = self.profile.effective_e_speed();
        let static_share = self.static_power_share();
        let router = self
            .routers
            .entry(router_id)
            .or_insert_with(|| seed_qos_router(is_interactive, has_e_cores, e_speed, static_share));

        let mut qos_policy = self.policy;
        if is_interactive && qos_policy.preset == PolicyPreset::Balanced {
            qos_policy = qos_policy.urgency_weight(qos_policy.urgency_weight.max(1.0));
        }

        let chosen = router
            .choose_with_policy(decision, observations, claim, &qos_policy, None)
            .and_then(|c| PriorityClass::parse(&c.chosen))
            .unwrap_or(if is_interactive {
                PriorityClass::Interactive
            } else {
                PriorityClass::Efficient
            });
        // Never demote interactive threads onto EcoQoS E-cores under an Interactive policy.
        if is_interactive
            && self.policy.preset == PolicyPreset::Interactive
            && matches!(chosen, PriorityClass::Efficient | PriorityClass::Idle)
        {
            PriorityClass::Interactive
        } else {
            chosen
        }
    }

    /// Dynamically choose `"p_cores"` vs `"all_cores"` for an elastic parallel op from measured latency, cycles, and SLO.
    pub fn choose_tier(
        &mut self,
        op: &str,
        units: usize,
        slo_ns: Option<f64>,
        decision: &Decision,
        observations: &[Observation],
    ) -> (String, bool) {
        let router_id = tier_router_name(op);
        let static_share = self.static_power_share();
        let profile = self.profile;
        self.routers
            .entry(router_id.clone())
            .or_insert_with(|| seed_tier_router(profile, static_share));

        // Compute SLO miss against p_cores' own observed wall time to prevent mixed-meter oscillation.
        let p_cores_miss = slo_ns
            .filter(|&b| b.is_finite() && b > 0.0)
            .and_then(|budget_ns| {
                let base_unit_wall = self.baseline_tier_wall_ns.get(&router_id).copied()?;
                let p_rel = self
                    .routers
                    .get(&router_id)?
                    .variant(TIER_P_CORES)?
                    .wall_center()?;
                let est_p_wall_ns = p_rel * base_unit_wall * (units.max(1) as f64);
                Some(((est_p_wall_ns - budget_ns) / budget_ns).max(0.0))
            });

        let base_urg = match self.policy.preset {
            PolicyPreset::Interactive => 0.50,
            PolicyPreset::Balanced => 0.35,
            PolicyPreset::Batch => 0.60,
            PolicyPreset::Efficiency => 0.15,
            PolicyPreset::Background => 0.10,
        };
        let tier_urg = match p_cores_miss {
            Some(miss) if miss > 0.0 => {
                let scale = match self.policy.preset {
                    PolicyPreset::Efficiency | PolicyPreset::Background => {
                        self.policy.urgency_weight * 0.4
                    }
                    _ => self.policy.urgency_weight,
                };
                base_urg + scale * (0.5 + 2.0 * miss)
            }
            _ => base_urg,
        };

        let mut tier_decision = decision.clone();
        tier_decision.focus_debt = None;
        ensure_price_floor(&mut tier_decision, Resource::CPU, 0.85);
        ensure_price_floor(&mut tier_decision, Resource::POWER, 0.25);

        let tier_policy = self.policy.urgency_weight(1.0);
        let tier_claim = Claim::named(router_id.clone()).deadline(Quantity::derived(tier_urg));

        let choice = self.routers.get_mut(&router_id).and_then(|r| {
            r.choose_with_policy(
                &tier_decision,
                observations,
                &tier_claim,
                &tier_policy,
                None,
            )
        });
        if let Some(ref c) = choice
            && c.switched
            && let Some(ref mut rec) = self.recorder
        {
            rec.record_route_switch(&router_id, &c.chosen);
        }
        match choice {
            Some(c) => (c.chosen, c.switched),
            None => (TIER_P_CORES.to_owned(), false),
        }
    }

    /// Start an instrumented work span for `actuator` executing `op` on `threads`.
    pub fn begin_work(
        &mut self,
        actuator: impl Into<String>,
        op: impl Into<String>,
        threads: usize,
    ) -> WorkSpan<'_> {
        self.begin_work_scoped(actuator.into(), None, op.into(), threads, None, None)
    }

    fn begin_work_scoped(
        &mut self,
        actuator: String,
        router: Option<String>,
        op: String,
        threads: usize,
        qos_feedback: Option<(String, PriorityClass)>,
        tier_feedback: Option<(String, String)>,
    ) -> WorkSpan<'_> {
        let snap = self.sensors.capture_process();
        let ticket = self.begin_span(&actuator, &op, snap.wall);
        let threads = threads.max(1);
        self.control.add_thread_demand(threads);
        WorkSpan {
            host: self,
            actuator,
            router,
            op,
            threads,
            qos_feedback,
            tier_feedback,
            ticket,
            start: snap,
            finished: false,
            last_sys_check: Cell::new(None),
        }
    }

    /// Execute a single-path `task`, deciding threads + OS QoS dynamically, timing the span, and folding telemetry.
    pub fn run<R>(&mut self, task: Task, f: impl FnOnce(&RunContext) -> R) -> R {
        let _focus = task.is_interactive.then(|| self.enter_focus());
        let sys = self.sensors.capture_system();
        let mut extra = Vec::new();
        for src in &self.sensor_sources {
            extra.extend(src.sample());
        }
        let (ctx, dump, trace) = self.prepare_run_from(&task, &sys, extra);
        if let Some(d) = dump {
            d.write();
        }
        if let Some(ref hook) = self.on_trace {
            hook(&trace);
        }
        let qos_fb = task
            .qos
            .is_none()
            .then(|| (qos_router_name(&task.op), ctx.qos));
        let tier_fb = (task.work_class == WorkClass::Elastic
            && matches!(ctx.variant.as_str(), TIER_P_CORES | TIER_ALL_CORES))
        .then(|| (tier_router_name(&task.op), ctx.variant.clone()));
        let _qos = QosGuard::enter(ctx.qos);
        let span = self.begin_work_scoped(
            task.actuator.clone(),
            None,
            task.op.clone(),
            ctx.threads,
            qos_fb,
            tier_fb,
        );
        let out = f(&ctx);
        span.finish(task.units.max(1));
        out
    }

    /// Execute the lowest-resistance path in `paths`, learning speed, QoS, and resource efficiency online.
    pub fn run_paths<R>(&mut self, task: Task, paths: &mut [PathEntry<'_, R>]) -> R {
        assert!(!paths.is_empty(), "run_paths requires at least one path");
        let _focus = task.is_interactive.then(|| self.enter_focus());
        let names: Vec<&str> = paths.iter().map(|(n, _)| *n).collect();
        let sys = self.sensors.capture_system();
        let mut extra = Vec::new();
        for src in &self.sensor_sources {
            extra.extend(src.sample());
        }
        let (ctx, idx, dump, trace) = self.prepare_run_paths_from(&task, &names, &sys, extra);
        if let Some(d) = dump {
            d.write();
        }
        if let Some(ref hook) = self.on_trace {
            hook(&trace);
        }
        let qos_fb = task
            .qos
            .is_none()
            .then(|| (qos_router_name(&task.op), ctx.qos));
        let _qos = QosGuard::enter(ctx.qos);
        let span = self.begin_work_scoped(
            task.actuator.clone(),
            Some(task.op.clone()),
            ctx.variant.clone(),
            ctx.threads,
            qos_fb,
            None,
        );
        let out = (paths[idx].1)(&ctx);
        span.finish(task.units.max(1));
        out
    }

    pub(crate) fn begin_span(&mut self, actuator: &str, op: &str, wall: Instant) -> SpanTicket {
        let interval_ns = self
            .last_started
            .insert(op.to_owned(), wall)
            .map(|prev| wall.saturating_duration_since(prev).as_nanos() as f64);
        self.active_spans = self.active_spans.saturating_add(1);
        *self
            .active_by_actuator
            .entry(actuator.to_owned())
            .or_insert(0) += 1;
        self.span_seq = self.span_seq.wrapping_add(1);
        SpanTicket {
            interval_ns,
            start_active: self.active_spans,
            start_seq: self.span_seq,
        }
    }

    pub(crate) fn cancel_span(&mut self, actuator: &str) {
        self.active_spans = self.active_spans.saturating_sub(1);
        if let Some(cnt) = self.active_by_actuator.get_mut(actuator) {
            *cnt = cnt.saturating_sub(1);
        }
    }

    pub(crate) fn end_span_isolated(&mut self, actuator: &str, ticket: SpanTicket) -> bool {
        self.active_spans = self.active_spans.saturating_sub(1);
        if let Some(cnt) = self.active_by_actuator.get_mut(actuator) {
            *cnt = cnt.saturating_sub(1);
        }
        ticket.start_active == 1 && self.span_seq == ticket.start_seq
    }

    fn focus_for_task(&self, task: &Task) -> Option<Focus> {
        if task.is_interactive {
            Some(Focus::on(&task.actuator, Quantity::derived(100.0)))
        } else if self.control.token().should_yield() {
            Some(Focus::outside(Quantity::derived(100.0)))
        } else {
            None
        }
    }

    fn idle_actuator_caps(&self, target_actuator: &str) -> Vec<Cap> {
        self.governor
            .actuators()
            .iter()
            .filter(|a| {
                a.id != target_actuator
                    && self.active_by_actuator.get(&a.id).copied().unwrap_or(0) == 0
            })
            .map(|a| Cap::new("idle", a.id.clone(), 0.0))
            .collect()
    }

    pub(crate) fn prepare_run_from(
        &mut self,
        task: &Task,
        sys: &SystemSnap,
        extra: Vec<Observation>,
    ) -> (RunContext, Option<IncidentDump>, DecisionTrace) {
        self.ensure_default_actuator(&task.actuator);
        let claim = self.effective_claim(task);
        let mut observations = self.observe_and_track(sys, extra);
        let class_cap = self.profile.thread_cap_for(task.work_class) as f64;
        for obs in &mut observations {
            if obs.resource == Resource::CPU {
                obs.capacity = Some(obs.capacity.map_or(class_cap, |c| c.max(class_cap)));
            }
        }
        let idle_caps = self.idle_actuator_caps(&task.actuator);
        let saved_idle: Vec<(String, Option<f64>)> = idle_caps
            .iter()
            .map(|c| {
                (
                    c.actuator.clone(),
                    self.governor.remembered_effort(&c.actuator),
                )
            })
            .collect();
        let focus = self.focus_for_task(task);
        let (decision, dump) = self.decide_with_observations(
            &observations,
            std::slice::from_ref(&claim),
            &idle_caps,
            focus.as_ref(),
        );
        for (id, prev) in saved_idle {
            self.governor.restore_effort(&id, prev);
        }
        let qos = task.qos.unwrap_or_else(|| {
            self.choose_qos(
                &task.op,
                task.is_interactive,
                &decision,
                &observations,
                &claim,
            )
        });
        let (mut variant, switched, tier_cap) = if task.work_class == WorkClass::Elastic
            && self.profile.logical_cores > self.profile.performance_cores
        {
            let slo_ns = task
                .slo
                .map(|d| d.as_nanos() as f64)
                .or_else(|| self.policy.budget.latency_slo_ns());
            let (tier_id, tier_switched) =
                self.choose_tier(&task.op, task.units, slo_ns, &decision, &observations);
            let cap = if tier_id == TIER_ALL_CORES {
                self.profile.logical_cores.max(1)
            } else {
                self.profile.performance_cores.max(1)
            };
            (tier_id, tier_switched, cap)
        } else {
            (
                task.op.clone(),
                false,
                self.profile.thread_cap_for(task.work_class),
            )
        };
        let (effort, mut threads, thread_cap) =
            self.resolve_effort_and_threads_with_cap(&decision, task, &task.op, tier_cap);
        if variant == TIER_ALL_CORES {
            let np = self.profile.performance_cores.max(1);
            if self.profile.efficiency_cores > 0 {
                let min_useful = np.saturating_add(self.profile.barrier_e_core_breakeven());
                if threads > np && threads < tier_cap && threads < min_useful {
                    threads = np;
                }
            }
            if threads <= np {
                variant = TIER_P_CORES.to_owned();
            }
        }
        let reasons = decision.reasons(&task.actuator);
        let trace = DecisionTrace {
            actuator: task.actuator.clone(),
            op: task.op.clone(),
            variant: variant.clone(),
            effort,
            threads,
            thread_cap,
            qos,
            switched,
            reasons: reasons.clone(),
        };
        let ctx = RunContext {
            variant,
            effort,
            threads,
            units: task.units,
            switched,
            qos,
            reasons,
            decision,
        };
        (ctx, dump, trace)
    }

    pub(crate) fn prepare_run_paths_from(
        &mut self,
        task: &Task,
        names: &[&str],
        sys: &SystemSnap,
        extra: Vec<Observation>,
    ) -> (RunContext, usize, Option<IncidentDump>, DecisionTrace) {
        self.ensure_default_actuator(&task.actuator);
        let router = self.routers.entry(task.op.clone()).or_default();
        for name in names {
            router.ensure_variant(Variant::new(*name).switch_cost(task.switch_cost));
        }
        let claim = self.effective_claim(task);
        let mut observations = self.observe_and_track(sys, extra);
        let class_cap = self.profile.thread_cap_for(task.work_class) as f64;
        for obs in &mut observations {
            if obs.resource == Resource::CPU {
                obs.capacity = Some(obs.capacity.map_or(class_cap, |c| c.max(class_cap)));
            }
        }
        let idle_caps = self.idle_actuator_caps(&task.actuator);
        let saved_idle: Vec<(String, Option<f64>)> = idle_caps
            .iter()
            .map(|c| {
                (
                    c.actuator.clone(),
                    self.governor.remembered_effort(&c.actuator),
                )
            })
            .collect();
        let focus = self.focus_for_task(task);
        let (decision, dump) = self.decide_with_observations(
            &observations,
            std::slice::from_ref(&claim),
            &idle_caps,
            focus.as_ref(),
        );
        for (id, prev) in saved_idle {
            self.governor.restore_effort(&id, prev);
        }
        let policy = self.policy;
        let choice = self.routers.get_mut(&task.op).and_then(|r| {
            r.choose_with_policy(
                &decision,
                &observations,
                &claim,
                &policy,
                Some(task.units.max(1) as f64),
            )
        });
        if let Some(ref c) = choice
            && c.switched
            && let Some(ref mut rec) = self.recorder
        {
            rec.record_route_switch(&task.op, &c.chosen);
        }
        let (chosen_id, switched) = match choice {
            Some(c) => (c.chosen, c.switched),
            None => (names[0].to_owned(), false),
        };
        let qos = task.qos.unwrap_or_else(|| {
            self.choose_qos(
                &task.op,
                task.is_interactive,
                &decision,
                &observations,
                &claim,
            )
        });
        let (effort, threads, thread_cap) =
            self.resolve_effort_and_threads(&decision, task, &chosen_id);
        let idx = names.iter().position(|n| *n == chosen_id).unwrap_or(0);
        let reasons = decision.reasons(&task.actuator);
        let trace = DecisionTrace {
            actuator: task.actuator.clone(),
            op: task.op.clone(),
            variant: chosen_id.clone(),
            effort,
            threads,
            thread_cap,
            qos,
            switched,
            reasons: reasons.clone(),
        };
        let ctx = RunContext {
            variant: chosen_id,
            effort,
            threads,
            units: task.units,
            switched,
            qos,
            reasons,
            decision,
        };
        (ctx, idx, dump, trace)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn finish_delta(
        &mut self,
        actuator: &str,
        router_name: Option<&str>,
        qos_feedback: Option<(&str, PriorityClass)>,
        tier_feedback: Option<(&str, &str)>,
        op: &str,
        threads: usize,
        interval_ns: Option<f64>,
        delta: &ProcessDelta,
        completed_units: usize,
        isolated: bool,
    ) {
        self.meter.observe_run(op, delta.wall_ns, interval_ns);
        if let Some(b) = self.meter.get(op).and_then(|c| c.burstiness().get()) {
            self.sensors.fold_cpu_burstiness(b.max(0.5));
        }
        self.sensors.record_delta_scoped(threads, delta, isolated);

        let mut op_base_unit_ns: Option<f64> = None;
        if completed_units > 0 && delta.wall_ns.is_finite() && delta.wall_ns > 0.0 {
            let stall = self.sensors.cpu_stall().unwrap_or(0.0).max(0.0);
            let serial_work_ns =
                serial_work_ns(threads, delta, stall, isolated, self.profile.clock_hz);
            let clock_scale = live_clock_ratio(self.profile.clock_hz).unwrap_or(1.0);
            let ns_per_unit = (serial_work_ns * clock_scale) / (completed_units as f64);
            let key = (actuator.to_owned(), op.to_owned());
            let base = self
                .baseline_unit_ns
                .get(&key)
                .copied()
                .or_else(|| self.default_unit_ns.get(actuator).copied());
            let unit_cost = match base {
                Some(b) if b.is_finite() && b > 0.0 => {
                    op_base_unit_ns = Some(b);
                    let cost = (ns_per_unit - b) / b;
                    if ns_per_unit < b && self.baseline_unit_ns.contains_key(&key) {
                        self.baseline_unit_ns
                            .insert(key.clone(), b * 0.8 + ns_per_unit * 0.2);
                    }
                    cost
                }
                _ => {
                    op_base_unit_ns = Some(ns_per_unit);
                    self.baseline_unit_ns.insert(key.clone(), ns_per_unit);
                    0.0
                }
            };
            self.recent_unit_ns
                .entry(key.clone())
                .and_modify(|cur| *cur = *cur * 0.7 + ns_per_unit * 0.3)
                .or_insert(ns_per_unit);
            self.governor.report(Outcome::measured(actuator, unit_cost));
            if let Some(ref mut rec) = self.recorder {
                rec.record_report(actuator, unit_cost, None);
            }

            // Skip parallel USL updates under heavy external stall so contention does not
            // masquerade as intrinsic algorithmic coherency (beta).
            let throughput = (completed_units as f64) / (delta.wall_ns * 1e-9);
            if (threads <= 1 || (isolated && stall < 0.5))
                && throughput.is_finite()
                && throughput > 0.0
            {
                self.usl_models
                    .entry(key)
                    .or_default()
                    .observe(threads.max(1), throughput);
            }
        }

        let exact_thread_mem = (threads <= 1)
            .then_some(delta.thread_alloc_delta_bytes)
            .flatten();
        let proc_mem_delta = match (delta.rss_delta_bytes, delta.commit_delta_bytes) {
            (Some(r), Some(c)) => Some(if c.unsigned_abs() > r.unsigned_abs() {
                c
            } else {
                r
            }),
            (Some(r), None) => Some(r),
            (None, Some(c)) => Some(c),
            (None, None) => None,
        };
        let mem_delta = exact_thread_mem.or_else(|| isolated.then_some(proc_mem_delta).flatten());
        let io_total = match (delta.io_read_bytes, delta.io_write_bytes) {
            (Some(r), Some(w)) => Some(r.saturating_add(w)),
            (Some(r), None) => Some(r),
            (None, Some(w)) => Some(w),
            (None, None) => None,
        };

        if let Some(mem_b) = mem_delta {
            let clean = mem_b.max(0) as f64;
            self.governor.measure(actuator, Resource::MEMORY, clean);
            if let Some(ref mut rec) = self.recorder {
                rec.record_measure(actuator, Resource::MEMORY, clean, None);
            }
        }
        if isolated
            && let Some(io_b) = io_total
            && delta.wall_ns.is_finite()
            && delta.wall_ns > 0.0
        {
            let io_bps = io_b as f64 / (delta.wall_ns * 1e-9).max(1e-6);
            self.governor.measure(actuator, Resource::IO, io_bps);
            if let Some(ref mut rec) = self.recorder {
                rec.record_measure(actuator, Resource::IO, io_bps, None);
            }
        }

        let energy_total_uj = self.effective_energy_uj(delta, isolated);
        if isolated
            && let Some(e_uj) = energy_total_uj
            && delta.wall_ns.is_finite()
            && delta.wall_ns > 0.0
        {
            let watts = (e_uj * 1e-6) / (delta.wall_ns * 1e-9).max(1e-6);
            self.governor.measure(actuator, Resource::POWER, watts);
            if let Some(ref mut rec) = self.recorder {
                rec.record_measure(actuator, Resource::POWER, watts, None);
            }
        }

        if completed_units > 0 && delta.wall_ns.is_finite() && delta.wall_ns > 0.0 {
            let u = completed_units as f64;
            let cpu_sample = if isolated {
                delta.cpu_ns.or(delta.thread_cpu_ns)
            } else if threads <= 1 {
                delta.thread_cpu_ns
            } else {
                None
            };
            let mut total_loads: Vec<(&str, f64)> = Vec::with_capacity(4);
            if let Some(cpu) = cpu_sample {
                total_loads.push((Resource::CPU, cpu as f64));
            }
            if let Some(mem_b) = mem_delta.filter(|&m| m > 0) {
                total_loads.push((Resource::MEMORY, mem_b as f64));
            }
            if isolated {
                if let Some(io_b) = io_total {
                    total_loads.push((Resource::IO, io_b as f64));
                }
                if let Some(e_uj) = energy_total_uj {
                    total_loads.push((Resource::POWER, e_uj));
                }
            }
            let fault_penalty = page_fault_penalty(delta, completed_units, isolated);
            if let Some(r_name) = router_name {
                if let Some(router) = self.routers.get_mut(r_name) {
                    router.observe_for_size(op, u, delta.wall_ns, &total_loads, fault_penalty);
                }
            } else {
                for (name, router) in &mut self.routers {
                    if !name.starts_with("__qos::") && !name.starts_with("__tier::") {
                        router.observe_for_size(op, u, delta.wall_ns, &total_loads, fault_penalty);
                    }
                }
            }
            if let Some((qos_router, qos_class)) = qos_feedback {
                // Normalize wall, CPU, and energy to dimensionless ratios matching QoS seed scale (~1.0).
                let wall_u = delta.wall_ns / u;
                let base_ns = op_base_unit_ns.unwrap_or(wall_u).max(1.0);
                let wall_rel = (wall_u / base_ns).clamp(0.05, 100.0);
                let mut qos_loads: Vec<(&str, f64)> = Vec::with_capacity(2);
                if let Some(cpu) = cpu_sample {
                    qos_loads.push((
                        Resource::CPU,
                        ((cpu as f64 / u) / base_ns).clamp(0.05, 100.0),
                    ));
                }
                if let Some(e_uj) = energy_total_uj {
                    let e_u = e_uj / u;
                    let base_e = *self
                        .baseline_energy_uj
                        .entry(qos_router.to_owned())
                        .or_insert_with(|| e_u.max(1e-6));
                    if base_e > 0.0 {
                        qos_loads.push((Resource::POWER, (e_u / base_e).clamp(0.05, 100.0)));
                    }
                }
                if let Some(router) = self.routers.get_mut(qos_router) {
                    router.observe_with_faults(
                        qos_class.as_str(),
                        wall_rel,
                        &qos_loads,
                        fault_penalty,
                    );
                }
            }
            if let Some((tier_router, tier_variant)) = tier_feedback
                && (tier_variant != TIER_P_CORES
                    || threads >= self.profile.performance_cores.max(1).div_ceil(2))
            {
                let wall_u = delta.wall_ns / u;
                let (all_unobserved, p_mass) =
                    self.routers.get(tier_router).map_or((true, 0.0), |r| {
                        let all_unobs = r
                            .variant(TIER_ALL_CORES)
                            .is_none_or(|v| v.wall_mass() <= 0.30);
                        let pm = r.variant(TIER_P_CORES).map_or(0.0, |v| v.wall_mass());
                        (all_unobs, pm)
                    });
                let prior_wall = self
                    .routers
                    .get(tier_router)
                    .and_then(|r| r.variant(tier_variant))
                    .and_then(|v| v.wall_center())
                    .filter(|&w| w.is_finite() && w > 0.0)
                    .unwrap_or(1.0);
                let base_wall = {
                    let entry = self
                        .baseline_tier_wall_ns
                        .entry(tier_router.to_owned())
                        .or_insert_with(|| (wall_u / prior_wall).max(1e-6));
                    // Adjust only during the initial cold->warm Call-2 transition, never ratcheting forever.
                    if tier_variant == TIER_P_CORES
                        && all_unobserved
                        && p_mass < 2.0
                        && wall_u < *entry
                        && wall_u >= *entry * 0.35
                    {
                        *entry = (*entry * 0.5 + wall_u * 0.5).max(1e-6);
                    }
                    *entry
                };
                let wall_rel = (wall_u / base_wall).clamp(0.05, 100.0);

                let mut tier_loads: Vec<(&str, f64)> = Vec::with_capacity(2);
                // Prefer hardware cycle counter when isolated (sub-us precision vs 15.6ms OS ticks).
                let cpu_u = delta
                    .cycles
                    .filter(|&c| c > 0 && isolated)
                    .map(|c| c as f64 / u)
                    .or_else(|| cpu_sample.filter(|&c| c > 0).map(|c| c as f64 / u));
                if let Some(c_u) = cpu_u {
                    let prior_cpu = self
                        .routers
                        .get(tier_router)
                        .and_then(|r| r.variant(tier_variant))
                        .and_then(|v| v.load_center(Resource::CPU))
                        .filter(|&c| c.is_finite() && c > 0.0)
                        .unwrap_or(1.0);
                    let base_cpu = {
                        let entry = self
                            .baseline_tier_cpu
                            .entry(tier_router.to_owned())
                            .or_insert_with(|| (c_u / prior_cpu).max(1e-6));
                        if tier_variant == TIER_P_CORES
                            && all_unobserved
                            && p_mass < 2.0
                            && c_u < *entry
                            && c_u >= *entry * 0.35
                        {
                            *entry = (*entry * 0.5 + c_u * 0.5).max(1e-6);
                        }
                        *entry
                    };
                    tier_loads.push((Resource::CPU, (c_u / base_cpu).clamp(0.05, 100.0)));
                }
                if let Some(e_uj) = energy_total_uj {
                    let e_u = e_uj / u;
                    let prior_e = self
                        .routers
                        .get(tier_router)
                        .and_then(|r| r.variant(tier_variant))
                        .and_then(|v| v.load_center(Resource::POWER))
                        .filter(|&p| p.is_finite() && p > 0.0)
                        .unwrap_or(1.0);
                    let base_e = *self
                        .baseline_energy_uj
                        .entry(tier_router.to_owned())
                        .or_insert_with(|| (e_u / prior_e).max(1e-6));
                    if base_e > 0.0 {
                        tier_loads.push((Resource::POWER, (e_u / base_e).clamp(0.05, 100.0)));
                    }
                }
                if let Some(router) = self.routers.get_mut(tier_router) {
                    router.observe_with_faults(tier_variant, wall_rel, &tier_loads, fault_penalty);
                }
            }
        }
    }

    fn effective_claim(&self, task: &Task) -> Claim {
        let mut claim = task.claim.clone();
        let slo_ns = task
            .slo
            .map(|d| d.as_nanos() as f64)
            .or_else(|| self.policy.budget.latency_slo_ns());
        if let Some(budget_ns) = slo_ns
            && budget_ns.is_finite()
            && budget_ns > 0.0
        {
            claim = claim.slo(budget_ns);
            if let Some(cad) = self.meter.get(&task.op) {
                let pressure = cad.slo_pressure(budget_ns);
                if let Some(p) = pressure.get()
                    && p > 0.0
                    && claim.deadline.get().is_none_or(|cur| p > cur)
                {
                    claim = claim.deadline(pressure);
                }
            }
        }
        claim
    }

    fn effective_energy_uj(&self, delta: &ProcessDelta, isolated: bool) -> Option<f64> {
        let (meas_uj, scope) =
            delta.energy_uj_or_estimated(DEFAULT_TDP_WATTS, self.profile.clock_hz)?;
        if scope == EnergyScope::Package && !isolated {
            return None;
        }
        let mut total = meas_uj as f64;
        // Include static idle draw for process/estimated scopes so Race-to-Sleep cost is visible.
        if matches!(scope, EnergyScope::Process | EnergyScope::Estimated)
            && let Some(static_w) = self.sensors.static_watts()
            && delta.wall_ns.is_finite()
            && delta.wall_ns > 0.0
        {
            total += static_w * (delta.wall_ns * 1e-9) * 1e6;
        }
        (total.is_finite() && total > 0.0).then_some(total)
    }

    fn static_power_share(&self) -> f64 {
        match (self.sensors.static_watts(), self.sensors.sustained_watts()) {
            (Some(s), Some(tot)) if s.is_finite() && tot.is_finite() && tot > 1e-6 => {
                (s / tot).clamp(0.0, 0.85)
            }
            _ => 0.0,
        }
    }

    fn ensure_default_actuator(&mut self, id: &str) {
        self.governor.ensure_actuator(
            Actuator::new(id, Resource::CPU, 1.0, 0.25)
                .couples(Resource::MEMORY, 0.0)
                .couples(Resource::IO, 0.0)
                .couples(Resource::POWER, 0.25),
        );
    }

    fn resolve_effort_and_threads(
        &self,
        decision: &Decision,
        task: &Task,
        op_name: &str,
    ) -> (f64, usize, usize) {
        let hw_cap = self.profile.thread_cap_for(task.work_class);
        self.resolve_effort_and_threads_with_cap(decision, task, op_name, hw_cap)
    }

    fn resolve_effort_and_threads_with_cap(
        &self,
        decision: &Decision,
        task: &Task,
        op_name: &str,
        hw_cap: usize,
    ) -> (f64, usize, usize) {
        let hw_cap = hw_cap.max(1);
        let Some(rel) = decision.release_of(&task.actuator) else {
            return (1.0, 1, hw_cap);
        };
        let key = (task.actuator.clone(), op_name.to_owned());
        let usl = self.usl_models.get(&key);
        let eff_cap = usl.map_or(hw_cap, |m| hw_cap.min(m.optimal_threads(hw_cap)));
        let unit_ns = match (
            self.recent_unit_ns.get(&key).copied(),
            self.baseline_unit_ns
                .get(&key)
                .copied()
                .or_else(|| self.default_unit_ns.get(&task.actuator).copied()),
        ) {
            (Some(rec), Some(base)) => Some(rec.max(base)),
            (Some(rec), None) => Some(rec),
            (None, Some(base)) => Some(base),
            (None, None) => None,
        };
        let threads = match (unit_ns, usl) {
            (Some(u_ns), Some(model)) if u_ns > 0.0 => {
                let est_work_ns = (task.units.max(1) as f64) * u_ns;
                rel.threads_for_work_usl(
                    hw_cap,
                    est_work_ns,
                    self.profile.fork_join_ns as f64,
                    model,
                )
            }
            (Some(u_ns), None) if u_ns > 0.0 => {
                let est_work_ns = (task.units.max(1) as f64) * u_ns;
                rel.threads_for_work(hw_cap, est_work_ns, self.profile.fork_join_ns as f64)
            }
            _ => rel.threads(eff_cap),
        };
        (rel.effort, threads, eff_cap)
    }
}

/// Active work measurement handle returned by [`GovernedHost::begin_work`].
pub struct WorkSpan<'a> {
    host: &'a mut GovernedHost,
    actuator: String,
    router: Option<String>,
    op: String,
    threads: usize,
    qos_feedback: Option<(String, PriorityClass)>,
    tier_feedback: Option<(String, String)>,
    ticket: SpanTicket,
    start: ProcessSnap,
    finished: bool,
    last_sys_check: Cell<Option<Instant>>,
}

impl Drop for WorkSpan<'_> {
    fn drop(&mut self) {
        if !self.finished {
            self.host.control.sub_thread_demand(self.threads);
            self.host.cancel_span(&self.actuator);
        }
    }
}

impl<'a> WorkSpan<'a> {
    /// Derive remaining-work cancelability from unit progress or elapsed time vs cadence center.
    pub fn progress_cancelability(&self, completed_units: usize, total_units: usize) -> Quantity {
        if total_units > 0 {
            let rem = total_units.saturating_sub(completed_units) as f64;
            return Quantity::derived(rem / (total_units as f64));
        }
        if let Some(expected_ns) = self
            .host
            .meter
            .get(&self.op)
            .and_then(|c| c.duration_center())
            && expected_ns > 0.0
        {
            let elapsed_ns = self.start.wall.elapsed().as_nanos() as f64;
            let rem = (expected_ns - elapsed_ns).max(0.0);
            return Quantity::derived(rem / expected_ns);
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
            let sys = self.host.sensors.capture_system();
            let exhausted = sys.mem_avail_bytes == Some(0) || sys.commit_avail_bytes == Some(0);
            self.host.control.set_memory_critical(exhausted);
            if exhausted {
                return true;
            }
        }
        false
    }

    /// Complete the span with `completed_units` done and feed measurements back into `host`.
    pub fn finish(mut self, completed_units: usize) -> ProcessDelta {
        self.finished = true;
        self.host.control.sub_thread_demand(self.threads);
        let end = self.host.sensors.capture_process();
        self.host.sensors.record_process_snap(&end);
        let delta = self.start.delta(&end);
        let isolated = self.host.end_span_isolated(&self.actuator, self.ticket);
        let qos_fb = self.qos_feedback.as_ref().map(|(r, c)| (r.as_str(), *c));
        let tier_fb = self
            .tier_feedback
            .as_ref()
            .map(|(r, v)| (r.as_str(), v.as_str()));
        self.host.finish_delta(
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

pub(crate) fn trim_reclaimables_by_deficit(
    reclaimables: &[Arc<dyn Reclaimable>],
    deficit: usize,
    on_reclaim: Option<&(dyn Fn(usize) + Send + Sync)>,
) -> usize {
    if deficit == 0 || reclaimables.is_empty() {
        return 0;
    }
    let total_resident: usize = reclaimables.iter().map(|c| c.resident_bytes()).sum();
    let target_total = total_resident.saturating_sub(deficit);
    trim_reclaimables_to_limit(reclaimables, target_total, on_reclaim)
}

pub(crate) fn trim_reclaimables_to_limit(
    reclaimables: &[Arc<dyn Reclaimable>],
    max_total_bytes: usize,
    on_reclaim: Option<&(dyn Fn(usize) + Send + Sync)>,
) -> usize {
    let mut entries: Vec<(usize, &Arc<dyn Reclaimable>)> = reclaimables
        .iter()
        .map(|c| (c.resident_bytes(), c))
        .collect();
    let total_resident: usize = entries.iter().map(|(b, _)| *b).sum();
    if total_resident <= max_total_bytes || total_resident == 0 {
        return 0;
    }
    let mut need_to_free = total_resident - max_total_bytes;
    entries.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.id().cmp(b.1.id())));
    let mut reclaimed = 0usize;
    for (cur, cache) in entries {
        if need_to_free == 0 {
            break;
        }
        if cur == 0 {
            continue;
        }
        let cut = need_to_free.min(cur);
        let freed = cache.trim_to(cur - cut);
        reclaimed = reclaimed.saturating_add(freed);
        need_to_free = need_to_free.saturating_sub(freed);
    }
    if reclaimed > 0
        && let Some(hook) = on_reclaim
    {
        hook(reclaimed);
    }
    reclaimed
}

fn serial_work_ns(
    threads: usize,
    delta: &ProcessDelta,
    stall: f64,
    isolated: bool,
    clock_hz: f64,
) -> f64 {
    if threads <= 1 {
        if let Some(t_ns) = delta.thread_cpu_ns.filter(|&n| n > 0) {
            return t_ns as f64;
        }
        if isolated && let Some(c_ns) = delta.cpu_ns.filter(|&n| n > 0) {
            return c_ns as f64;
        }
        return delta.wall_ns / (1.0 + stall);
    }
    if isolated && let Some(c_ns) = delta.cpu_ns.filter(|&n| n >= 32_000_000) {
        return c_ns as f64;
    }
    if isolated
        && delta.wall_ns >= 500_000.0
        && clock_hz.is_finite()
        && clock_hz > 0.0
        && let Some(c) = delta.cycles.filter(|&c| c > 0)
    {
        return (c as f64 / clock_hz) * 1e9;
    }
    if isolated && let Some(c_ns) = delta.cpu_ns.filter(|&n| n > 0) {
        return c_ns as f64;
    }
    (delta.wall_ns * (threads as f64)) / (1.0 + stall)
}

fn encode_cal_token(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b <= b' ' || b == b'%' || b == b'=' {
            out.push_str(&format!("%{b:02X}"));
        } else {
            out.push(b as char);
        }
    }
    out
}

fn decode_cal_token(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).unwrap_or_else(|_| s.to_owned())
}

pub(crate) const TIER_P_CORES: &str = "p_cores";
pub(crate) const TIER_ALL_CORES: &str = "all_cores";

pub(crate) fn qos_router_name(op: &str) -> String {
    format!("__qos::{op}")
}

pub(crate) fn tier_router_name(op: &str) -> String {
    format!("__tier::{op}")
}

fn ensure_price_floor(decision: &mut Decision, resource: &str, floor: f64) {
    let posted = decision
        .prices
        .get(resource)
        .and_then(|q| q.get())
        .unwrap_or(0.0)
        .max(0.0);
    let dual = decision
        .shadow_prices
        .get(resource)
        .copied()
        .unwrap_or(0.0)
        .max(0.0);
    if posted + dual < floor {
        decision.prices.insert(
            resource.to_owned(),
            Quantity::derived((floor - dual).max(0.0)),
        );
    }
}

fn seed_tier_router(profile: &HardwareProfile, static_share: f64) -> Router {
    let n_p = profile.performance_cores.max(1) as f64;
    let n_e = profile.efficiency_cores as f64;
    let n_all = profile.logical_cores.max(1) as f64;
    let smt = profile.logical_cores.saturating_sub(profile.physical_cores) as f64;
    let r = profile.effective_e_speed();
    // Derive throughput, cycle, and Race-to-Sleep energy priors from measured silicon physics.
    let throughput_ratio = ((n_p + n_e * r + smt * 0.25) / n_p).max(1.05);
    let all_wall = (1.0 / (throughput_ratio * 0.80)).clamp(0.40, 1.05);
    let all_cpu = ((n_all / n_p) * all_wall * 0.70).clamp(1.05, 3.0);
    let all_dyn_energy = (1.0 + (n_e / n_p) * r.powf(1.5) + (smt / n_p) * 0.15) * all_wall;
    let s = static_share.clamp(0.0, 0.85);
    let all_energy = (s * all_wall + (1.0 - s) * all_dyn_energy).clamp(0.50, 2.50);

    Router::new([
        Variant::new(TIER_P_CORES)
            .switch_cost(0.10)
            .seed_wall(1.0)
            .seed_load(Resource::CPU, 1.0)
            .seed_load(Resource::POWER, 1.0),
        Variant::new(TIER_ALL_CORES)
            .switch_cost(0.10)
            .seed_wall(all_wall)
            .seed_load(Resource::CPU, all_cpu)
            .seed_load(Resource::POWER, all_energy),
    ])
    .exploration_beta(0.30)
}

fn seed_qos_router(
    is_interactive: bool,
    has_e_cores: bool,
    e_speed: f64,
    static_share: f64,
) -> Router {
    let (eff_wall, eff_dyn_power) = if has_e_cores {
        let r = e_speed.clamp(0.15, 1.0);
        ((1.0 / r).clamp(1.1, 4.0), r.powf(1.5).clamp(0.25, 0.85))
    } else {
        (1.15, 0.85)
    };
    let s = static_share.clamp(0.0, 0.85);
    let blend = |wall: f64, dyn_p: f64| s * wall + (1.0 - s) * dyn_p;
    let variants = if is_interactive {
        vec![
            Variant::new(PriorityClass::Interactive.as_str())
                .switch_cost(0.15)
                .seed_wall(1.0)
                .seed_load(Resource::POWER, blend(1.0, 1.6))
                .seed_load(Resource::CPU, 1.0),
            Variant::new(PriorityClass::Normal.as_str())
                .switch_cost(0.15)
                .seed_wall(1.05)
                .seed_load(Resource::POWER, blend(1.05, 1.25))
                .seed_load(Resource::CPU, 1.0),
            Variant::new(PriorityClass::Efficient.as_str())
                .switch_cost(0.15)
                .seed_wall(eff_wall)
                .seed_load(Resource::POWER, blend(eff_wall, eff_dyn_power))
                .seed_load(Resource::CPU, 0.8),
        ]
    } else {
        vec![
            Variant::new(PriorityClass::Normal.as_str())
                .switch_cost(0.15)
                .seed_wall(1.0)
                .seed_load(Resource::POWER, blend(1.0, 1.4))
                .seed_load(Resource::CPU, 1.0),
            Variant::new(PriorityClass::Efficient.as_str())
                .switch_cost(0.15)
                .seed_wall(eff_wall)
                .seed_load(Resource::POWER, blend(eff_wall, eff_dyn_power))
                .seed_load(Resource::CPU, 0.75),
            Variant::new(PriorityClass::Idle.as_str())
                .switch_cost(0.15)
                .seed_wall(2.0)
                .seed_load(Resource::POWER, blend(2.0, 0.45))
                .seed_load(Resource::CPU, 0.55),
        ]
    };
    Router::new(variants).exploration_beta(0.35)
}

fn page_fault_penalty(delta: &ProcessDelta, completed_units: usize, isolated: bool) -> f64 {
    if !isolated || completed_units == 0 {
        return 0.0;
    }
    let major = delta.major_page_faults.unwrap_or(0);
    let minor = delta.page_faults.unwrap_or(0).saturating_sub(major);
    let weighted = (major as f64) * 1000.0 + (minor.saturating_sub(64) as f64);
    if weighted <= 0.0 {
        return 0.0;
    }
    ((weighted / (completed_units as f64)) * 0.25).min(50.0)
}
