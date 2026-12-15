# Contributing

Thanks for your interest in improving CPI Log Lens.

## Development setup

Requirements: a Rust toolchain (stable, see `rust-version` in `rust/Cargo.toml`) for the server,
[uv](https://docs.astral.sh/uv/) for the contract tests (it installs a matching Python), Node.js for the
frontend test scripts, and Docker only to build the image.

```bash
scripts/build-css.sh                                              # the UI stylesheet (not in git)
cd rust && FRONTEND_DIR=../frontend MOCK=true cargo run -- serve   # http://127.0.0.1:8080
```

The first build compiles DuckDB (a few minutes); after that a change rebuilds in seconds. There is no live
reload: stop the server and run it again (`scripts/build-css.sh --watch` rebuilds the stylesheet on every
change to the frontend). Settings are environment variables (see the README); `DB_PATH`, `LOGS_DIR` and
`TENANTS_CONFIG` point the server at your own files.

Try your changes without a CPI tenant: use **Try demo data** on the start page, or run with
`MOCK=true`.

Before pushing, run the checks CI runs (`.github/workflows/rust.yml`, in `rust/`):

```bash
cargo fmt --all --check
cargo clippy --locked --workspace --all-targets -- -D warnings
cargo test --locked --workspace
cargo llvm-cov --locked --package cpi-log-lens-server --fail-under-lines 95   # needs cargo-llvm-cov
```

Rust dependencies are pinned in `rust/Cargo.lock`; `cargo deny check` (in `rust/`) checks licenses and
advisories. Unit tests sit next to the code (`#[cfg(test)]` modules); tests that start the whole app use
`rust/server/src/test_support.rs`, with a fresh DuckDB file per test and CPI calls going to the in-process fake
CPI server (`rust/server/src/cpi/fake.rs`), so no tenant is needed. Use synthetic log lines only. `cargo test
--release -p cpi-log-lens-server --test scale -- --ignored` runs the scale test (1 million entries): importing
must not grow the process by anything like the file size, and the common queries must stay fast. CI runs it; the
normal run skips it. More in `rust/README.md`.

**Schema changes** are a new migration with the next number, registered in `ALL` in
`rust/server/src/db/migrations.rs`: a `vNNNN_<what>.sql` file in `rust/server/migrations/` (embedded with
`include_str!`) or a Rust function for data changes. Each migration runs once, in its own transaction, recorded in
`schema_version`. Never edit a migration that has been released; add a new one. A test fails when a `.sql` file is
not registered.

The HTTP API has black-box **contract tests** in `contract/`; they are its specification. They start the server
as a real process and talk plain HTTP to it, so they describe what the API promises independently of how it is
implemented. By default they run the release build:

```bash
(cd rust && cargo build --release -p cpi-log-lens)
cd contract && uv run --locked pytest       # about a minute and a half
uv run --locked ruff check . && uv run --locked ruff format --check .
```

A change to an endpoint, a field, a filter or an error gets a contract test as well; see `contract/README.md`.

**Docker image.** `docker build -t cpi-log-lens .` builds the image (`Dockerfile`). Its allow-list ignore file is
`Dockerfile.dockerignore` (BuildKit reads it instead of `.dockerignore`): a file the build needs must be allowed
there. The build compiles the dependencies in a layer of their own, so a change to Rust sources rebuilds in seconds,
while a change to `Cargo.lock` or a manifest compiles DuckDB again (a few minutes). The `image` job of `ci.yml`
builds it, runs a smoke test, the axe audit and the end-to-end journey against the container and scans it with
Trivy. The runtime image has no curl: `cpi-log-lens healthcheck` is the `HEALTHCHECK`.

The frontend JavaScript has no build step: `frontend/js/` holds native ES modules (`api.js` for all
API calls, Alpine stores in `stores/`, one component per page in `pages/`, see
[ADR 7](docs/adr/0007-frontend-es-modules.md)). Alpine and Chart.js are vendored in
`frontend/vendor/`. Tailwind CSS 4 and daisyUI 5 are compiled into the ignored
`frontend/tailwind.css` with the pinned standalone CLI and plugin; no Node.js or npm is needed.
Docker builds the stylesheet into the image. To build it directly, run `scripts/build-css.sh`
(`--watch` rebuilds it on every change). Run
`scripts/vendor-frontend.sh` only when vendoring or updating Alpine or Chart.js.
Run `node scripts/test-browse-url.mjs` to check Browse URL round-tripping and invalid-state handling,
paging (newer, older, jump to time, page size), the result states (no data yet, no matches, failed
requests) and the log entry drawer,
`node scripts/test-fetch-progress.mjs` to check fetch progress per tenant and log type,
`node scripts/test-fetch-form.mjs` to check that the Fetch form remembers its selection across reloads,
`node scripts/test-schedules.mjs` for the schedule durations, gap warning, next run and last result,
and `node scripts/test-connection-test.mjs` for the wording of connection test results.
Run `node scripts/test-accessibility.mjs` to check page links and titles, native-dialog focus
handling, backdrop dismissal/focus restoration, mobile navigation naming, and keyboard activation
of log details. CI also runs `scripts/test-rendered-accessibility.mjs` and `scripts/test-e2e.mjs` against its
smoke-test container and against the release build (`browser` job of `rust.yml`) with Chromium via Playwright (pinned test-only versions: axe-core 4.14.1,
Playwright 1.66.0, set in the `image` job of `.github/workflows/ci.yml`; Dependabot does not track them, so
update them by hand and read the Playwright release notes, since each Playwright release supports only certain
Ubuntu versions); these do not add frontend runtime or build dependencies. `test-e2e.mjs` walks the
main journey in a real browser (demo import, filters, shareable address, entry drawer, Fetch
selection after a reload, stats). To run it locally against a release build on a fresh database:
`SERVER_CMD="rust/target/release/cpi-log-lens serve --port {port}" MOCK=true DB_PATH=/tmp/e2e/cpi.duckdb
PLAYWRIGHT_MODULE=<path to playwright/index.mjs> node scripts/test-e2e.mjs` (or start the app yourself and set
`CPI_LOG_LENS_URL` instead of `SERVER_CMD`).

The sample log of the demo tenant and `MOCK=true` is synthetic:
`python3 scripts/generate-sample-log.py` regenerates `rust/server/assets/trace_sample.log` (deterministic, the same
file every time). Its numbers (1,803 entries, 12 IFlows) are part of the contract.

The UI uses a small local SVG sprite and logo/favicon assets generated by a script. To regenerate
them, run `python3 scripts/build-icons.py`; this downloads the pinned
[`lucide-static` 0.468.0 archive](https://registry.npmjs.org/lucide-static/-/lucide-static-0.468.0.tgz),
verifies SHA-256
`d87c47325f0b2ac3ad2d6f056889da32b8f1216eafe4ed6534bc02786effe8cc`, and writes only the selected
icons plus the logo and SVG/32 px/180 px favicons into `frontend/`. No npm install or runtime
network request is used. The generated Lucide icons are covered by `frontend/lucide.LICENSE`.

The two design-system palettes and the dedicated ERROR/WARN/INFO/DEBUG colours live in
`scripts/tailwind.input.css`. `python3 scripts/check-contrast.py` prints and checks the foreground /
background ratios (4.5:1 for normal text, 3:1 for chart graphics and control borders) for both
themes. The Settings theme choice is stored only when explicitly set; System follows the OS.
Run `node scripts/test-theme.mjs` to verify persistence, system changes, and theme events without
installing frontend dependencies.

## Test-first

Behaviour changes are developed test-first. This is a rule for every change, not a suggestion:

1. **Red.** Write a test that describes the new or corrected behaviour and run it. It must fail, and
   for the right reason (the assertion, not a typo or an import error).
   - Bug fix: first a test that reproduces the bug. Never fix a bug without one.
   - Feature: a test for the observable behaviour (API response, stored rows, rendered state), not
     for the implementation.
2. **Green.** Write the smallest change that makes it pass, then run the whole suite.
3. **Refactor.** Clean up with the tests green. Refactoring and behaviour changes stay in separate
   commits.

Where the tests go: API behaviour in the contract suite (`contract/`), server internals in the Rust unit
tests next to the code (`cargo test`), frontend logic in a `scripts/test-*.mjs` script that CI runs. If a bug
cannot be fixed in the same change, pin it with a test marked `#[ignore = "<issue>: …"]` (Rust) or
`@pytest.mark.xfail(reason="<issue>: …", strict=True)` (contract suite) and remove the marker in the change that
fixes it.

Exceptions need a reason in the pull request: documentation, comments, dependency bumps, CSS-only or
copy changes, and CI or build configuration that has no test seam. Everything else without a test is
sent back in review.

The pull request description records the red step: the test name and the failure message it showed
before the change. Do not lower a coverage or quality gate to get a change through.

## Pull requests

- One logical change per pull request, branched from an up-to-date `main`.
- Branch names: `<type>/<short-description>`, e.g. `fix/stats-tenant-count`.
- Commit messages follow [Conventional Commits](https://www.conventionalcommits.org):
  `<type>(<scope>): <imperative summary>`. Types: `feat`, `fix`, `perf`, `refactor`, `test`, `docs`,
  `build`, `ci`, `chore`, `style`. Scopes: `api`, `db`, `fetch`, `parser`, `scheduler`, `ui`,
  `docker`, `ci`, `docs`. The body explains *why*. Release notes and versions are generated from
  these messages.
- Keep refactoring and behavior changes in separate commits.
- CI must pass (formatting, clippy, tests, coverage, dependency policy, contract suite, browser tests, image
  build and smoke test). Describe how you
  tested the change in the pull request, including the failing test from the [test-first](#test-first) step.
- Update the README configuration table when you add or change an environment variable.

## Reporting bugs

Use the issue templates. **Never include credentials, service keys or real log lines**; they can
contain customer data. Anonymize excerpts or reproduce with the demo data.

Security issues: see [SECURITY.md](SECURITY.md).

## Code of conduct

This project follows the [Contributor Covenant](CODE_OF_CONDUCT.md).
