# AI Swarm Refactor / Perf Workflow

Incremental workflow for agent-managed fixes, data-structure refactors and
performance work. Every change is small, branched, measured and reviewed
before merge.

## Roles (one session per role, parallel when read-only)

| Role | Duty | Writes |
|------|------|--------|
| Orchestrator | scope, branch, baseline numbers, apply fixes, merge | repo + git |
| Planner | inspect code, propose minimal design for one branch | none |
| Data/refactor | optimise structures, remove duplication, KISS | one file/branch scope |
| Safety reviewer | audit panics/overflow/errors/unsafe/KISS against Rust rules | none |
| Test agent | add focused tests, run checks | test file only |
| Perf/server agent | build release, measure size/startup/server control, flamegraph | harness/scripts only |

## Loop (one branch = one feature or fix)

1. **Baseline**: record `target/release/termrs.exe` size, CLI timing and
   server readiness from the current `master` (`scripts/perf_harness.py`).
2. **Branch**: `git switch -c <fix|feature|refactor|perf>/<name>` (branch
   name *is* the fix/feature name, kebab-case).
3. **Plan**: planner agent returns the smallest safe change and test plan;
   stop if the scope needs more than one branch.
4. **Implement**: apply focused edits; reuse existing helpers before adding
   new ones; no new dependency unless justified.
5. **Swarm verify**: in parallel — safety/KISS review, data-structure
   optimisation, tests (one writer per file). Orchestrator applies findings
   and re-runs checks.
6. **Measure**: rebuild `--release`, record binary size, CLI startup and
   (when relevant) server readiness with `scripts/perf_harness.py`; profile
   with `flamegraph` when a hot path changes.
7. **Merge**: `git merge --no-ff <branch>`, record numbers/results here or in
   the commit message. Keep `master` green.

## Safety & KISS gates (mandatory)

- No `unwrap()` / `expect()` / `let _ =` in production paths.
- No `unsafe`, no `std::env::set_var`; child env via `CommandBuilder`.
- No `as` numeric/bool/char casts; use `TryFrom`/`From`; checked/saturating
  arithmetic; no panics on user input or untrusted files.
- No behavior regressions: existing CLI flags, config/layout/env formats and
  server routes stay compatible.
- Minimal LOC/features: reuse existing helpers, add abstractions only when
  two+ call sites share the same invariant.

## Verification gates

```text
cargo check -p termrs-term --tests
cargo clippy -p termrs-term --tests
cargo test -p termrs-term --release <affected-suite>   # when linker permits
python scripts/perf_harness.py --binary target/release/termrs.exe --json perf.json
```

Full `cargo test` (debug/gwinnullvm) can hit the pre-existing `iroh.dll`
`ld.lld` export limit on this host; use `--release` or `cargo check --tests`
plus isolated harnesses for pure logic.

## Performance rules

- **Binary size**: release profile already uses `opt-level = 2`,
  `lto = "thin"`, `codegen-units = 1`, `panic = "abort"`, `strip`; check each
  profile tweak against both size and startup latency.
- **Startup**: trace `main() -> window::run -> App::new`; defer or lazy-init
  font scans, share/iroh endpoints, MCP, DB reads and image work when they
  are not needed for first frame.
- **Hot paths**: `ui::draw` / `image_gpu::process` / `Pane::poll` per
  `Architecture/04-performance-hotspots.md`; avoid new allocations per frame;
  capture a flamegraph before/after:

```text
flamegraph -o perf.svg -- target/release/termrs.exe --version
# or attach to a running server: flamegraph -p <pid> -o server.svg
```

- **Server control**: start an isolated instance with `--server
  127.0.0.1:<port> --master --config <tmp>/config.toml --layout
  <tmp>/layout.toml`, poll `GET /status` for readiness, drive `POST /key`,
  `/command`, `/interrupt`, `/screenshot`, and stop with `POST /quit`.

## Increment log

| Branch | Kind | Result |
|--------|------|--------|
| `feature/ai-swarm-workflow` | docs | workflow established |
| `feature/perf-server-harness` | test/perf | `scripts/perf_harness.py`: size, CLI, selftest, isolated `--server --master` HTTP control/readiness/latency |
| `fix/release-fat-lto` | perf/size | release binary 23,276,032 → 21,242,368 bytes (-8.7%) |
| `fix/mcp-drop-auth` | perf/size | vendored `rust-mcp-axum` without unused auth feature; removes `aws-lc-sys`/`jsonwebtoken`; binary → 21,213,184 bytes; release build 5m05 → 3m54 |
| `fix/font-load-dedupe` | perf/startup | parse primary/fallback font once instead of per fallback |
| `fix/lazy-command-db` | perf/startup | SQLite command DB opened on first use, no boot side effects |
| `refactor/extract-overlays` | refactor | overlay/picker state moved to `core/overlays.rs`; `app.rs` 6119 → 5297 lines |
| `refactor/ui-overlay-helpers` | refactor | shared popup/query/fuzzy/scroll UI helpers; -30 LOC |
| `refactor/picker-query-core` | refactor | shared `PickerQuery` trait + `push_query_text`; removes duplicated picker logic and `as` casts |
| `fix/ai-doc-warnings` | fix | clippy zero warnings |

### Measured final (from baseline above)

- binary: 23,276,032 → **21,201,408 bytes** (-2,074,624, -8.9%)
- CLI startup: ~63 ms median (unchanged, spawn-bound)
- selftest (window+GPU+fonts): ~671 → **644 ms**
- server isolated startup: TCP-ready ~683–696 ms, `/status`-ready median ~706 ms
- `/status` latency median ~16.4 ms; `/screenshot` ~16.6 ms; control round-trip and `/quit` pass
- release-profile tests that executed: `env_tests` (8), `cli_smoke` (3), `ui_tests` (9), `font_tests` (10), `config_tests` (18) all pass
- flamegraph: `flamegraph -o flame.svg -- target/release/termrs.exe --selftest ...` produces an SVG on this host; release is stripped so frames show addresses — rebuild with `CARGO_PROFILE_RELEASE_STRIP=false CARGO_PROFILE_RELEASE_DEBUG=1` (or debug) for symbol names.
