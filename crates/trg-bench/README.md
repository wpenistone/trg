# trg-bench (`trg`)

Trustworthy paired benchmarking, contention stress testing, bare-metal slave workers, and an MCP server — built on `trg` and `trg-host`.

## Why it exists

Coding agents and developers routinely chase thermal noise or silently regress correctness, memory, or p95 tail latency when optimizing real applications (OpenCode, `fff`, Rust crates, Bun/TS apps, Go/Python services). `trg` gives humans and agents a single trustworthy oracle:

* **Pluggable subjects (any language)**:
  * `shell` — zero-code CLI command benchmarking (hashes stdout with SHA-256)
  * `stdio_json` — persistent NDJSON child driver (zero spawn overhead; ideal for Bun/OpenCode, Python, Go, Rust)
  * `SubjectAdapter` — embeddable in-process Rust trait for microsecond libraries
* **Anti-noise & anti-cheating by construction**:
  * Interleaved paired A/B (`ABBA`) execution + deterministic bootstrap 95% CI + `MAD` noise gate
  * Hard correctness digest gates (`inadmissible` on output drift), RSS/p95 ceilings, and hardware comparability checks (`incomparable`)
  * Honest exterior OS sensors shared from `trg-host`
* **Contention wind tunnel**: Controlled CPU/memory/IO interference load actors (`resilience` suite) to prove `governor`-controlled apps stay responsive when the host is busy
* **Closed loop with `governor`**: Exports verified `calibration.txt` directly consumable by `trg_host::HostConfig::calibration_path(...)`, and decodes compact binary `.trgl` `FlightRecorder` dumps
* **Dedicated bare-metal slave workers**: `trg worker --listen 0.0.0.0:7700` runs strictly single-tenant queued jobs + reproducible Linux tuning scripts in [`deploy/`](deploy/)
* **Native Agent MCP server**: Add `{"command": "trg", "args": ["mcp"]}` to any coding agent for typed `bench_doctor`, `bench_init`, `bench_baseline`, `bench_screen`, `bench_confirm`, `bench_resilience`, `bench_inspect_flight`, and `bench_history` tools.

## Quickstart

```bash
trg init              # auto-detects Rust / Bun (OpenCode) / Go / Python
trg doctor            # check sensors, hardware profile, power & git state
trg baseline          # lock baseline & correctness digests
trg screen            # fast paired feedback
trg confirm --remote http://lab-box:7700
trg resilience        # test under real CPU/RAM/IO contention
```
