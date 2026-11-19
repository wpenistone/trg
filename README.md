# TRG — Task & Resource Governor

A standalone, physics-grounded adaptive task & resource runtime paired with a multi-objective benchmarking oracle.

## Workspace Crates

* **`crates/trg`** — Zero-dependency deterministic control core: smooth proximal KKT primal-dual water-filling with signed relief & in-KKT `Focus`, M/G/1 Pigouvian congestion pricing, Huber-Minimax + Page–Hinkley CUSUM filtering, $O(1)$ quantile/CVaR tail-latency SLOs, $\alpha\text{-}\beta\text{-}\gamma$ kinematic memory braking, online Universal Scalability Law (USL), IIA-invariant contextual log-space `Router`, and compact `.trgl` `FlightRecorder`.
* **`crates/trg-host`** — Unified `Host` + `Span` runtime with self-calibrating Roofline hardware probes, TTL-cached cross-platform OS/energy/thermal sensors, safe 4-tier hybrid P/E-core QoS (`Interactive`, `Normal`, `Efficient`, `Idle`) via `QosGuard`, lock-free 4 KiB `mmap` seqlock `PeerMesh`, proactive `Reclaimable` memory trimming, `Host::par_chunks`, runtime-agnostic `async` support (`YieldToken::yielded`, `ConcurrencyGate::acquire_async`, poll-scoped `QosFuture`, `Host::run_async`), and live `Policy`/`Budget` enforcement.
* **`crates/trg-bench`** (`trg` CLI) — Language-agnostic paired A/B benchmarking (`shell`, `stdio_json`, and in-process `SubjectAdapter`) with multi-objective RSS/CPU/Joules-per-op/p99/contention gates, realistic contention load actors, `trg diagnose` (correlating `.trgl` flight traces + sensor deltas), single-tenant HTTP workers, and a JSON-RPC 2.0 MCP server.
* **`crates/trg-ffi`** + **`bindings/bun/`** — Thin C99 ABI (`trg.h`, `cdylib`/`staticlib`) and zero-dependency Bun FFI wrapper (`@trg-rs/bun`).

## Quick Start

```bash
# Run all Rust tests across trg, trg-host, trg-bench, trg-ffi
cargo test --workspace

# Inspect host hardware topology & readiness
cargo run -p trg-bench --bin trg -- doctor

# Run the live-silicon Ungoverned vs TRG-Governed paired showdown
cargo run --release -p trg-bench --example governed_showdown

# Build the C/FFI library and run Bun FFI tests
cargo build -p trg-ffi
cd bindings/bun && bun test
```

## License

MIT
