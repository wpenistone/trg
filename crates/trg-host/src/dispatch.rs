use std::fmt;
use std::time::Duration;

use trg::{Claim, Decision, Reason, Release};

use crate::hardware::WorkClass;
use crate::qos::PriorityClass;

/// Declarative work descriptor for zero-boilerplate governed execution.
#[derive(Clone, Debug)]
pub struct Task {
    /// Target actuator ID (auto-registered on first use if absent).
    pub actuator: String,
    /// Operation or router group name.
    pub op: String,
    /// Number of work units (items, files, bytes, or `1` for scalar tasks).
    pub units: usize,
    /// Underlying governor claim synthesized for this task.
    pub claim: Claim,
    /// Default switch resistance applied to auto-registered path variants.
    pub switch_cost: f64,
    /// `true` when this task is interactive and should preempt background slack work.
    pub is_interactive: bool,
    /// Optional explicit OS priority override; `None` enables closed-loop dynamic QoS routing.
    pub qos: Option<PriorityClass>,
    /// Optional latency SLO ceiling auto-fed from observed operation tail latency.
    pub slo: Option<Duration>,
    /// Roofline workload class bounding hardware thread count.
    pub work_class: WorkClass,
}

impl Task {
    /// Describe user-visible interactive work over `units` items.
    pub fn interactive(actuator: impl Into<String>, op: impl Into<String>, units: usize) -> Self {
        let actuator = actuator.into();
        let op = op.into();
        let claim = Claim::named(&op).visibility(1.0).on(&actuator);
        Self {
            actuator,
            op,
            units: units.max(1),
            claim,
            switch_cost: 0.5,
            is_interactive: true,
            qos: None,
            slo: None,
            work_class: WorkClass::Compute,
        }
    }

    /// Describe deferrable, cancelable background work over `units` items.
    pub fn background(actuator: impl Into<String>, op: impl Into<String>, units: usize) -> Self {
        let actuator = actuator.into();
        let op = op.into();
        let claim = Claim::named(&op)
            .future_saving(1.0)
            .cancelability(1.0)
            .on(&actuator);
        Self {
            actuator,
            op,
            units: units.max(1),
            claim,
            switch_cost: 0.5,
            is_interactive: false,
            qos: None,
            slo: None,
            work_class: WorkClass::Compute,
        }
    }

    /// Pin an explicit OS [`PriorityClass`] instead of closed-loop adaptive QoS routing.
    pub fn qos(mut self, class: PriorityClass) -> Self {
        self.qos = Some(class);
        self
    }

    /// Attach a declarative latency SLO ceiling driven automatically by observed tail latency.
    pub fn slo(mut self, budget: Duration) -> Self {
        if !budget.is_zero() {
            self.slo = Some(budget);
            self.claim = self.claim.slo(budget.as_nanos() as f64);
        }
        self
    }

    /// Set the roofline [`WorkClass`] bounding this task's hardware thread ceiling.
    pub fn work_class(mut self, class: WorkClass) -> Self {
        self.work_class = class;
        self
    }

    /// Attach a latency budget deadline (`predicted_ns` over `budget_ns`) to this task.
    pub fn deadline_ns(mut self, predicted_ns: f64, budget_ns: f64) -> Self {
        self.claim = self.claim.deadline_from_budget(predicted_ns, budget_ns);
        self
    }

    /// Set the mode-switch resistance for multi-path execution.
    pub fn switch_cost(mut self, cost: f64) -> Self {
        if cost.is_finite() && cost >= 0.0 {
            self.switch_cost = cost;
        }
        self
    }

    /// Override the underlying [`Claim`] while keeping actuator routing attached.
    pub fn with_claim(mut self, claim: Claim) -> Self {
        self.claim = claim.on(&self.actuator);
        self
    }
}

/// Structured causal summary emitted for every governed dispatch.
#[derive(Clone, Debug, PartialEq)]
pub struct DecisionTrace {
    /// Target actuator ID.
    pub actuator: String,
    /// Operation or router group name.
    pub op: String,
    /// Chosen execution variant (or operation name for single-path tasks).
    pub variant: String,
    /// Continuous effort issued by the solver.
    pub effort: f64,
    /// Quantized worker thread count granted after hardware/USL/Amdahl bounds.
    pub threads: usize,
    /// Effective hardware + USL thread ceiling before effort quantization.
    pub thread_cap: usize,
    /// OS priority tier applied to this execution.
    pub qos: PriorityClass,
    /// `true` when multi-path routing switched variants on this dispatch.
    pub switched: bool,
    /// Structured solver reasons explaining the issued effort.
    pub reasons: Vec<Reason>,
}

impl fmt::Display for DecisionTrace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{}::{} [{}] effort={:.3} threads={}/{} qos={}",
            self.actuator,
            self.op,
            self.variant,
            self.effort,
            self.threads,
            self.thread_cap,
            self.qos.as_str()
        )?;
        if self.switched {
            write!(f, " switched")?;
        }
        if !self.reasons.is_empty() {
            write!(f, " reasons=[")?;
            for (idx, reason) in self.reasons.iter().enumerate() {
                if idx > 0 {
                    write!(f, "; ")?;
                }
                write!(f, "{reason}")?;
            }
            write!(f, "]")?;
        }
        Ok(())
    }
}

/// Live execution parameters passed into a governed closure by [`crate::Host`].
#[derive(Clone, Debug)]
pub struct RunContext {
    /// Selected variant name (or operation name for single-path execution).
    pub variant: String,
    /// Continuous effort issued to the actuator.
    pub effort: f64,
    /// Quantized worker thread count bounded by hardware, USL, and Amdahl ceilings.
    pub threads: usize,
    /// Number of work units being processed.
    pub units: usize,
    /// `true` if a multi-path router switched variants on this invocation.
    pub switched: bool,
    /// OS priority tier selected for this execution (applied automatically via [`crate::QosGuard`]).
    pub qos: PriorityClass,
    /// Structured solver reasons explaining this dispatch's effort allocation.
    pub reasons: Vec<Reason>,
    /// Full solver decision for this tick.
    pub decision: Decision,
}

impl RunContext {
    /// Project issued effort onto a byte budget of `unit_bytes` per unit.
    pub fn budget_bytes(&self, unit_bytes: usize) -> usize {
        effort_release(self.effort).budget_bytes(unit_bytes)
    }

    /// Scale a base cooldown interval inversely by issued effort.
    pub fn cooldown(&self, base_interval: Duration) -> Duration {
        effort_release(self.effort).cooldown(base_interval)
    }

    /// Adaptive batch size for items of `item_bytes`, keeping worker balance and yield granularity.
    pub fn chunk_units(&self, item_bytes: usize) -> usize {
        let base = crate::hardware::HardwareProfile::current().chunk_units(item_bytes);
        let units = self.units.max(1);
        let per_worker = units.div_ceil(self.threads.max(1)).max(1);
        let target = if self.effort.is_finite() && self.effort > 0.0 && self.effort < 1.0 {
            ((base as f64) * self.effort).round() as usize
        } else {
            base.min(per_worker)
        };
        target.clamp(1, units)
    }
}

/// Named closure entry for [`crate::Host::run_paths`].
pub type PathEntry<'a, R> = (&'a str, &'a mut dyn FnMut(&RunContext) -> R);

/// Dispatch interchangeable fast-vs-frugal closures under [`crate::Host`] governance.
#[macro_export]
macro_rules! govern_paths {
    ($host:expr, $task:expr, $( $name:expr => $body:expr ),+ $(,)?) => {{
        $host.run_paths(
            $task,
            &mut [
                $(
                    ($name, &mut $body),
                )+
            ],
        )
    }};
}

pub(crate) fn effort_release(effort: f64) -> Release {
    Release {
        actuator: String::new(),
        baseline: 0.0,
        churn: 0.0,
        previous: effort,
        target: effort,
        effort,
        bound_by: Vec::new(),
        price: None,
        appetite: None,
        unbought: None,
    }
}
