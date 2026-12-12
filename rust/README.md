# CPI Log Lens in Rust

The Rust implementation of the HTTP API and the web UI server. It follows
[the plan](../docs/superpowers/specs/2026-12-10-desktop-app-design.md) and the
[spike report](../docs/superpowers/specs/2026-12-11-rust-spike-report.md). The Python backend in `../backend` stays the
reference until it is removed (phase 9): the [contract tests](../contract/README.md) are the specification.

| Crate | What |
|---|---|
| `server` | Library with all behaviour: configuration, logging, the database (writer thread, read pool, migrations, storage upgrade, backups), tenants with their connection tests (a saved tenant, or details that are not saved yet) and the fetch form default, the log parser and importer, the CPI client with its readable errors and a fake CPI server, the fetch job (one at a time, progress events, run history, cancel, stop with the app, the demo tenant), the log list with its cursors, the query API and the statistics, the database administration (info, clear, cleanup, backups), the schedules (a timetable of interval schedules, run now, a due schedule that finds a fetch running tries again after a minute) and the automatic retention (retries after five minutes while a fetch runs), the HTTP API, the UI files |
| `cli` | `cpi-log-lens serve`, the headless binary (Docker, scripts), and `cpi-log-lens healthcheck`, the `HEALTHCHECK` of the Docker image |
| `desktop` | The desktop app for macOS and Windows: a Tauri window around the server, which runs inside the same process on `127.0.0.1`. See [Desktop app](#desktop-app) |

The parity gate (phase 6) is in place: everything that guards the Python backend also runs against the Rust server in
CI, see [Parity gate](#parity-gate). The Docker cutover (phase 7) is done: the default image is the Rust server, see
[Docker image](#docker-image). The desktop shell (phase 8) builds unsigned and unbundled. Not there yet (see the phases of
the plan): removing the Python backend and its image (phase 9, needs its own go), signed and notarized bundles, the
updater, the keychain (#27) and the per-start token (#30).

## Run

```bash
cd rust
FRONTEND_DIR=../frontend cargo run -- serve --port 8080   # the headless server (default members)
```

`FRONTEND_DIR` defaults to `frontend` in the working directory. Settings come from the same environment variables as the Python backend (`DB_PATH`, `LOG_LEVEL`, `ALLOWED_HOSTS`, ...;
see the README of the repository). An invalid value stops the start with a message that names the variable.

## Docker image

The `Dockerfile` in the repository root builds `cpi-log-lens` (this workspace, `-p cpi-log-lens`, release profile,
`--locked`) into a `debian:bookworm-slim` image with libstdc++ and the CA certificates (the HTTPS calls to CPI use the
operating system's trust store) and nothing else: no Python, no Tailwind tooling. It keeps the contract of the Python
image: user 10001, only `/data` writable, `VOLUME /data`, port 8080, the environment variables of the README (`DB_PATH`,
`LOGS_DIR`, `TENANTS_CONFIG`, `FRONTEND_DIR`, `APP_VERSION`, ...), a graceful stop on SIGTERM (the server is PID 1; a
running fetch is recorded as interrupted). The same `/data` opens in both images.

```bash
docker build -t cpi-log-lens .                                   # the Rust image
docker build -f Dockerfile.python -t cpi-log-lens:python .       # the Python image (escape hatch until phase 9)
docker run --rm -p 127.0.0.1:8080:8080 -e MOCK=true cpi-log-lens
```

- The dependencies are compiled in a layer of their own (empty stand-ins for the sources), so a change to Rust sources
  rebuilds in seconds and only a change to `Cargo.lock` or a manifest compiles DuckDB again. It is a layer and not a
  cache mount because CI's layer cache carries layers only.
- The server crate embeds `backend/app/migrations/*.sql` and `backend/mock/trace_sample.log`; `Dockerfile.dockerignore`
  lets them into the build context.
- `HEALTHCHECK` runs `cpi-log-lens healthcheck [--host IP] [--port N] [--timeout SECONDS]` (`GET /healthz`, exit code 0 or 1).
- Differences to the Python image that a user can notice: no watchdog (`WATCHDOG_STALL_SECONDS` is ignored), no
  `python -m app.storage` (set `DB_STORAGE_UPGRADE=true` instead, the README describes it), and the image is smaller
  (about 264 MB instead of 606 MB on arm64).
- Releases build each platform on a native runner and merge the digests into one manifest (`release.yml`): compiling
  DuckDB under emulation would take hours. The Python image is published as `python-<version>` and `python-latest`.

When the Python backend is removed (phase 9): move the embedded files out of `backend/` (the SQL migrations, the sample
log, and `contract/golden/query_schema.json` if the contract suite goes too) and update the `COPY` lines of the
`Dockerfile` and `Dockerfile.dockerignore`; delete `Dockerfile.python`, its ignore file, `docker-compose.python.yml` and
`compose.dev.yaml`; drop the `python` entries of the `image` job (`ci.yml`) and of the `image` and `merge` jobs
(`release.yml`); remove the "Going back to the Python image" section of the README. Python images already published
stay where they are.

## Desktop app

`desktop` (`cpi-log-lens-desktop`) is the headless server plus a window: one process, no Docker, no browser tab. It
starts the `server` library on `127.0.0.1` and shows `http://127.0.0.1:<port>/` in a Tauri v2 window (the system web
view: WKWebView on macOS, WebView2 on Windows). The UI and the API are the ones of the Docker image.

```bash
scripts/build-css.sh                        # once, from the repository root: the UI stylesheet is not in git
cd rust && cargo run -p cpi-log-lens-desktop
```

The crate depends on Tauri only on macOS and Windows (target-specific dependencies). On Linux it builds just its
logic (folders, settings, port, quitting; the unit tests run there), and the binary says that it is not available.
`cargo test --workspace` therefore needs no WebKitGTK on the Linux CI runners. A plain `cargo build` or `cargo run` in
`rust/` builds the headless server only (`default-members`); the desktop app is asked for with `-p`.

| | |
|---|---|
| Address | `127.0.0.1` only, port **47831**. If that is taken, a free port is used and a warning is logged: the origin changes with the port, so the window starts with empty browser storage (theme, fetch selection, page size). `CPI_LOG_LENS_PORT` changes the preferred port |
| Data folder | macOS `~/Library/Application Support/CPI Log Lens/`, Windows `%APPDATA%\CPI Log Lens\`: `cpi_logs.duckdb` (the file name of the Docker image, so a database can be copied over with `docker cp`), `logs/` (downloaded CPI files), `backups/`, `webview/` (Windows only: the WebView2 profile with `localStorage`, in `%LOCALAPPDATA%\CPI Log Lens\webview\`; macOS keeps the web view storage in `~/Library/WebKit/io.github.finkeflo.cpi-log-lens/`, so the bundle identifier must not change, and an unbundled `cargo run` binary does not share it with the bundle). "Open Data Folder" in the menu shows it |
| Tenant seed file | `tenants.jsonc` in the data folder, read if it exists (none by default); `TENANTS_CONFIG` points elsewhere |
| App log | `cpi-log-lens.log` (and one older `.1`) in `~/Library/Logs/CPI Log Lens/` or `%LOCALAPPDATA%\CPI Log Lens\logs\` |
| Settings | The environment variables of the headless server (`DB_PATH`, `LOGS_DIR`, `BACKUP_DIR`, `MOCK`, `LOG_LEVEL`, ...) override these defaults; an empty variable counts as unset |
| UI files | `frontend` in the app bundle's resources, or (development build) the `frontend` directory of the checkout; `FRONTEND_DIR` overrides |
| One instance | A second start focuses the window of the first (the single-instance plugin) |
| Quitting | Closing the window and the Quit item (menu, Cmd+Q) take one path: if a fetch is running, a native dialog asks first; then the window hides and the server stops (fetch cancelled and recorded as interrupted, database checkpointed and closed) within 60 seconds, as in Docker. Quits the system starts (Dock > Quit, logging out, SIGTERM, Ctrl-C) cannot ask, but stop the server the same way |
| The window | Shows only the app's own server: navigation to any other address is refused |

Not built (the maintainer decides): the per-start token between window and server (#30), the keychain for client
secrets (#27), signing and notarization, the updater, a tray icon, bundles as release assets. Unsigned bundles are made
by hand with `cargo tauri build` (`tauri-cli` 2; the UI is part of the bundle as `bundle.resources` in
`desktop/tauri.conf.json`, so run `scripts/build-css.sh` first); macOS opens an unsigned app with right-click, Open,
Windows shows a SmartScreen warning. CI (`desktop` job) lints and builds the crate on macOS and Windows.

### Checklist before a release

By hand on macOS and Windows (the window itself has no automated test):

1. Start the app: the window shows the UI with its stylesheet; the app log shows `listening on http://127.0.0.1:47831`.
2. Change the theme and the fetch selection (tenants, log types), quit, start again: both are still set.
3. Open a log entry and use the copy button: the text is on the clipboard.
4. Start a fetch (demo tenant is enough), close the window: a dialog asks; "Keep running" keeps the app and the fetch,
   "Stop and quit" ends the app; the next start lists the run as interrupted and the database opens without a recovery message.
5. Start the app a second time (`open -n` on macOS, a second double-click on Windows): no second window, the first one
   comes to the front, the log shows no fallback port.
6. "Open Data Folder" shows the data folder; Edit menu (Cmd+C / Cmd+V) works in a text field.
7. Occupy port 47831 (for example `nc -l 47831`) and start: the app opens on another port and logs the warning.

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

## Parity gate

`.github/workflows/rust.yml` runs against the Rust release binary what `.github/workflows/ci.yml` runs against the
Python backend:

| What | Job | How |
|---|---|---|
| The contract suite (`contract/`, the specification) | `contract` | `CONTRACT_SERVER_CMD` |
| Database files open in both implementations (migrations, legacy shapes) | `contract` | `scripts/db-roundtrip.py`, `tests/python_roundtrip.rs` |
| Log list, query API, statistics and administration answer like Python; the parser reads like Python | `contract` | `scripts/logs-differential.py`, `scripts/parser-differential.py`, `tests/python_logs.rs`, `tests/python_parser.rs` |
| The main journey in a real browser (demo import, filters, shareable address, drawer, fetch selection, stats) | `browser` | `scripts/test-e2e.mjs` |
| The rendered accessibility audit with axe-core (pages, dialogs, mobile menu) | `browser` | `scripts/test-rendered-accessibility.mjs` |
| 1 million entries: import with a 256 MB DuckDB limit (memory growth < 450 MB, < 60 s), pages and filters < 1 s, grep and statistics < 2 s | `scale` | `tests/scale.rs` |

The browser tools are pinned to the versions of `ci.yml` (Playwright and axe-core); change both together. The two
scripts start the server themselves when `SERVER_CMD` is set (`{port}` stands for a free port) and stop it at the end;
without it they use the running app at `CPI_LOG_LENS_URL`, as `ci.yml` does with the container.

```bash
cd rust && cargo build --release && cd ..
# the pinned tools: see the "Install pinned browser test tools" step of rust.yml for the install into $TOOLS
PLAYWRIGHT_MODULE=$TOOLS/node_modules/playwright/index.mjs AXE_CORE_PATH=$TOOLS/node_modules/axe-core/axe.min.js \
  SERVER_CMD="rust/target/release/cpi-log-lens serve --port {port}" MOCK=true DB_PATH=/tmp/e2e/cpi.duckdb \
  node scripts/test-rendered-accessibility.mjs        # and scripts/test-e2e.mjs

cd rust && cargo test --release -p cpi-log-lens-server --test scale -- --ignored --nocapture
```

The scale test is ignored in the normal run (150 MB of data). It fills the database through the importer, like a
fetch does, and asks the router for the pages. `SCALE_ROWS` shrinks it. The peak memory comes from `VmHWM` in
`/proc/self/status`: on macOS and Windows the memory check is skipped (and says so), the timings still run.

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
