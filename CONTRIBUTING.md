# Contributing

Thanks for your interest in improving CPI Log Lens.

## Development setup

Requirements: Docker. To run the backend directly, [uv](https://docs.astral.sh/uv/) (it installs a
matching Python if needed). For the Rust server, a Rust toolchain (see `rust/README.md`).

```bash
# Live reload of the Python backend and the frontend from the working tree
# (compose.dev.yaml builds Dockerfile.python; the default image, Dockerfile, is the Rust server)
docker compose -f docker-compose.yml -f compose.dev.yaml up --build

# The Rust server (no live reload; the first build compiles DuckDB, a few minutes)
cd rust && FRONTEND_DIR=../frontend MOCK=true cargo run -- serve
```

Try your changes without a CPI tenant: use **Try demo data** on the start page, or run with
`MOCK=true`.

Without Docker:

```bash
cd backend
uv sync        # .venv with the locked dependencies and the dev tools
DB_PATH=../data/cpi_logs.duckdb LOGS_DIR=../data/logs TENANTS_CONFIG=../config/tenants.jsonc \
  uv run uvicorn app.main:app --reload --port 8080
```

Python dependencies are declared in `backend/pyproject.toml` and pinned, including all transitive
packages, in `backend/uv.lock`. After changing them, run `uv lock` and commit both files; CI and the
image build fail if the lock file is out of date.

Before pushing, run the checks CI runs (in `backend/`):

```bash
uv run ruff check .      # lint (add --fix for automatic fixes)
uv run ruff format .     # formatting
uv run mypy .            # type check
uv run pytest --cov      # tests; fails below the 95 % coverage gate or when one test runs over 60 s
```

**Schema changes** go into a new migration file in `backend/app/migrations/` with the next number:
`vNNNN_<what>.sql`, or `vNNNN_<what>.py` with an `upgrade(conn)` function for data changes. Each
migration runs once, in its own transaction, recorded in `schema_version`. Never edit a migration
that has been released; add a new one. Until the Python backend is removed, register the migration in `rust/server/src/db/migrations.rs` as
well (a `.sql` file is shared through `include_str!`, a `.py` file is ported); a Rust test fails when the two lists differ.

The HTTP API also has black-box **contract tests** in `contract/` (`cd contract && uv run --locked pytest`, about
a minute and a half). They start the server as a real process and talk plain HTTP to it, so they describe what
the API promises independently of how it is implemented. A change to an endpoint, a field, a filter or an error
gets a contract test as well; see `contract/README.md`.

The Rust implementation that replaces the Python backend (plan:
`docs/superpowers/specs/2026-12-10-desktop-app-design.md`) lives in `rust/`; see `rust/README.md` for its checks.
Since phase 7 the Docker image is the Rust server. The Python backend stays the reference until phase 9: the contract
tests decide what is right, and it stays buildable as `Dockerfile.python` (the `python` image, an escape hatch).

**Docker images.** `docker build -t cpi-log-lens .` builds the Rust image (`Dockerfile`), `docker build -f
Dockerfile.python -t cpi-log-lens:python .` the Python one. Each has its own allow-list ignore file
(`Dockerfile.dockerignore`, `Dockerfile.python.dockerignore`; BuildKit reads them instead of `.dockerignore`):
a file the build needs must be allowed there. The Rust build compiles the dependencies in a layer of their own, so a
change to Rust sources rebuilds in seconds, while a change to `Cargo.lock` or a manifest compiles DuckDB again (a few
minutes). The server crate embeds a few files of the Python backend (`backend/app/migrations/*.sql`,
`backend/mock/trace_sample.log`); they are in the Rust build context for that reason. The `image` job of `ci.yml`
builds both images, runs the same smoke test, axe audit and end-to-end journey against each container and scans each
with Trivy. The runtime image has no curl or Python: `cpi-log-lens healthcheck` is the `HEALTHCHECK`.

Tests live in `backend/tests/`. `uv run pytest -m perf` runs the scale tests (`tests/test_scale.py`, 1 million
entries, about 5 s): importing a 150 MB file with a small DuckDB memory limit must not grow the process by anything
like the file size, and the common queries must stay fast. CI runs them; the normal run skips them. Each test gets a fresh DuckDB file and a started app, called through
httpx without a server; CPI requests go to an in-process fake CPI server (`app/cpi/fake.py`), so no
tenant is needed. Use synthetic log lines only (`log_line()` / `numbered_lines()`). A known bug can be pinned
with `@pytest.mark.xfail(reason="<finding or issue>: …")`; xfail is strict, so remove the marker in the
change that fixes it.

The frontend JavaScript has no build step: `frontend/js/` holds native ES modules (`api.js` for all
API calls, Alpine stores in `stores/`, one component per page in `pages/`, see
[ADR 7](docs/adr/0007-frontend-es-modules.md)). Alpine and Chart.js are vendored in
`frontend/vendor/`. Tailwind CSS 4 and daisyUI 5 are compiled into the ignored
`frontend/tailwind.css` with the pinned standalone CLI and plugin; no Node.js or npm is needed.
Docker builds the stylesheet into the image, and the development Compose file watches frontend
sources and rebuilds it. To build it directly, run `scripts/build-css.sh`. Run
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
smoke-test container with Chromium via Playwright (pinned test-only versions: axe-core 4.14.1,
Playwright 1.66.0, set in the `image` job of `.github/workflows/ci.yml`; Dependabot does not track them, so
update them by hand and read the Playwright release notes, since each Playwright release supports only certain
Ubuntu versions); these do not add frontend runtime or build dependencies. `test-e2e.mjs` walks the
main journey in a real browser (demo import, filters, shareable address, entry drawer, Fetch
selection after a reload, stats). To run it locally, start the app (for example with a fresh
`DB_PATH`) and run
`CPI_LOG_LENS_URL=http://127.0.0.1:8080 PLAYWRIGHT_MODULE=<path to playwright/index.mjs> node scripts/test-e2e.mjs`.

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

Where the tests go: backend behaviour in `backend/tests/` (`uv run pytest`), frontend logic in a
`scripts/test-*.mjs` script that CI runs. If a bug cannot be fixed in the same change, pin it with
`@pytest.mark.xfail(reason="<issue>: …")` (strict, see above).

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
- CI must pass (lint, formatting, type check, tests, dependency audit, image builds and smoke tests). Describe how you
  tested the change in the pull request, including the failing test from the [test-first](#test-first) step.
- Update the README configuration table when you add or change an environment variable.

## Reporting bugs

Use the issue templates. **Never include credentials, service keys or real log lines**; they can
contain customer data. Anonymize excerpts or reproduce with the demo data.

Security issues: see [SECURITY.md](SECURITY.md).

## Code of conduct

This project follows the [Contributor Covenant](CODE_OF_CONDUCT.md).
