# Rust feasibility spike: report (phase 1)

Status: **result of the spike, for the go/no-go decision**. Plan: `2026-12-10-desktop-app-design.md`.
The spike code is throwaway: branch `spike/rust-feasibility` (a small crate `spike/rust`, a Tauri shell
`spike/desktop`, Python helpers `spike/py`, and the measuring workflow `spike-rust`). It is not merged.

## Question

Can a Rust server replace the Python backend: same database files, same data, fast enough, one binary that also
runs in a native window on the desktop?

## Answer in one table

| Plan criterion | Result |
|---|---|
| Open a database file made by the Python app with `duckdb` 1.10506 (DuckDB 1.5.6) | Yes: `v1.5.6`, storage `v1.5.0+`, schema version 5, all 1,000,000 rows readable. Round trip works both ways: a file written by Rust opens in Python, and the ZSTD compression of `message` and `raw_line` is identical (18 ZSTD segments each), file size identical (28.6 MB). |
| Import 1M rows through the Arrow appender inside the scale-test limits | Yes: 2.8 s and +148 MB peak locally, 6.1 s and +176 MB on the Linux CI runner (limits: < 60 s, peak memory growth < 450 MB, DuckDB limit 256 MB). Python on the same file: 2.7 s, +191 MB. |
| Same rows as the Python importer | Yes: row by row identical for all columns but `id` and `imported_at` (0 rows differ in either direction, same ids 1 to 1,000,000). Parser: the same two regular expressions work in the Rust `regex` crate. |
| Queries of the scale test | All far below the limits (list page, level, IFlow, text search, count, stats): see below. |
| Serve the frontend and a few queries through axum | Yes: the real `frontend/` directory (index, JS modules, SVG, correct content types, 404 for unknown paths and for `..` paths), `/api/logs` with the filters and ILIKE escaping, a Server-Sent-Events stream. |
| Show it in a Tauri window | Yes (macOS, WKWebView). The window loads `http://127.0.0.1:<port>/` from the embedded server. |
| `localStorage` and clipboard in the system web view | `localStorage`: persists across app restarts (the origin includes the port, so the port must stay fixed). Clipboard: the page is a secure context; `navigator.clipboard.writeText` works on a click and fails without user gesture, and the `execCommand('copy')` fallback in `frontend/js/clipboard.js` works too. |
| Build time and size of the bundled DuckDB on CI runners | **Cold build without cache: 12 min (macOS), 14 min (Linux, 4 cores), 22 min (Windows).** Binary of the server alone: 51 MB on Linux (42 MB stripped), 44 MB on macOS, 30 MB on Windows. The build time is the real cost: the CI jobs need a cache for the compiled DuckDB (see below). |

## Numbers

Local machine (Apple silicon, 1,000,000 rows, DuckDB memory limit 256 MB, checkpoint threshold 64 MB as in the
scale test):

| | Python (app code) | Rust spike |
|---|---|---|
| Import of the 150 MB file | 2.7 s, +191 MB peak | 2.8 s, +148 MB peak |
| First list page | 4 ms | 4 ms |
| Level filter | 2 ms | 3 ms |
| IFlow filter | 11 ms | 2 ms |
| Text search (ILIKE) | 50 ms | 25 ms |
| Statistics (levels / per hour) | 17 ms for all five | 1 ms / 12 ms |

The Rust queries in the spike are the plain `ORDER BY timestamp DESC, id DESC LIMIT 101` forms, not the keyset
cursor logic with its count query. They show that the engine and the driver are as fast; the cursor logic is
phase 3 work, already pinned by the contract suite.

Binary sizes (release, thin LTO, one codegen setting, not tuned): server alone 43.5 MB (36.4 MB stripped), with the
Tauri shell 53.2 MB (43.0 MB stripped). Almost all of it is DuckDB. Incremental build after a change in the
spike code: 9 s. Cold build of DuckDB plus everything else on the local machine: 1 min 21 s wall (768 s CPU).

## What the spike found that the plan did not say

1. **Time zones.** The bundled DuckDB has no ICU extension (no `icu` feature), so `CURRENT_TIMESTAMP` and
   `TIMESTAMPTZ` work in UTC only. The Python build has ICU and uses the machine's zone: `imported_at` and
   `last_run_at` come out as `…+01` there, `…+00` from Rust. Two queries compare a naive `timestamp` with
   `CURRENT_TIMESTAMP - INTERVAL …` (`repositories/logs.py`, the 48-hour statistics window and the cleanup);
   with ICU the naive CPI timestamp is read in the machine's zone, which is only right where that zone is UTC
   (the Docker image). The contract suite pins neither format. Decision for phase 3: do not enable ICU, compute
   all cut-offs in UTC in Rust, write `last_run_at` as UTC, and check the two queries with a zone other than UTC
   (to be verified; it may already be a small bug in the Python app on a desktop in another zone).
2. **Appender needs typed columns.** `appender_with_columns` plus an Arrow `Timestamp(µs)` column works (and keeps
   the `id` sequence and `imported_at` default); passing text for the timestamp column does not. The parser
   converts the timestamp itself.
3. **Build dependencies.** `libduckdb-sys` pulls `ureq`, `flate2` and `tar` only at build time (for its optional
   download of prebuilt libraries). No effect on the binary. `cargo deny` in phase 2 has to allow their licences.
4. **One bundle, one storage.** An unbundled binary and a `.app` bundle do not share web view storage. The desktop
   app must be a proper bundle with a fixed identifier and a fixed preferred port; the plan already says so.
5. **The spike server has no host and origin checks**, on purpose (throwaway, loopback only, never released). The
   Python app refuses foreign `Host` headers (DNS rebinding) and cross-origin writes; the contract suite pins both
   (`test_security.py`). In phase 2 they come with the server skeleton, before any route, and the parity gate fails
   without them. A desktop app is a bigger target than a container, because every web page the user opens can
   try `http://127.0.0.1:47831`; a per-launch token is an option for phase 10.
6. **Not tested here:** Windows (WebView2) and Linux (WebKitGTK) windows, auto-update, signing, the real UI against
   the real API (the spike serves two endpoints; the stylesheet `tailwind.css` is built in the Docker image, so the
   desktop build has to run `scripts/build-css.sh` too).

## Recommendation

**Go**, with the Python backend staying in place until the parity gate (phase 6) is green, as planned. The two
risks that remain are not about feasibility: the amount of work (4,500 lines of Python, 28 endpoints, now covered by
326 contract tests) and the web view differences on Windows and Linux, which phase 8 tests early.

## Measured on CI runners (GitHub Actions, workflow `spike-rust`, run 48729949890, all three jobs green)

Linux (`ubuntu-latest`, 4 cores, 16 GB, Rust 1.100.1), 1,000,000 rows, same files and limits as the local run:

| | Python (app code) | Rust spike |
|---|---|---|
| Import of the 150 MB file | 7.8 s | 6.1 s, +176 MB peak (limits: 60 s, 450 MB) |
| First list page | 12 ms | 15 ms |
| Level filter | 9 ms | 8 ms |
| IFlow filter | 44 ms | 7 ms |
| Text search (ILIKE) | 259 ms | 111 ms (limit 2 s) |
| Statistics | 74 ms for all five | 3 ms / 58 ms |

- Both importers stored identical rows (0 rows only in one of them, 0 rows with the same id but different content);
  Python opened the file written by Rust; file size 28.6 MB (Rust) against 28.8 MB (Python).
- The axum server answered `/healthz`, `/`, `/js/api.js`, `/api/stats` and `/api/logs?grep=needle` with the right
  status codes and content types.
- Cold builds (`cargo build --release --locked`, no cache): **Linux 842 s, macOS 732 s, Windows 1298 s.** Nearly
  all of it is compiling DuckDB's C++ sources. Locally, with 10 or more cores, the same takes 81 s.

What this means for the plan:

- A cold build must not run on every pull request. Phase 2 has to cache the compiled DuckDB (the `Swatinem/rust-cache`
  action keyed on `Cargo.lock`, or sccache); with a warm cache only the changed crates build (9 s locally). The
  alternative is a prebuilt `libduckdb` (the crate's linked mode), at the price of a second binary to pin and
  verify. Decide in phase 2 by measuring both on CI.
- The release build and the desktop installers run on tag or release only, where 15 to 25 minutes are acceptable.
- Windows is the slowest and the one with the least test coverage so far: build it early (phase 2), not in phase 8.

