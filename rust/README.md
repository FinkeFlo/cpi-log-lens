# CPI Log Lens in Rust

The Rust implementation of the HTTP API and the web UI server. It follows
[the plan](../docs/superpowers/specs/2026-12-10-desktop-app-design.md) and the
[spike report](../docs/superpowers/specs/2026-12-11-rust-spike-report.md). The Python backend in `../backend` stays the
reference until the parity gate (phase 6): the [contract tests](../contract/README.md) are the specification.

| Crate | What |
|---|---|
| `server` | Library with all behaviour: configuration, logging, the database (writer thread, read pool, migrations, storage upgrade, backups), tenants with their connection tests (a saved tenant, or details that are not saved yet) and the fetch form default, the log parser and importer, the CPI client with its readable errors and a fake CPI server, the fetch job (one at a time, progress events, run history, cancel, stop with the app, the demo tenant), the log list with its cursors, the query API and the statistics, the database administration (info, clear, cleanup, backups), the schedules (a timetable of interval schedules, run now, a due schedule that finds a fetch running tries again after a minute) and the automatic retention (retries after five minutes while a fetch runs), the HTTP API, the UI files |
| `cli` | `cpi-log-lens serve`, the headless binary (Docker, scripts) |

Not there yet (see the phases of the plan): the parity gate (6), the Docker switch (7), the desktop shell (8).

## Run

```bash
cd rust
FRONTEND_DIR=../frontend cargo run -- serve --port 8080
```

`FRONTEND_DIR` defaults to `frontend` in the working directory. Settings come from the same environment variables as the Python backend (`DB_PATH`, `LOG_LEVEL`, `ALLOWED_HOSTS`, ...;
see the README of the repository). An invalid value stops the start with a message that names the variable.

## Checks

CI runs these (`.github/workflows/rust.yml`); run them before pushing:

```bash
cd rust
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace   # the first build compiles DuckDB (a few minutes)
cargo llvm-cov --locked --package cpi-log-lens-server --fail-under-lines 95   # needs cargo-llvm-cov
cargo deny check                                                               # needs cargo-deny
```

The whole contract suite runs against the Rust server (CI does this; it takes about a minute):

```bash
cd rust && cargo build --release
cd ../contract
CONTRACT_SERVER_CMD="$PWD/../rust/target/release/cpi-log-lens serve --port {port}" CONTRACT_SERVER_CWD="$PWD/.." \
  uv run --locked pytest
```

## Rules

- The behaviour is the Python backend's: same environment variables, defaults, paths, status codes, JSON field names
  and error bodies. A difference needs a reason in the pull request.
- Times are UTC. The bundled DuckDB has no ICU, so the session time zone is UTC (spike report, finding 1).
- The `duckdb` crate is pinned exactly (`=1.10506.1` is DuckDB 1.5.6); upgrading it is a deliberate change.
- The migrations are the Python backend's: `.sql` files are shared (`include_str!`), `.py` ones are ported to Rust. A database file made by either opens in the other (`scripts/db-roundtrip.py`, run by CI).
- The log list, the query API, the statistics and the database administration answer exactly like the Python backend on the same database: `scripts/logs-differential.py` records Python's answers to ~430 requests about synthetic entries (all cursor kinds, ties, cleanups and clear, filters with `%`/`_`/`\\`, bad input), `rust/server/tests/python_logs.rs` replays them (run by CI; both steps are described in the test file). The contract tests of these endpoints run against the Rust server too, now that a fetch fills the database.
- Schedules are plain intervals in minutes. The `Timetable` (`services/scheduler/timetable.rs`) is pure and keeps what
  APScheduler did for the Python backend: a schedule that is late runs once and continues on its grid, a retry
  counts as the run, an interval that did not change keeps its timing. The task that drives it takes its time from a
  `Clock` and its lengths from `Timing`, so the tests run it without waiting.
- There is no watchdog for the event loop (`WATCHDOG_STALL_SECONDS` is read and ignored): Python needed one because a
  blocking call in a handler stalled every request while the process looked alive. Here the database work runs on
  its own threads and a task that blocks a worker thread cannot stall the others; `loop_lag_s` of `/healthz` still
  measures the runtime.
- No `unwrap()` or `expect()` outside tests (clippy warns), no `unsafe` (forbidden).
