use std::collections::{BTreeMap, VecDeque};

use crate::decide::Decision;
use crate::log::{Log, Step};
use crate::quantity::{Provenance, Quantity};
use crate::world::{Cap, Claim, Focus, Join, Observation};

const MAGIC: &[u8; 5] = b"TRGL\x01";
const TAG_INTERN: u8 = 0x01;
const TAG_KEYFRAME: u8 = 0x02;
const TAG_DELTA: u8 = 0x03;
const TAG_REPEAT: u8 = 0x04;
const TAG_REPORT: u8 = 0x05;
const TAG_SETTLE: u8 = 0x06;
const TAG_MEASURE: u8 = 0x07;
const TAG_RETIRE: u8 = 0x08;

/// Configuration for the bounded delta-state [`FlightRecorder`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FlightConfig {
    /// Maximum delta frames retained in the in-memory ring buffer.
    pub max_frames: usize,
    /// Full keyframe cadence in decide steps so evicted ring buffers stay replayable.
    pub keyframe_interval: usize,
    /// Pressure drift tolerance (`0.0` = lossless; `> 0.0` coalesces noisy calm ticks).
    pub pressure_deadband: f64,
    /// Relative effort swing fraction that triggers an [`IncidentKind::EffortSwing`].
    pub effort_swing_trigger: f64,
    /// Maximum incident headers retained in memory.
    pub max_incidents: usize,
}

impl Default for FlightConfig {
    fn default() -> Self {
        Self {
            max_frames: 2_048,
            keyframe_interval: 128,
            pressure_deadband: 0.0,
            effort_swing_trigger: 0.35,
            max_incidents: 64,
        }
    }
}

/// Anomaly class captured by [`FlightRecorder`].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IncidentKind {
    BoundConstraint,
    FocusDebt,
    EffortSwing,
    RouteSwitch,
    MemoryReclaim,
}

/// Metadata header for one detected control anomaly.
#[derive(Clone, Debug, PartialEq)]
pub struct Incident {
    /// Monotonic tick number when the incident fired.
    pub tick: u64,
    /// Category of anomaly detected.
    pub kind: IncidentKind,
    /// Short human- and machine-readable summary (e.g. binding constraint or switched variant).
    pub detail: String,
}

#[derive(Clone, Debug, PartialEq)]
struct DecideState {
    observations: Vec<Observation>,
    claims: Vec<Claim>,
    caps: Vec<Cap>,
    focus: Option<Focus>,
}

#[derive(Clone, Debug, PartialEq)]
enum Frame {
    Keyframe(DecideState),
    Delta {
        observations: Option<Vec<Observation>>,
        claims: Option<Vec<Claim>>,
        caps: Option<Vec<Cap>>,
        focus: Option<Option<Focus>>,
    },
    Repeat(u64),
    Report {
        actuator: String,
        unit_cost: f64,
        weight: Option<f64>,
    },
    Settle {
        claim: String,
        realized: f64,
        weight: Option<f64>,
    },
    Measure {
        actuator: String,
        resource: String,
        induced: f64,
        weight: Option<f64>,
    },
    Retire {
        claim: String,
    },
}

/// Bounded in-memory delta-state + keyframe ring buffer with incident detection.
#[derive(Clone, Debug)]
pub struct FlightRecorder {
    config: FlightConfig,
    frames: VecDeque<Frame>,
    incidents: VecDeque<Incident>,
    last_decide: Option<DecideState>,
    last_efforts: Vec<(String, f64)>,
    ticks_since_keyframe: usize,
    total_ticks: u64,
}

impl Default for FlightRecorder {
    fn default() -> Self {
        Self::new(FlightConfig::default())
    }
}

impl FlightRecorder {
    /// Create a flight recorder with explicit ring capacity, keyframe cadence, and trigger thresholds.
    pub fn new(config: FlightConfig) -> Self {
        let mut config = config;
        config.max_frames = config.max_frames.max(2);
        config.keyframe_interval = config
            .keyframe_interval
            .clamp(1, config.max_frames.saturating_sub(1).max(1));
        config.max_incidents = config.max_incidents.max(1);
        if !config.pressure_deadband.is_finite() || config.pressure_deadband < 0.0 {
            config.pressure_deadband = 0.0;
        }
        if !config.effort_swing_trigger.is_finite() || config.effort_swing_trigger < 0.0 {
            config.effort_swing_trigger = 0.35;
        }
        Self {
            config,
            frames: VecDeque::with_capacity(config.max_frames.min(256)),
            incidents: VecDeque::new(),
            last_decide: None,
            last_efforts: Vec::new(),
            ticks_since_keyframe: 0,
            total_ticks: 0,
        }
    }

    /// Number of compressed delta/keyframe entries currently held in the ring buffer.
    pub fn frame_count(&self) -> usize {
        self.frames.len()
    }

    /// Total decide ticks observed since creation (including RLE-coalesced ticks).
    pub fn total_ticks(&self) -> u64 {
        self.total_ticks
    }

    /// Recorded anomaly headers still in memory.
    pub fn incidents(&self) -> &VecDeque<Incident> {
        &self.incidents
    }

    /// Record one decision tick as a keyframe, delta frame, or run-length repeat; returns any fired incident.
    pub fn record_decide(
        &mut self,
        observations: &[Observation],
        claims: &[Claim],
        caps: &[Cap],
        focus: Option<&Focus>,
        decision: &Decision,
    ) -> Option<Incident> {
        self.total_ticks = self.total_ticks.saturating_add(1);
        let incident = self.detect_incident(decision);
        self.last_efforts = decision.efforts.clone();

        let current = DecideState {
            observations: observations.to_vec(),
            claims: claims.to_vec(),
            caps: caps.to_vec(),
            focus: focus.cloned(),
        };

        let force_keyframe = self.last_decide.is_none()
            || self.ticks_since_keyframe >= self.config.keyframe_interval;

        if force_keyframe {
            self.push_frame(Frame::Keyframe(current.clone()));
            self.last_decide = Some(current);
            self.ticks_since_keyframe = 1;
        } else if let Some(prev) = &self.last_decide {
            let obs_same = observations_within_deadband(
                &prev.observations,
                &current.observations,
                if incident.is_some() {
                    0.0
                } else {
                    self.config.pressure_deadband
                },
            );
            let claims_same = prev.claims == current.claims;
            let caps_same = prev.caps == current.caps;
            let focus_same = prev.focus == current.focus;

            if obs_same && claims_same && caps_same && focus_same {
                if let Some(Frame::Repeat(count)) = self.frames.back_mut() {
                    *count = count.saturating_add(1);
                } else {
                    self.push_frame(Frame::Repeat(1));
                }
            } else {
                self.push_frame(Frame::Delta {
                    observations: (!obs_same).then(|| current.observations.clone()),
                    claims: (!claims_same).then(|| current.claims.clone()),
                    caps: (!caps_same).then(|| current.caps.clone()),
                    focus: (!focus_same).then(|| current.focus.clone()),
                });
                self.last_decide = Some(current);
            }
            self.ticks_since_keyframe += 1;
        }

        if let Some(ref inc) = incident {
            self.push_incident(inc.clone());
        }
        incident
    }

    /// Record a `Governor::report` event in the ring buffer.
    pub fn record_report(
        &mut self,
        actuator: impl Into<String>,
        unit_cost: f64,
        weight: Option<f64>,
    ) {
        if unit_cost.is_finite() {
            self.push_frame(Frame::Report {
                actuator: actuator.into(),
                unit_cost,
                weight,
            });
        }
    }

    /// Record a `Governor::settle` event in the ring buffer.
    pub fn record_settle(&mut self, claim: impl Into<String>, realized: f64, weight: Option<f64>) {
        if realized.is_finite() {
            self.push_frame(Frame::Settle {
                claim: claim.into(),
                realized,
                weight,
            });
        }
    }

    /// Record a `Governor::measure` event in the ring buffer.
    pub fn record_measure(
        &mut self,
        actuator: impl Into<String>,
        resource: impl Into<String>,
        induced: f64,
        weight: Option<f64>,
    ) {
        if induced.is_finite() {
            self.push_frame(Frame::Measure {
                actuator: actuator.into(),
                resource: resource.into(),
                induced,
                weight,
            });
        }
    }

    /// Record a `Governor::retire` event in the ring buffer.
    pub fn record_retire(&mut self, claim: impl Into<String>) {
        self.push_frame(Frame::Retire {
            claim: claim.into(),
        });
    }

    /// Record a router path switch incident.
    pub fn record_route_switch(&mut self, router: &str, chosen: &str) {
        self.push_incident(Incident {
            tick: self.total_ticks,
            kind: IncidentKind::RouteSwitch,
            detail: format!("{router}->{chosen}"),
        });
    }

    /// Record a proactive memory reclaim incident.
    pub fn record_memory_reclaim(&mut self, reclaimed_bytes: usize) {
        if reclaimed_bytes > 0 {
            self.push_incident(Incident {
                tick: self.total_ticks,
                kind: IncidentKind::MemoryReclaim,
                detail: format!("freed={reclaimed_bytes}B"),
            });
        }
    }

    /// Expand the surviving ring buffer (from its earliest keyframe) into a replayable [`Log`].
    pub fn to_log(&self) -> Log {
        let Some(start_idx) = self
            .frames
            .iter()
            .position(|f| matches!(f, Frame::Keyframe(_)))
        else {
            return Log::new();
        };
        let mut steps = Vec::new();
        let mut active: Option<DecideState> = None;
        for frame in self.frames.iter().skip(start_idx) {
            match frame {
                Frame::Keyframe(state) => {
                    active = Some(state.clone());
                    push_decide_step(&mut steps, state);
                }
                Frame::Delta {
                    observations,
                    claims,
                    caps,
                    focus,
                } => {
                    if let Some(ref mut state) = active {
                        if let Some(obs) = observations {
                            state.observations = obs.clone();
                        }
                        if let Some(cl) = claims {
                            state.claims = cl.clone();
                        }
                        if let Some(cp) = caps {
                            state.caps = cp.clone();
                        }
                        if let Some(f) = focus {
                            state.focus = f.clone();
                        }
                        push_decide_step(&mut steps, state);
                    }
                }
                Frame::Repeat(count) => {
                    if let Some(ref state) = active {
                        for _ in 0..*count {
                            push_decide_step(&mut steps, state);
                        }
                    }
                }
                Frame::Report {
                    actuator,
                    unit_cost,
                    weight,
                } => steps.push(Step::Report {
                    actuator: actuator.clone(),
                    unit_cost: *unit_cost,
                    weight: *weight,
                }),
                Frame::Settle {
                    claim,
                    realized,
                    weight,
                } => steps.push(Step::Settle {
                    claim: claim.clone(),
                    realized: *realized,
                    weight: *weight,
                }),
                Frame::Measure {
                    actuator,
                    resource,
                    induced,
                    weight,
                } => steps.push(Step::Measure {
                    actuator: actuator.clone(),
                    resource: resource.clone(),
                    induced: *induced,
                    weight: *weight,
                }),
                Frame::Retire { claim } => steps.push(Step::Retire {
                    claim: claim.clone(),
                }),
            }
        }
        Log::from_steps(steps)
    }

    /// Serialize the surviving ring buffer into the compact interned binary delta format.
    pub fn encode_binary(&self) -> Vec<u8> {
        let Some(start_idx) = self
            .frames
            .iter()
            .position(|f| matches!(f, Frame::Keyframe(_)))
        else {
            return MAGIC.to_vec();
        };
        let mut enc = Encoder::new();
        for frame in self.frames.iter().skip(start_idx) {
            enc.write_frame(frame);
        }
        enc.finish()
    }

    /// Format a compact JSON summary of ring-buffer stats and incidents for agentic pipelines.
    pub fn summary_json(&self) -> String {
        let mut out = format!(
            "{{\"total_ticks\":{},\"frames\":{},\"incidents\":[",
            self.total_ticks,
            self.frames.len()
        );
        for (i, inc) in self.incidents.iter().enumerate() {
            if i > 0 {
                out.push(',');
            }
            out.push_str(&format!(
                "{{\"tick\":{},\"kind\":\"{:?}\",\"detail\":\"{}\"}}",
                inc.tick,
                inc.kind,
                escape_json(&inc.detail)
            ));
        }
        out.push_str("]}");
        out
    }

    fn push_frame(&mut self, frame: Frame) {
        if self.frames.len() >= self.config.max_frames {
            let evicted = self.frames.pop_front();
            if let Some(Frame::Keyframe(mut state)) = evicted {
                let has_keyframe = self.frames.iter().any(|f| matches!(f, Frame::Keyframe(_)));
                if !has_keyframe && !matches!(frame, Frame::Keyframe(_)) {
                    let mut promoted = false;
                    for existing in &mut self.frames {
                        match existing {
                            Frame::Delta {
                                observations,
                                claims,
                                caps,
                                focus,
                            } => {
                                if let Some(obs) = observations.take() {
                                    state.observations = obs;
                                }
                                if let Some(cl) = claims.take() {
                                    state.claims = cl;
                                }
                                if let Some(cp) = caps.take() {
                                    state.caps = cp;
                                }
                                if let Some(f) = focus.take() {
                                    state.focus = f;
                                }
                                *existing = Frame::Keyframe(state.clone());
                                promoted = true;
                                break;
                            }
                            Frame::Repeat(count) if *count <= 1 => {
                                *existing = Frame::Keyframe(state.clone());
                                promoted = true;
                                break;
                            }
                            Frame::Repeat(_) => {
                                *existing = Frame::Keyframe(state.clone());
                                promoted = true;
                                break;
                            }
                            _ => {}
                        }
                    }
                    if !promoted {
                        self.frames.pop_front();
                        self.frames.push_front(Frame::Keyframe(state));
                    }
                }
            }
        }
        self.frames.push_back(frame);
    }

    fn push_incident(&mut self, incident: Incident) {
        if self.incidents.len() >= self.config.max_incidents {
            self.incidents.pop_front();
        }
        self.incidents.push_back(incident);
    }

    fn detect_incident(&self, decision: &Decision) -> Option<Incident> {
        if let Some(debt) = decision.focus_debt {
            return Some(Incident {
                tick: self.total_ticks,
                kind: IncidentKind::FocusDebt,
                detail: format!("focus_debt={debt:.3}"),
            });
        }
        if !decision.bound_by.is_empty() {
            return Some(Incident {
                tick: self.total_ticks,
                kind: IncidentKind::BoundConstraint,
                detail: decision.bound_by.join(","),
            });
        }
        let swing = self.config.effort_swing_trigger;
        if swing > 0.0 && !self.last_efforts.is_empty() {
            for (id, effort) in &decision.efforts {
                if let Some((_, prev)) = self.last_efforts.iter().find(|(k, _)| k == id) {
                    let denom = prev.abs().max(1.0);
                    let frac = (effort - prev).abs() / denom;
                    if frac >= swing {
                        return Some(Incident {
                            tick: self.total_ticks,
                            kind: IncidentKind::EffortSwing,
                            detail: format!("{id}:{prev:.3}->{effort:.3}"),
                        });
                    }
                }
            }
        }
        None
    }
}

impl Log {
    /// Encode this log into the compact interned binary delta + RLE format.
    pub fn encode_compact(&self) -> Vec<u8> {
        let mut enc = Encoder::new();
        let mut prev: Option<DecideState> = None;
        let mut repeat_run: u64 = 0;
        let mut ticks_since_keyframe = 0usize;

        for step in self.steps() {
            match step {
                Step::Decide {
                    observations,
                    claims,
                    caps,
                    focus,
                } => {
                    let cur = DecideState {
                        observations: observations.clone(),
                        claims: claims.clone(),
                        caps: caps.clone(),
                        focus: focus.clone(),
                    };
                    let need_kf = prev.is_none() || ticks_since_keyframe >= 256;
                    if need_kf {
                        flush_repeat(&mut enc, &mut repeat_run);
                        enc.write_frame(&Frame::Keyframe(cur.clone()));
                        prev = Some(cur);
                        ticks_since_keyframe = 1;
                    } else if let Some(ref p) = prev {
                        let obs_same = p.observations == cur.observations;
                        let cl_same = p.claims == cur.claims;
                        let cp_same = p.caps == cur.caps;
                        let fo_same = p.focus == cur.focus;
                        if obs_same && cl_same && cp_same && fo_same {
                            repeat_run = repeat_run.saturating_add(1);
                        } else {
                            flush_repeat(&mut enc, &mut repeat_run);
                            enc.write_frame(&Frame::Delta {
                                observations: (!obs_same).then(|| cur.observations.clone()),
                                claims: (!cl_same).then(|| cur.claims.clone()),
                                caps: (!cp_same).then(|| cur.caps.clone()),
                                focus: (!fo_same).then(|| cur.focus.clone()),
                            });
                            prev = Some(cur);
                        }
                        ticks_since_keyframe += 1;
                    }
                }
                Step::Report {
                    actuator,
                    unit_cost,
                    weight,
                } => {
                    flush_repeat(&mut enc, &mut repeat_run);
                    enc.write_frame(&Frame::Report {
                        actuator: actuator.clone(),
                        unit_cost: *unit_cost,
                        weight: *weight,
                    });
                }
                Step::Settle {
                    claim,
                    realized,
                    weight,
                } => {
                    flush_repeat(&mut enc, &mut repeat_run);
                    enc.write_frame(&Frame::Settle {
                        claim: claim.clone(),
                        realized: *realized,
                        weight: *weight,
                    });
                }
                Step::Measure {
                    actuator,
                    resource,
                    induced,
                    weight,
                } => {
                    flush_repeat(&mut enc, &mut repeat_run);
                    enc.write_frame(&Frame::Measure {
                        actuator: actuator.clone(),
                        resource: resource.clone(),
                        induced: *induced,
                        weight: *weight,
                    });
                }
                Step::Retire { claim } => {
                    flush_repeat(&mut enc, &mut repeat_run);
                    enc.write_frame(&Frame::Retire {
                        claim: claim.clone(),
                    });
                }
            }
        }
        flush_repeat(&mut enc, &mut repeat_run);
        enc.finish()
    }

    /// Decode a binary delta log produced by [`Log::encode_compact`] or [`FlightRecorder::encode_binary`].
    pub fn decode_compact(bytes: &[u8]) -> Option<Self> {
        let mut dec = Decoder::new(bytes)?;
        dec.decode_all()
    }
}

fn flush_repeat(enc: &mut Encoder, repeat_run: &mut u64) {
    if *repeat_run > 0 {
        enc.write_frame(&Frame::Repeat(*repeat_run));
        *repeat_run = 0;
    }
}

fn push_decide_step(steps: &mut Vec<Step>, state: &DecideState) {
    steps.push(Step::Decide {
        observations: state.observations.clone(),
        claims: state.claims.clone(),
        caps: state.caps.clone(),
        focus: state.focus.clone(),
    });
}

fn observations_within_deadband(a: &[Observation], b: &[Observation], deadband: f64) -> bool {
    if a.len() != b.len() {
        return false;
    }
    if deadband == 0.0 {
        return a == b;
    }
    a.iter().zip(b).all(|(x, y)| {
        x.resource == y.resource
            && x.capacity == y.capacity
            && x.weight == y.weight
            && x.burstiness == y.burstiness
            && x.pressure.provenance() == y.pressure.provenance()
            && match (x.pressure.get(), y.pressure.get()) {
                (None, None) => true,
                (Some(vx), Some(vy)) => (vx - vy).abs() <= deadband,
                _ => false,
            }
    })
}

struct Encoder {
    buf: Vec<u8>,
    dict: BTreeMap<String, u32>,
}

impl Encoder {
    fn new() -> Self {
        let mut buf = Vec::with_capacity(256);
        buf.extend_from_slice(MAGIC);
        Self {
            buf,
            dict: BTreeMap::new(),
        }
    }

    fn intern(&mut self, s: &str) -> u32 {
        if let Some(&id) = self.dict.get(s) {
            return id;
        }
        let id = self.dict.len() as u32;
        self.dict.insert(s.to_owned(), id);
        self.buf.push(TAG_INTERN);
        write_varint(&mut self.buf, s.len() as u64);
        self.buf.extend_from_slice(s.as_bytes());
        id
    }

    fn pre_intern_state(&mut self, state: &DecideState) {
        self.pre_intern_obs(&state.observations);
        self.pre_intern_claims(&state.claims);
        self.pre_intern_caps(&state.caps);
        self.pre_intern_focus(state.focus.as_ref());
    }

    fn pre_intern_obs(&mut self, obs: &[Observation]) {
        for o in obs {
            self.intern(&o.resource);
        }
    }

    fn pre_intern_claims(&mut self, claims: &[Claim]) {
        for c in claims {
            self.intern(&c.id);
            for a in &c.actuators {
                self.intern(a);
            }
            for after in &c.after {
                self.intern(after);
            }
        }
    }

    fn pre_intern_caps(&mut self, caps: &[Cap]) {
        for c in caps {
            self.intern(&c.id);
            self.intern(&c.actuator);
        }
    }

    fn pre_intern_focus(&mut self, focus: Option<&Focus>) {
        if let Some(f) = focus
            && let Some(ref act) = f.actuator
        {
            self.intern(act);
        }
    }

    fn write_frame(&mut self, frame: &Frame) {
        match frame {
            Frame::Keyframe(state) => {
                self.pre_intern_state(state);
                self.buf.push(TAG_KEYFRAME);
                self.write_obs(&state.observations);
                self.write_claims(&state.claims);
                self.write_caps(&state.caps);
                self.write_focus(state.focus.as_ref());
            }
            Frame::Delta {
                observations,
                claims,
                caps,
                focus,
            } => {
                if let Some(o) = observations {
                    self.pre_intern_obs(o);
                }
                if let Some(c) = claims {
                    self.pre_intern_claims(c);
                }
                if let Some(cp) = caps {
                    self.pre_intern_caps(cp);
                }
                if let Some(f) = focus {
                    self.pre_intern_focus(f.as_ref());
                }
                let mut mask = 0u8;
                if observations.is_some() {
                    mask |= 0x01;
                }
                if claims.is_some() {
                    mask |= 0x02;
                }
                if caps.is_some() {
                    mask |= 0x04;
                }
                if focus.is_some() {
                    mask |= 0x08;
                }
                self.buf.push(TAG_DELTA);
                self.buf.push(mask);
                if let Some(o) = observations {
                    self.write_obs(o);
                }
                if let Some(c) = claims {
                    self.write_claims(c);
                }
                if let Some(cp) = caps {
                    self.write_caps(cp);
                }
                if let Some(f) = focus {
                    self.write_focus(f.as_ref());
                }
            }
            Frame::Repeat(count) => {
                self.buf.push(TAG_REPEAT);
                write_varint(&mut self.buf, *count);
            }
            Frame::Report {
                actuator,
                unit_cost,
                weight,
            } => {
                let id = self.intern(actuator);
                self.buf.push(TAG_REPORT);
                write_varint(&mut self.buf, id as u64);
                write_f64(&mut self.buf, *unit_cost);
                write_opt_f64(&mut self.buf, *weight);
            }
            Frame::Settle {
                claim,
                realized,
                weight,
            } => {
                let id = self.intern(claim);
                self.buf.push(TAG_SETTLE);
                write_varint(&mut self.buf, id as u64);
                write_f64(&mut self.buf, *realized);
                write_opt_f64(&mut self.buf, *weight);
            }
            Frame::Measure {
                actuator,
                resource,
                induced,
                weight,
            } => {
                let act_id = self.intern(actuator);
                let res_id = self.intern(resource);
                self.buf.push(TAG_MEASURE);
                write_varint(&mut self.buf, act_id as u64);
                write_varint(&mut self.buf, res_id as u64);
                write_f64(&mut self.buf, *induced);
                write_opt_f64(&mut self.buf, *weight);
            }
            Frame::Retire { claim } => {
                let id = self.intern(claim);
                self.buf.push(TAG_RETIRE);
                write_varint(&mut self.buf, id as u64);
            }
        }
    }

    fn write_obs(&mut self, obs: &[Observation]) {
        write_varint(&mut self.buf, obs.len() as u64);
        for o in obs {
            let id = self.dict[&o.resource];
            write_varint(&mut self.buf, id as u64);
            write_qty(&mut self.buf, o.pressure);
            write_opt_f64(&mut self.buf, o.capacity);
            write_opt_f64(&mut self.buf, o.weight);
            write_opt_f64(&mut self.buf, o.burstiness);
        }
    }

    fn write_claims(&mut self, claims: &[Claim]) {
        write_varint(&mut self.buf, claims.len() as u64);
        for c in claims {
            let id = self.dict[&c.id];
            write_varint(&mut self.buf, id as u64);
            let qtys = [
                c.visibility,
                c.deadline,
                c.freshness_risk,
                c.future_saving,
                c.breadth,
                c.cost,
                c.reusability,
                c.cancelability,
                c.dependency,
            ];
            let mut mask = 0u16;
            for (bit, q) in qtys.iter().enumerate() {
                if q.is_present() {
                    mask |= 1u16 << bit;
                }
            }
            if c.join == Join::All {
                mask |= 1u16 << 9;
            }
            if !c.actuators.is_empty() {
                mask |= 1u16 << 10;
            }
            if !c.after.is_empty() {
                mask |= 1u16 << 11;
            }
            if c.slo_budget_ns.is_present() {
                mask |= 1u16 << 12;
            }
            self.buf.extend_from_slice(&mask.to_le_bytes());
            for q in qtys {
                if q.is_present() {
                    write_qty(&mut self.buf, q);
                }
            }
            if !c.actuators.is_empty() {
                write_varint(&mut self.buf, c.actuators.len() as u64);
                for a in &c.actuators {
                    write_varint(&mut self.buf, self.dict[a] as u64);
                }
            }
            if !c.after.is_empty() {
                write_varint(&mut self.buf, c.after.len() as u64);
                for a in &c.after {
                    write_varint(&mut self.buf, self.dict[a] as u64);
                }
            }
            if c.slo_budget_ns.is_present() {
                write_qty(&mut self.buf, c.slo_budget_ns);
            }
        }
    }

    fn write_caps(&mut self, caps: &[Cap]) {
        write_varint(&mut self.buf, caps.len() as u64);
        for c in caps {
            write_varint(&mut self.buf, self.dict[&c.id] as u64);
            write_varint(&mut self.buf, self.dict[&c.actuator] as u64);
            write_f64(&mut self.buf, c.max_effort);
        }
    }

    fn write_focus(&mut self, focus: Option<&Focus>) {
        match focus {
            None => self.buf.push(0),
            Some(f) => {
                self.buf.push(if f.actuator.is_some() { 2 } else { 1 });
                if let Some(ref act) = f.actuator {
                    write_varint(&mut self.buf, self.dict[act] as u64);
                }
                write_qty(&mut self.buf, f.debt);
            }
        }
    }

    fn finish(self) -> Vec<u8> {
        self.buf
    }
}

const MAX_DECODE_STEPS: usize = 250_000;
const MAX_DECODE_DICT_ENTRIES: usize = 65_536;
const MAX_DECODE_STRING_BYTES: usize = 16 * 1024 * 1024;
const MAX_DECODE_ITEMS_PER_FRAME: usize = 4_096;

struct Decoder<'a> {
    rest: &'a [u8],
    dict: Vec<String>,
    allocated_str_bytes: usize,
}

impl<'a> Decoder<'a> {
    fn new(bytes: &'a [u8]) -> Option<Self> {
        let rest = bytes.strip_prefix(MAGIC)?;
        Some(Self {
            rest,
            dict: Vec::new(),
            allocated_str_bytes: 0,
        })
    }

    fn charge_bytes(&mut self, n: usize) -> Option<()> {
        let next = self.allocated_str_bytes.checked_add(n)?;
        if next > MAX_DECODE_STRING_BYTES {
            return None;
        }
        self.allocated_str_bytes = next;
        Some(())
    }

    fn decode_all(&mut self) -> Option<Log> {
        let mut steps = Vec::new();
        let mut active: Option<DecideState> = None;
        while !self.rest.is_empty() {
            let tag = self.read_u8()?;
            match tag {
                TAG_INTERN => {
                    if self.dict.len() >= MAX_DECODE_DICT_ENTRIES {
                        return None;
                    }
                    let len = usize::try_from(self.read_varint()?).ok()?;
                    if self.rest.len() < len {
                        return None;
                    }
                    self.charge_bytes(len)?;
                    let (raw, tail) = self.rest.split_at(len);
                    self.rest = tail;
                    let s = std::str::from_utf8(raw).ok()?.to_owned();
                    self.dict.push(s);
                }
                TAG_KEYFRAME => {
                    if steps.len() >= MAX_DECODE_STEPS {
                        return None;
                    }
                    let state = DecideState {
                        observations: self.read_obs()?,
                        claims: self.read_claims()?,
                        caps: self.read_caps()?,
                        focus: self.read_focus()?,
                    };
                    push_decide_step(&mut steps, &state);
                    active = Some(state);
                }
                TAG_DELTA => {
                    if steps.len() >= MAX_DECODE_STEPS {
                        return None;
                    }
                    let mask = self.read_u8()?;
                    let state = active.as_mut()?;
                    if mask & 0x01 != 0 {
                        state.observations = self.read_obs()?;
                    }
                    if mask & 0x02 != 0 {
                        state.claims = self.read_claims()?;
                    }
                    if mask & 0x04 != 0 {
                        state.caps = self.read_caps()?;
                    }
                    if mask & 0x08 != 0 {
                        state.focus = self.read_focus()?;
                    }
                    push_decide_step(&mut steps, state);
                }
                TAG_REPEAT => {
                    let count = usize::try_from(self.read_varint()?).ok()?;
                    let state = active.as_ref()?;
                    let remaining = MAX_DECODE_STEPS.saturating_sub(steps.len());
                    if count > remaining {
                        return None;
                    }
                    let per_step_bytes = estimate_state_str_bytes(state).max(16);
                    let total_bytes = count.checked_mul(per_step_bytes)?;
                    self.charge_bytes(total_bytes)?;
                    for _ in 0..count {
                        push_decide_step(&mut steps, state);
                    }
                }
                TAG_REPORT => {
                    if steps.len() >= MAX_DECODE_STEPS {
                        return None;
                    }
                    let actuator = self.read_str()?;
                    let unit_cost = self.read_finite_f64()?;
                    let weight = self.read_opt_non_neg_f64()?;
                    steps.push(Step::Report {
                        actuator,
                        unit_cost,
                        weight,
                    });
                }
                TAG_SETTLE => {
                    if steps.len() >= MAX_DECODE_STEPS {
                        return None;
                    }
                    let claim = self.read_str()?;
                    let realized = self.read_finite_f64()?;
                    let weight = self.read_opt_non_neg_f64()?;
                    steps.push(Step::Settle {
                        claim,
                        realized,
                        weight,
                    });
                }
                TAG_MEASURE => {
                    if steps.len() >= MAX_DECODE_STEPS {
                        return None;
                    }
                    let actuator = self.read_str()?;
                    let resource = self.read_str()?;
                    let induced = self.read_finite_f64()?;
                    let weight = self.read_opt_non_neg_f64()?;
                    steps.push(Step::Measure {
                        actuator,
                        resource,
                        induced,
                        weight,
                    });
                }
                TAG_RETIRE => {
                    if steps.len() >= MAX_DECODE_STEPS {
                        return None;
                    }
                    let claim = self.read_str()?;
                    steps.push(Step::Retire { claim });
                }
                _ => return None,
            }
        }
        Some(Log::from_steps(steps))
    }

    fn read_u8(&mut self) -> Option<u8> {
        let (&b, tail) = self.rest.split_first()?;
        self.rest = tail;
        Some(b)
    }

    fn read_varint(&mut self) -> Option<u64> {
        let mut out = 0u64;
        let mut shift = 0u32;
        for i in 0..10 {
            let b = self.read_u8()?;
            if i == 9 && b > 1 {
                return None;
            }
            out |= ((b & 0x7f) as u64) << shift;
            if b & 0x80 == 0 {
                return Some(out);
            }
            shift += 7;
        }
        None
    }

    fn read_f64(&mut self) -> Option<f64> {
        if self.rest.len() < 8 {
            return None;
        }
        let (raw, tail) = self.rest.split_at(8);
        self.rest = tail;
        Some(f64::from_le_bytes(raw.try_into().ok()?))
    }

    fn read_finite_f64(&mut self) -> Option<f64> {
        let v = self.read_f64()?;
        v.is_finite().then_some(v)
    }

    fn read_opt_f64(&mut self) -> Option<Option<f64>> {
        match self.read_u8()? {
            0 => Some(None),
            1 => Some(Some(self.read_f64()?)),
            _ => None,
        }
    }

    fn read_opt_non_neg_f64(&mut self) -> Option<Option<f64>> {
        match self.read_opt_f64()? {
            None => Some(None),
            Some(v) if v.is_finite() && v >= 0.0 => Some(Some(v)),
            Some(_) => None,
        }
    }

    fn read_qty(&mut self) -> Option<Quantity> {
        match self.read_u8()? {
            0 => Some(Quantity::absent()),
            1 => Some(Quantity::measured(self.read_f64()?)),
            2 => Some(Quantity::derived(self.read_f64()?)),
            3 => Some(Quantity::measured(0.0)),
            4 => Some(Quantity::derived(0.0)),
            5 => Some(Quantity::measured(1.0)),
            6 => Some(Quantity::derived(1.0)),
            _ => None,
        }
    }

    fn read_str(&mut self) -> Option<String> {
        let idx = usize::try_from(self.read_varint()?).ok()?;
        let s = self.dict.get(idx)?;
        let len = s.len().max(1);
        let cloned = s.clone();
        self.charge_bytes(len)?;
        Some(cloned)
    }

    fn read_obs(&mut self) -> Option<Vec<Observation>> {
        let n = usize::try_from(self.read_varint()?).ok()?;
        if n > MAX_DECODE_ITEMS_PER_FRAME {
            return None;
        }
        let mut out = Vec::with_capacity(n.min(256));
        for _ in 0..n {
            out.push(Observation {
                resource: self.read_str()?,
                pressure: self.read_qty()?,
                capacity: self.read_opt_non_neg_f64()?,
                weight: self.read_opt_f64()?,
                burstiness: self.read_opt_non_neg_f64()?,
            });
        }
        Some(out)
    }

    fn read_claims(&mut self) -> Option<Vec<Claim>> {
        let n = usize::try_from(self.read_varint()?).ok()?;
        if n > MAX_DECODE_ITEMS_PER_FRAME {
            return None;
        }
        let mut out = Vec::with_capacity(n.min(256));
        for _ in 0..n {
            let mut claim = Claim::named(self.read_str()?);
            if self.rest.len() < 2 {
                return None;
            }
            let (m_bytes, tail) = self.rest.split_at(2);
            self.rest = tail;
            let mask = u16::from_le_bytes([m_bytes[0], m_bytes[1]]);
            if mask & (1 << 0) != 0 {
                claim.visibility = self.read_qty()?;
            }
            if mask & (1 << 1) != 0 {
                claim.deadline = self.read_qty()?;
            }
            if mask & (1 << 2) != 0 {
                claim.freshness_risk = self.read_qty()?;
            }
            if mask & (1 << 3) != 0 {
                claim.future_saving = self.read_qty()?;
            }
            if mask & (1 << 4) != 0 {
                claim.breadth = self.read_qty()?;
            }
            if mask & (1 << 5) != 0 {
                claim.cost = self.read_qty()?;
            }
            if mask & (1 << 6) != 0 {
                claim.reusability = self.read_qty()?;
            }
            if mask & (1 << 7) != 0 {
                claim.cancelability = self.read_qty()?;
            }
            if mask & (1 << 8) != 0 {
                claim.dependency = self.read_qty()?;
            }
            if mask & (1 << 9) != 0 {
                claim.join = Join::All;
            }
            if mask & (1 << 10) != 0 {
                let na = usize::try_from(self.read_varint()?).ok()?;
                if na > MAX_DECODE_ITEMS_PER_FRAME {
                    return None;
                }
                for _ in 0..na {
                    let act = self.read_str()?;
                    if !claim.actuators.contains(&act) {
                        claim.actuators.push(act);
                    }
                }
            }
            if mask & (1 << 11) != 0 {
                let nf = usize::try_from(self.read_varint()?).ok()?;
                if nf > MAX_DECODE_ITEMS_PER_FRAME {
                    return None;
                }
                for _ in 0..nf {
                    let dep = self.read_str()?;
                    if !claim.after.contains(&dep) {
                        claim.after.push(dep);
                    }
                }
            }
            if mask & (1 << 12) != 0 {
                claim.slo_budget_ns = self.read_qty()?;
            }
            out.push(claim);
        }
        Some(out)
    }

    fn read_caps(&mut self) -> Option<Vec<Cap>> {
        let n = usize::try_from(self.read_varint()?).ok()?;
        if n > MAX_DECODE_ITEMS_PER_FRAME {
            return None;
        }
        let mut out = Vec::with_capacity(n.min(256));
        for _ in 0..n {
            let id = self.read_str()?;
            let actuator = self.read_str()?;
            let max_effort = self.read_finite_f64()?;
            if max_effort < 0.0 {
                return None;
            }
            out.push(Cap {
                id,
                actuator,
                max_effort,
            });
        }
        Some(out)
    }

    fn read_focus(&mut self) -> Option<Option<Focus>> {
        match self.read_u8()? {
            0 => Some(None),
            1 => Some(Some(Focus {
                actuator: None,
                debt: self.read_qty()?,
            })),
            2 => Some(Some(Focus {
                actuator: Some(self.read_str()?),
                debt: self.read_qty()?,
            })),
            _ => None,
        }
    }
}

fn write_varint(buf: &mut Vec<u8>, mut v: u64) {
    loop {
        let mut byte = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            byte |= 0x80;
            buf.push(byte);
        } else {
            buf.push(byte);
            break;
        }
    }
}

fn write_f64(buf: &mut Vec<u8>, v: f64) {
    buf.extend_from_slice(&v.to_le_bytes());
}

fn write_opt_f64(buf: &mut Vec<u8>, v: Option<f64>) {
    match v {
        None => buf.push(0),
        Some(val) => {
            buf.push(1);
            write_f64(buf, val);
        }
    }
}

fn write_qty(buf: &mut Vec<u8>, q: Quantity) {
    match (q.provenance(), q.get()) {
        (Provenance::Measured, Some(v)) if v.to_bits() == 0.0_f64.to_bits() => buf.push(3),
        (Provenance::Derived, Some(v)) if v.to_bits() == 0.0_f64.to_bits() => buf.push(4),
        (Provenance::Measured, Some(v)) if v.to_bits() == 1.0_f64.to_bits() => buf.push(5),
        (Provenance::Derived, Some(v)) if v.to_bits() == 1.0_f64.to_bits() => buf.push(6),
        (Provenance::Measured, Some(v)) => {
            buf.push(1);
            write_f64(buf, v);
        }
        (Provenance::Derived, Some(v)) => {
            buf.push(2);
            write_f64(buf, v);
        }
        _ => buf.push(0),
    }
}

fn estimate_state_str_bytes(state: &DecideState) -> usize {
    let mut total = 0usize;
    for o in &state.observations {
        total = total.saturating_add(o.resource.len().max(8));
    }
    for c in &state.claims {
        total = total.saturating_add(c.id.len().max(8));
        for a in &c.actuators {
            total = total.saturating_add(a.len().max(8));
        }
        for d in &c.after {
            total = total.saturating_add(d.len().max(8));
        }
    }
    for cap in &state.caps {
        total = total
            .saturating_add(cap.id.len().max(8))
            .saturating_add(cap.actuator.len().max(8));
    }
    if let Some(f) = &state.focus
        && let Some(a) = &f.actuator
    {
        total = total.saturating_add(a.len().max(8));
    }
    total
}

fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::Governor;
    use crate::world::Actuator;

    #[test]
    fn compact_delta_rle_round_trips_and_crushes_calm_log_size() {
        let actuators = [
            Actuator::new("search", "cpu", 1.0, 0.5),
            Actuator::new("bigram_index", "cpu", 0.5, 1.0),
        ];
        let mut log = Log::new();
        let calm = [
            Observation::measured("cpu", 0.0).capacity(8.0),
            Observation::measured("memory", 0.25).capacity(64.0),
        ];
        let claims = [
            Claim::named("live_query").visibility(2.0).on("search"),
            Claim::named("prewarm")
                .future_saving(3.0)
                .reusability(4.0)
                .on("bigram_index"),
        ];
        for _ in 0..200 {
            log.decide(&calm, &claims, &[]);
        }
        log.report("search", 0.2);
        log.decide_focus(
            &[Observation::measured("cpu", 2.0).capacity(8.0)],
            &claims,
            &[Cap::new("c0", "bigram_index", 0.5)],
            Some(&Focus::on("search", 1.5)),
        );

        let ascii = log.encode();
        let compact = log.encode_compact();
        assert!(
            compact.len() * 20 < ascii.len(),
            "compact={}B ascii={}B",
            compact.len(),
            ascii.len()
        );

        let decoded = Log::decode_compact(&compact).expect("decode compact");
        assert_eq!(decoded, log);

        let mut g1 = Governor::new(actuators.clone());
        let mut g2 = Governor::new(actuators);
        assert_eq!(log.replay(&mut g1), decoded.replay(&mut g2));
    }

    #[test]
    fn flight_recorder_ring_buffer_stays_bounded_and_triggers_incidents() {
        let mut rec = FlightRecorder::new(FlightConfig {
            max_frames: 12,
            keyframe_interval: 4,
            pressure_deadband: 0.02,
            effort_swing_trigger: 0.25,
            max_incidents: 8,
        });
        let act = [Actuator::new("w", "cpu", 1.0, 0.0)];
        let mut gov = Governor::new(act.clone());
        let claims = [Claim::named("q").visibility(2.0).on("w")];

        // 50 noisy calm ticks within deadband coalesce into tiny ring buffer.
        for i in 0..50 {
            let p = if i % 2 == 0 { 0.0 } else { 0.01 };
            let obs = [Observation::measured("cpu", p).capacity(8.0)];
            let d = gov.decide(&obs, &claims, &[]);
            rec.record_decide(&obs, &claims, &[], None, &d);
        }
        assert!(rec.frame_count() <= 12);
        assert_eq!(rec.total_ticks(), 50);

        // Spike triggers an incident.
        let spike = [Observation::measured("cpu", 0.0).capacity(8.0)];
        let focus = Focus::outside(2.0);
        let d_inc = gov.decide_focus(&spike, &claims, &[], Some(&focus));
        let inc = rec
            .record_decide(&spike, &claims, &[], Some(&focus), &d_inc)
            .expect("focus debt incident");
        assert_eq!(inc.kind, IncidentKind::FocusDebt);

        let bin = rec.encode_binary();
        let log = Log::decode_compact(&bin).expect("decode ring buffer");
        assert!(!log.is_empty());
        assert!(rec.summary_json().contains("FocusDebt"));
    }
}
