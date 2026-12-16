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
cargo check -p termrs --tests
cargo clippy -p termrs --tests
cargo test -p termrs --release <affected-suite>   # when linker permits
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
