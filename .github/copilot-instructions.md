# CPI Log Lens — contributor notes

Self-hosted app that fetches SAP Cloud Integration (CPI) log files, stores them in DuckDB and
makes them searchable. Rust server (axum, DuckDB) in `rust/`, Alpine.js frontend without a build step.
See CONTRIBUTING.md for setup and commit conventions, rust/README.md for the server, and docs/adr/ for
design decisions.

## Running

```bash
docker compose up -d --build                                       # like production
scripts/build-css.sh && cd rust && FRONTEND_DIR=../frontend cargo run -- serve   # development
```

`MOCK=true`, or the "Try demo data" button (tenant `demo` with `demo://` URLs), fetches
`rust/server/assets/trace_sample.log` (synthetic, regenerate with `scripts/generate-sample-log.py`) from
the in-process fake CPI server instead of SAP, through the same code path as a real tenant.

CI: `.github/workflows/rust.yml` (fmt, clippy `-D warnings`, `cargo test`, line coverage of the server crate
>= 95 %, cargo-deny, the contract suite, browser journey and axe audit, scale test, macOS/Windows builds) and
`.github/workflows/ci.yml` (frontend scripts, image build with smoke test and Trivy scan).

Tests: unit tests in `#[cfg(test)]` modules next to the code; app-level tests through
`rust/server/src/test_support.rs` with a fresh DuckDB file per test and CPI calls to the fake
(`cpi/fake.rs`). The black-box contract suite in `contract/` (pytest, run with uv) is the specification
of the HTTP API. Work test-first (CONTRIBUTING.md, *Test-first*): write the failing test, run it and see it
fail for the right reason, then make it pass; a bug fix starts with a test that reproduces the bug.
Frontend logic is tested with the `scripts/test-*.mjs` scripts. Never lower a coverage or quality gate.

## Architecture

Workspace `rust/`: `server` (library with all behaviour), `cli` (`cpi-log-lens serve` and
`cpi-log-lens healthcheck`), `desktop` (Tauri window around the server, macOS and Windows). In `server/src`
dependencies point one way: `api` → `services` → `repo` / `cpi` / `parsing`; `repo` knows nothing about HTTP.

- `lib.rs` — `AppState::start` (open the database, seed tenants, start schedules and retention), `router`,
  `serve` (graceful stop: cancel a running fetch, checkpoint and close the database).
- `config.rs` — all settings from environment variables (upper-case field name); invalid values stop the start.
- `api/` — one module per resource (`tenants`, `fetch` incl. SSE and demo, `schedules`, `logs`, `query`,
  `query_schema`, `stats`, `admin`); `health.rs`, `middleware.rs` (trusted hosts, cross-origin write guard,
  request log), `validation.rs` and `schemas.rs` (request models, 422 bodies), `error.rs` (`ApiError`).
- `services/` — `fetch` (one job at a time, progress events, every run recorded in `fetch_runs`), `importer`
  (parse a file, insert rows past the stored offset), `scheduler` (pure `Timetable` plus the task driving it),
  `tenants` (seeding from `TENANTS_CONFIG`), `stats` (cached), `query`, `backup`.
- `db/` — `Database` (one writer thread, a bounded pool of read connections with timeouts and interrupts; busy
  → HTTP 503), `migrations.rs` (numbered migrations, `.sql` files in `server/migrations/`, recorded in
  `schema_version`; a newer database stops the start), `storage.rs` (format checks, the opt-in ZSTD
  conversion `DB_STORAGE_UPGRADE`, backups).
- `repo/` — SQL only, one module per table; `parsing.rs` — streaming parser `iter_log_batches`.
- `cpi/` — `CpiClient` (OAuth token, file list, streaming download, retry with backoff), `errors.rs`
  (readable failures), `fake.rs` (in-process fake CPI API with the bundled sample).
- `frontend/index.html` + `frontend/js/` — native ES modules, no JS bundler: `main.js` registers the
  Alpine stores (`stores/`) and one component per page (`pages/`); `api.js` is the only place that calls
  the API. Alpine and Chart.js are vendored in `frontend/vendor/`; Tailwind CSS 4 and daisyUI 5 are built
  by the pinned no-Node standalone flow in `scripts/build-css.sh`.
- `Dockerfile` (repo root) — multi-stage, non-root, `HEALTHCHECK` via `cpi-log-lens healthcheck`.

## Conventions

- Tenant IDs: lowercase letters, digits, `-`, `_`; `"all"` is reserved as "every tenant".
- Schema changes only as a new migration; never edit a released one.
- Duplicate protection comes from `file_imports.lines` only (no UNIQUE constraint, see ADR 2);
  keep rows and offset in the same transaction.
- Database work runs on the writer thread or a read connection (`Database::write` / `read`), never
  blocking the async runtime.
- No `unwrap()` / `expect()` outside tests, no `unsafe`; rustfmt with `max_width = 120`.
- `/api/query` and `/api/query/schema` form a contract for external tools (`contract/golden/query_schema.json`);
  keep them in sync with the filter semantics of the log list.
- Errors are HTTP status codes with `{"detail": …}` (`ApiError`); never 200 with an error flag.
- UI and API texts are English. Don't commit credentials, service keys or real log data.
