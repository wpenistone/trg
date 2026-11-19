# TRG — Task & Resource Governor (`trg`, `trg-host`, `trg-bench`)

A standalone adaptive task & resource runtime paired with trustworthy multi-objective benchmarking and root-cause diagnosis.

* **`trg`** — Pure, deterministic, zero-dependency control kernel with `Policy`/`Budget` intent, CVaR95 tail-latency SLOs, online Universal Scalability Law (`UslModel`), IIA-invariant log-space contextual routing, smooth proximal KKT primal-dual allocation, α-β-γ trajectory braking, structured causal `Reason`s, and compact binary `.trgl` `FlightRecorder` logs.
* **`trg-host`** — Single-crate Tier-1 runtime (`Host` + `Span` + `HostConfig`), self-calibrating hardware topology profiler with Roofline `WorkClass` caps, kernel run-delay/DVFS/energy/thermal OS sensors, lock-free `mmap` cross-process `PeerMesh`, `Host::par_chunks`, proactive `Reclaimable` memory trimmers, `ArtifactSlot`, causal `DecisionTrace` hooks, and idle-slack harvesting.
* **`trg-bench` (`trg` CLI)** — Multi-objective paired A/B benchmarking (`shell`, `stdio_json` for Bun/OpenCode/Python/Go/Rust, and in-process `SubjectAdapter`), contention load actors, `trg diagnose` root-cause correlation with `.trgl` flight traces, bare-metal single-tenant HTTP workers, and a built-in JSON-RPC 2.0 MCP server for coding agents.

## Three Tiers of Adoption

### Tier 1 — Intent-First Adaptive Runtime (`trg-host` only)

Depend only on `trg-host` — `Host`, `Policy`, `PolicyPreset`, `Budget`, `Task`, `WorkClass`, `Span`, `Reason`, and `DecisionTrace` are all re-exported from one surface:

```rust
use std::time::Duration;
use trg_host::{Budget, Claim, HostConfig, Policy, PolicyPreset, SpeculativeJob, Task, WorkClass, WorkStep};

let host = HostConfig::new()
    .fast_startup()
    .policy(
        Policy::from_preset(PolicyPreset::Interactive)
            .with_budget(Budget::new().p95_ns(16_000_000.0).max_memory_bytes(512 << 20)),
    )
    .peer_mesh("my_app")
    .calibration_path(".trg/calibration.txt")
    .auto_save_calibration(true)
    .build([]);

// Interactive work with CVaR tail-latency SLO and roofline WorkClass preempts background slack.
let threads = host.run(
    Task::interactive("search", "query", 1_000)
        .slo(Duration::from_millis(16))
        .work_class(WorkClass::MemoryBandwidth),
    |ctx| ctx.threads,
);

// Governed parallel chunking propagates threads, OS QoS, and YieldToken across workers.
let items: Vec<u64> = (0..4_096).collect();
host.par_chunks(Task::background("indexer", "hash", items.len()), &items, |chunk, tok| {
    if tok.should_yield() {
        return;
    }
    let _sum: u64 = chunk.iter().sum();
});

// Opportunistic pre-warming runs only during idle slack with wait-age anti-starvation.
host.submit_speculative(SpeculativeJob::new(
    "prewarm_index",
    Claim::named("prewarm_index").future_saving(4.0).reusability(3.0).cancelability(1.0),
    |token| {
        if token.should_yield() {
            return WorkStep::More { completed_units: 0 };
        }
        WorkStep::Done { completed_units: 100 }
    },
));
let _worker = host.spawn_slack_worker(Duration::from_millis(20));
```

### Tier 2 — Active Enforcement & Causal Observability

* **`DecisionTrace` & `Reason`**: Every `RunContext::reasons` and `HostConfig::on_trace(...)` callback explains *why* effort, threads, or QoS changed (`CapBound`, `StockBound`, `FocusCut`, `HighPrice`, `SloPressure`, `ChurnDamped`).
* **`Reclaimable` & `Budget::max_memory_bytes`**: Resident caches trim proactively ahead of memory cliffs via α-β-γ `Trajectory` braking distance and hard process memory caps.
* **`PeerMesh`**: Zero-daemon 4 KiB `mmap` seqlock table propagating focus, memory criticality, reclaimable bytes, and active thread/memory demand across processes with zero hot-path syscalls.
* **`ConcurrencyGate`, `Pacer`, `TrackingAlloc`**: Dynamic permit ceilings, effort-scaled interruptible sleeps, and exact net/gross per-thread allocation attribution.

### Tier 3 — Headless Deterministic Kernel & Closed-Loop Verification (`trg`, `trg-bench`)

* Use `trg::Governor`, `Router`, `Meter`, `UslModel`, `Trajectory`, and `FlightRecorder` directly without OS sensors for reproducible simulations and replayable `.trgl` traces.
* Close the loop with `trg baseline` / `trg screen` / `trg confirm` / `trg resilience` / `trg diagnose` (or MCP `bench_*` tools): paired baseline+candidate exterior sensors (p50/p95/p99, RSS, CPU, Joules/op, Watts, major page faults, contention degradation ratio) + `.trgl` flight-trace root-cause analysis + verified calibration export back into `trg-host`.

## Mathematical Foundation

* **Dimensionless M/G/1 Congestion & Linear Power Pricing**: Queueing resources (`cpu`, `memory`, `io`) pay Jensen-corrected Pigouvian congestion $p_r = B_r(2\rho_r + \rho_r^2 + \sigma_{\rho,r}^2) + \sigma_{\rho,r} + \bar{c}_r + \sigma_{c,r}$ with dimensionless scarcity clamping; `power` uses linear pricing backed by watts, thermal headroom, battery discharge, and DVFS state.
* **Unified Smooth Proximal KKT & In-KKT Focus**: Shared stocks, signed relief couplings, and interactive focus cuts solve jointly with continuous Lagrange multipliers $\lambda_r \ge 0$ and adaptive Nyquist damping (`min_stable_churn`).
* **Online Universal Scalability Law (USL) & Roofline Caps**: Per-operation RLS fits contention $\alpha$ and coherency $\beta$ to bound threads at $\lfloor\sqrt{(1-\alpha)/\beta}\rfloor$ alongside `WorkClass` hardware ceilings and Amdahl fork-join bounds.
* **CVaR95 Tail-Latency SLOs & Huber-CUSUM Filtering**: `TailTracker` derives quantile/CVaR SLO pressure directly into `Claim::slo`; `Belief` applies exact Gaussian `MAD_TO_SIGMA` scaling, bounded CUSUM regime resets, and rate-invariant `decide_dt` folding.
* **IIA-Invariant Log-Space Contextual Routing**: `Router::choose_with_policy` minimizes $\mu_t \ln \mathrm{CVaR}_{95}(T(N)) + \sum_r w_r p_{\text{eff},r} \ln L_r(N) + \text{fault} + \text{switch} - \beta \sigma_{\text{LinLCB}}$ with online 3-parameter RLS sizing $T(N) = \theta_0 + \theta_1 N + \theta_2 N \ln N$ and Race-to-Sleep static-power-aware OS QoS tiers (`Interactive`, `Normal`, `Efficient`, `Idle`).
