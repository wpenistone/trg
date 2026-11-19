# TRG

Task and resource governor, OS runtime adapter, paired benchmark harness, and C/Bun FFI bindings.

## Crates

- `crates/trg`: deterministic, zero-dependency solver (`Governor`, `Router`, `Meter`, `TailTracker`, `Trajectory`, `UslModel`, `Policy`, `Budget`, `FlightRecorder`).
- `crates/trg-host`: OS runtime (`Host`, `Span`, `HostConfig`, hardware topology/bandwidth probes, TTL-cached OS/energy/thermal sensors, 4-tier thread QoS via `QosGuard`, 4 KiB memory-mapped `PeerMesh`, `Reclaimable`, `ConcurrencyGate`, `Pacer`, `Host::par_chunks`, runtime-agnostic async `Future`s).
- `crates/trg-bench` (`trg` CLI): paired A/B benchmark runner (`shell`, `stdio_json`, in-process `SubjectAdapter`) with latency/RSS/CPU/energy/contention gates, load actors, `trg diagnose`, single-tenant HTTP worker, and JSON-RPC 2.0 MCP server.
- `crates/trg-ffi` + `bindings/bun`: C99 ABI (`trg.h`, `cdylib`/`staticlib`) and Bun FFI wrapper (`@trg-rs/bun`).

## Commands

```bash
cargo test --workspace
cargo run -p trg-bench --bin trg -- doctor
cargo run --release -p trg-bench --example paired_ab
cargo build -p trg-ffi && (cd bindings/bun && bun test)
```

## License

MIT
