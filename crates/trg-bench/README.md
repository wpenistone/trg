# trg-bench (`trg`)

Paired A/B benchmark runner, contention load generator, single-tenant HTTP worker, and JSON-RPC 2.0 MCP server.

## Capabilities

- Environment fingerprinting (`trg doctor`): records OS, arch, core topology, LLC size, memory bandwidth/latency, fork-join latency, AC power state, and git SHA/dirty status.
- Interleaved ABBA paired A/B (`trg baseline`, `trg screen`, `trg confirm`): block-bootstrap 95% confidence intervals for p50 and p95, p99 reporting at `n >= 100`, paired deltas for RSS, CPU, energy (J/op), and major page faults, plus SHA-256 digest checks on every iteration.
- Contention suites (`trg resilience`): runs subjects alongside isolated CPU, LLC/DRAM streaming, and disk write/fsync load processes and checks `busy_p95 / quiet_p95`.
- Diagnosis (`trg diagnose`, `trg inspect-flight`): correlates latency tails, sensor deltas, thermal drift, and `.trgl` traces into structured `Finding` records.
- Language-agnostic adapters: `shell` commands, persistent `stdio_json` drivers (Rust, Bun/TS, Python, Go), and in-process `SubjectAdapter`.
- Remote workers (`trg worker`) and MCP server (`trg mcp`).

## Commands

```bash
trg doctor
trg init --project my_app --lang rust
trg baseline
trg screen
trg confirm
trg resilience
trg diagnose --flight .trg/incidents/incident-1.trgl
trg worker --bind 127.0.0.1:7878 --token <secret>
trg mcp
```
