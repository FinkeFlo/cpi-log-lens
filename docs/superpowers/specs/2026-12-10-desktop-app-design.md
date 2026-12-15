# Desktop app and Rust migration (macOS first, Windows second)

Status: phases 0 (contract suite, merged in #70) and 1 (spike, recommendation: go) are done; the maintainer has approved only those. Phases 2 and later need a go each, 7 and 9 explicitly. Replaces the first draft (pywebview + PyInstaller), which stays as the fallback. Phase 9 (removing the Python backend) is done.

## Why

Starting CPI Log Lens today means starting Docker, then the container, then a browser tab. The maintainer wants a
double-click app for Mac and Windows, and finds Rust the more elegant way to get there. The end state is **one
Rust program** that is the desktop app (Tauri window with the server inside it) *and* the headless server for
Docker. The UI (Alpine.js, no build step) does not change.

## Goals

- `CPI Log Lens.app` / `.exe` built by CI, no Python, no Docker, no second process.
- The same Rust server code also runs headless in a much smaller Docker image.
- Existing databases keep working in both directions during the migration (same DuckDB file).
- Behaviour stays identical: the HTTP API, error shapes, filters, schedules, import dedup. A user notices a faster,
  smaller app, not a different one.
- Data lives in the per-user OS folder; an existing Docker database can be copied over.

## Non-goals

- No UI rewrite, no new frontend build tooling (the repo promises none).
- No new features during the port. Behaviour changes need their own PR before or after, never inside it.
- No Linux desktop build, App Store, silent auto-install of updates, or tray mode in the first desktop release.

## Anti-goals (a failure even if it technically works)

- Losing or corrupting a user's database, or a database only the new version can open before parity is proven.
- A migration that is slower or hungrier than today: the existing scale test (1M rows) is the floor, not a goal.
- Breaking the Docker way of running the app before the Rust image has proven parity.

## What we found (facts that shape the plan)

- The backend is small: **4,485 lines of Python in `app/`, 28 HTTP endpoints, 4,144 lines / 391 tests.** The biggest
  pieces are `repositories/logs.py` (505), `services/fetch.py` (545), `repositories/database.py` (226), `storage.py`
  (250), the CPI client and error classification (370), scheduler (185), parser (130).
- **The DuckDB crate version encodes the engine version: `duckdb` 1.10506.x is DuckDB 1.5.6, exactly what the
  Python app pins** (1.20001.0 would be DuckDB 2.0.1, which we must not use before it is deliberately upgraded).
  It supports an Arrow-batch appender (`appender-arrow`), so the bulk-insert design of ADR 3 carries over.
- Rust equivalents exist and are current: `axum` 0.8 (HTTP, SSE for `/fetch/stream`), `tokio`, `reqwest` (replaces
  httpx), `serde`/`serde_json`, `json5`, `arrow` (not needed if the appender takes native batches), `zstd`,
  `tracing`, `tauri` 2.13 (single-instance, updater, tray, bundler as plugins), `keyring`.
- **Only one process can open a DuckDB file for writing.** A classic "strangler" (Rust in front, Python behind,
  both on the same file) is therefore not possible. The port is built *next to* the Python backend and switched
  over at once, after a parity gate.
- The existing tests call an in-process ASGI app with an injected Python `FakeCpi`. They cannot run against a Rust
  server as they are. Roughly half of them (repositories, parser, migrations, storage) test internals and become
  the specification for Rust unit tests; the other half describe HTTP behaviour and need a server-agnostic form.
- The UI stores settings in `localStorage` (theme, fetch selection, page size), which is per origin including port.
  The desktop window needs a stable origin and persistent webview storage. Clipboard (`navigator.clipboard`
  needs a secure context) must be re-checked in the system webview.
- `client_secret` is stored in plain text (issue #27); a loopback server is reachable by all local processes
  (issue #30). Both fit the desktop work.

## Approaches considered

| | What | Verdict |
|---|---|---|
| A | pywebview + PyInstaller bundle (first draft) | Works, but ships Python, DuckDB and pyarrow (hundreds of MB) and keeps two processes. Fallback if the Rust spike fails. |
| B | Tauri shell + Python sidecar, backend stays Python | Nice window and updater, but the heavy part (bundling Python) is unchanged. Not chosen. |
| **C** | **Rust backend + Tauri shell, one binary; headless mode for Docker** | **Chosen** (maintainer's wish; backend is small enough). |
| D | Hybrid: B first, then C | Desktop earlier, but builds a PyInstaller pipeline that is thrown away. Only if waiting is unacceptable. |

## Design

### One workspace, three crates

```
rust/                       (Cargo workspace)
  server/    lib crate  ── all behaviour: config, db, repos, cpi client, parser, importer, fetch, scheduler, API
  cli/       bin crate  ── headless server for Docker: `cpi-log-lens serve`
  desktop/   Tauri app  ── window + OS integration; starts `server` in-process on 127.0.0.1
frontend/                   (unchanged; embedded into the binary at build time, tailwind.css built as today)
backend/                    (Python reference; stays until the parity gate and cutover, then removed)
```

The UI keeps talking HTTP and SSE to the same API on loopback (the app is not restructured around Tauri IPC), so
the browser-based E2E and accessibility tests keep working on the headless binary, and Docker and desktop run
identical code.

### Compatibility rules for the port

- Same environment variable names and defaults as `app/config.py`; invalid values stop the start with a message
  naming the variable.
- Same API paths, status codes, JSON field names and error body shape (`errors.py`), same `/api/schema` output.
- The `.sql` migrations are shared files (`include_str!`); the migration runner writes the same version table, and
  the Python-only `v0002_legacy_fixups` is ported. A database created by either implementation opens in the other
  while both exist.
- Same storage format settings and DuckDB resource limits (`memory_limit`, threads, checkpoint threshold),
  same single-writer-thread plus bounded reader pool model (ADR 1).
- Behaviour that is easy to get subtly wrong gets explicit contract tests first: timestamp/timezone handling,
  ILIKE escaping (#65), keyset pagination (ADR 8), offset-based dedup (ADR 2), schedule semantics (APScheduler
  vs the cron crate: timezones, misfires, "run now"), retry/backoff and CPI error classification.

### Desktop specifics (apply once the server crate is done)

- Fixed preferred port (default 47831, fallback free port with a logged warning) and Tauri webview data stored
  under the app data folder, so `localStorage` survives restarts. Bind to `127.0.0.1` only.
- Data under `~/Library/Application Support/CPI Log Lens/` (macOS) and `%APPDATA%\CPI Log Lens\` (Windows); logs
  in the OS log folder. "Open data folder" menu item. Docker database copy: `docker cp`, documented.
- Single instance via the Tauri plugin; closing the window asks first when a fetch is running, then stops the
  server gracefully (DuckDB checkpoint) within 60 s, as Docker does.
- Per-start random token between window and server (#30) and secrets in the OS keychain (#27), both before the app
  is given to other people.
- Updates: manual first; later Tauri's signed updater (opt-in, it is an outbound call).
- Unsigned first (macOS: right-click → Open; Windows: SmartScreen warning); signing/notarization is a later phase.
  Windows needs the WebView2 runtime (present on current Windows 10/11).

### Docker after the cutover

Multi-stage build of the `cli` binary into a small runtime image (no Python, no pyarrow). Same env vars, same
volume layout, same port, same health endpoints. Trivy scan, non-root user and read-only-friendly layout stay.

## Test-first plan

The Python suite is the specification. For every Rust module the first commit ports its Python tests (red),
then the implementation turns them green. Gates mirror today's: `cargo fmt --check`, `cargo clippy -D warnings`,
`cargo test`, coverage gate with `cargo llvm-cov` (start at today's 95 %), `cargo deny`/`cargo audit` (replaces
pip-audit), Dependabot for `cargo`, timeouts per test, and the 1M-row scale test with the same thresholds
(RSS growth < 450 MB, import < 60 s, pages < 1 s, grep < 2 s, stats < 2 s).

Server-agnostic **contract suite** (new, Python/httpx against a base URL, plus a standalone mock CPI served over
HTTP) covers the 28 endpoints. It runs first against the Python backend (proving it describes today's behaviour),
then against the Rust server (the parity gate). Together with the existing `test-e2e.mjs` and the axe audit
(frontend unchanged) this is the safety net for the switch. Database round-trip tests: Rust opens a Python-made
file and the reverse, including the migrated legacy shapes.

The desktop window itself is checked by a short manual checklist per release (start, theme and fetch selection
persist across restarts, copy button, quit prompt during a fetch, second start focuses the first).

## Phases (each its own PR or small series, one logical change each)

0. **Contract suite** against the Python backend (valuable on its own, needed for everything else).
1. **Rust feasibility spike** (throwaway, not merged). Must answer with numbers: opens an existing Python-made
   DuckDB file with `duckdb` 1.10506; imports the 1M-row synthetic file through the Arrow appender inside the
   scale-test limits; serves the frontend and a few queries through axum; shows it in a Tauri window; build time
   and size of the bundled DuckDB on CI runners; `localStorage` and clipboard in the system webview.
   **Go/no-go gate.** On no-go: fall back to approach A. Result: see `2026-12-11-rust-spike-report.md`.
2. **Workspace and CI skeleton**: `rust/` workspace, fmt/clippy/test/coverage/deny jobs, Dependabot, caching for
   the DuckDB build, config + logging + health + static files + error shape + middleware (allowed hosts, limits).
3. **Data layer**: Database (writer thread, reader pool), migrations, tenants / fetch-runs / logs / stats
   repositories, storage upgrade. Contract: tenants, query, logs, admin, stats.
4. **Fetching**: CPI client (OAuth, retry, error classification), parser, importer with offset dedup, fetch
   service with SSE progress, demo tenant and mock CPI. Contract: fetch, demo.
5. **Scheduling and lifecycle**: schedules, retention, graceful shutdown, interrupted-run recovery; decide
   whether the loop watchdog is still needed.
6. **Parity gate**: contract suite, E2E, axe, scale test and database round-trips all green against the Rust
   server in CI.
7. **Docker cutover** (needs the maintainer's go): Rust image becomes the default; the Python image is kept
   under a clearly named tag for one release as an escape hatch.
8. **Desktop app**: Tauri shell embedding the server crate, data folders, single instance, quit behaviour, bundles
   for macOS then Windows via CI, docs for copying a Docker database. Release attachment needs the maintainer's go.
9. **Remove the Python backend** (separate PR, explicit go), update docs, CONTRIBUTING, Dependabot config.
10. Later and optional: keychain (#27), token (#30), signing + notarization, updater, tray/background fetching,
    Intel Mac.

Phases 0, 1 and 2 can overlap; 3 to 5 follow the order of the layers; 8 can start as soon as 3 is stable if the
window is wanted early (it will then run against an incomplete API, so it is only a demo until phase 6).

## Risks

- **Effort and focus**: this is a rewrite of the whole backend, a multi-week project of roughly a dozen PRs, with
  no user-visible gain until phase 7/8. Mitigation: phase 1 spike, parity gate, Python stays until proven.
- **DuckDB build**: the bundled crate compiles DuckDB's C++; expect long CI builds without caching.
  Mitigation: sccache or the prebuilt-library ("linked") mode; measure in the spike.
- **Semantics drift** in timestamps, ILIKE, pagination, schedules, retries: contract tests first.
- **Engine pinning**: `duckdb` must stay on 1.10506.x until the engine is upgraded deliberately and the storage
  format effects are tested.
- **Skills and maintenance**: a Rust-only codebase raises the entry bar for contributors; the contract suite and
  clear module boundaries keep reviews tractable.

## Calls I made (please check)

- Full Rust backend, not a thin Rust shell around Python (one binary is the point).
- Built next to the Python backend and cut over once; no live strangler because of the DuckDB single-writer rule.
- UI keeps HTTP/SSE on loopback instead of Tauri IPC (reuses E2E, axe, Docker unchanged).
- `duckdb` pinned to 1.10506.x (DuckDB 1.5.6) to stay file-compatible.
- Sequence: Rust first, no interim PyInstaller desktop build (it would be thrown away); approach A is the fallback.
- macOS Apple Silicon first, Windows second; unsigned initially; closing the window quits the app.
