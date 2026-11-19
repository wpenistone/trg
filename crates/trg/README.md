# trg

Deterministic task and resource governor, OS runtime, and paired benchmark harness.

## Crates

- `trg`: zero-dependency solver (`Governor`, `Router`, `Meter`, `TailTracker`, `Trajectory`, `UslModel`, `Policy`, `Budget`, `Reason`, `FlightRecorder`).
- `trg-host`: OS runtime (`Host`, `Span`, `HostConfig`) re-exporting `Policy`, `Budget`, `Reason`, `Claim`, `Actuator`, `Cap`, `Focus`, and `Decision`.
- `trg-bench`: CLI (`trg`) for paired A/B benchmarking (`baseline`, `screen`, `confirm`, `resilience`, `diagnose`, `inspect-flight`, `worker`, `mcp`).

## Usage

### Runtime (`trg-host`)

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

let threads = host.run(
    Task::interactive("search", "query", 1_000)
        .slo(Duration::from_millis(16))
        .work_class(WorkClass::MemoryBandwidth),
    |ctx| ctx.threads,
);

let items: Vec<u64> = (0..4_096).collect();
host.par_chunks(Task::background("indexer", "hash", items.len()), &items, |chunk, tok| {
    if tok.should_yield() {
        return;
    }
    let _sum: u64 = chunk.iter().sum();
});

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

### Controls

- `DecisionTrace` / `Reason`: per-dispatch record of active constraints (`CapBound`, `StockBound`, `FocusCut`, `HighPrice`, `SloPressure`, `ChurnDamped`).
- `Reclaimable` + `Budget::max_memory_bytes`: trims registered caches when available memory falls below `reserve_geometric + Trajectory::braking_distance`.
- `PeerMesh`: 4 KiB memory-mapped 64-slot atomic seqlock table sharing focus, memory-critical flag, reclaimable bytes, and thread/memory demand across processes.
- `ConcurrencyGate`, `Pacer`, `TrackingAlloc`: permit ceiling (sync and `acquire_async`), interruptible effort-scaled sleep, and per-thread net/gross allocation counters.

### Equations

- Queueing resources (`cpu`, `memory`, `io`): $p_r = B_r(2\rho_r + \rho_r^2 + \sigma_{\rho,r}^2) + \sigma_{\rho,r} + \bar{c}_r + \sigma_{c,r}$ with scarcity clamped to `MAX_SCARCITY_PRESSURE`; `power` uses linear pricing from watts, thermal headroom, battery discharge, and DVFS ratio.
- Stock allocation: KKT primal-dual solve over shared finite stocks, signed relief couplings, and in-KKT `Focus` constraints, publishing continuous multipliers $\lambda_r \ge 0$ (`Decision::shadow_prices`) with Nyquist damping (`min_stable_churn`).
- Thread sizing: $\min(\text{work\_class\_cap}, \lfloor\sqrt{W / c_{\text{fj}}}\rfloor, \lfloor\sqrt{(1-\alpha)/\beta}\rfloor)$ using per-op RLS USL parameters $(\alpha, \beta)$.
- Tail SLO and filtering: Robbins-Monro `TailTracker` (`p95`, `p99`, `cvar95`) feeds `Claim::slo`; `Belief` uses Huber capping (`MAD * 1.2533`) and bounded two-sided CUSUM resets.
- Routing: minimizes $\mu_t \ln \mathrm{CVaR}_{95}(T(N)) + \sum_r w_r p_{\text{eff},r} \ln L_r(N) + \text{fault} + \text{switch} - \beta \sigma_{\text{LinLCB}}$ with online 3-parameter RLS $T(N) = \theta_0 + \theta_1 N + \theta_2 N \ln N$.
