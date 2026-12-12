# Contract tests

Black-box tests of the CPI Log Lens HTTP API. They start the server as a real process, talk plain HTTP to it
and never import its code, so they check any implementation of the API, whatever language it is written in.
Today that is the Python backend in `../backend`.

They pin what users, the UI and external tools (scripts, LLM tool use) depend on: paths, status codes, JSON
field names and types, ordering, paging, filters, the texts of the errors the UI shows, what is stored where,
and what survives a restart. They do not pin internals or incidental details such as the exact timestamp
format of `created_at`, the wording of `hint` texts, or the other fields of a validation error (only `loc`
and `msg`, which the UI uses).

## Run

```bash
cd contract
uv run --locked pytest          # about 1.5 minutes; starts a server per test module
uv run --locked pytest test_logs.py -k cursor
```

By default the server under test is the Python backend (`uv sync --locked` runs in `../backend` first). To test
another implementation, say how to start it:

```bash
CONTRACT_SERVER_CMD="/path/to/server --port {port}" CONTRACT_SERVER_CWD=/some/dir uv run --locked pytest
```

`CONTRACT_SCOPE_FILE=<file>` runs only the tests listed in the file (one test id prefix per line, `#` starts a
comment), for a server that does not implement the whole API yet. The Rust server needed one while it was built
phase by phase; today it passes everything, and CI runs the whole suite against it. With a scope file, the reset
between tests of the `api` fixture skips the endpoints a server does not have yet (404 or 405), and the `client`
fixture serves the stateless tests, so they run against a server that does not have tenants or a database yet.

`{port}` is replaced by a free loopback port. The command must run the server itself, not a wrapper that
would outlive a signal. The tests stop it with `SIGTERM` (and kill it with `SIGKILL` for the crash tests).

## What a server has to do

It is configured only through environment variables, as the README of the repository lists them. The tests
set `DB_PATH`, `LOGS_DIR`, `BACKUP_DIR`, `TENANTS_CONFIG` (all inside a fresh temporary directory),
`LOG_LEVEL`, `MOCK`, `RETENTION_DAYS`, and for individual tests `ALLOWED_HOSTS`, `CORS_ORIGINS`, `FRONTEND_DIR`,
`LOG_FORMAT`, `TENANTS_SEED_MODE`, `FETCH_CONCURRENCY` and a few invalid values. It must listen on the port it
was given (uvicorn: `--port`), answer `/readyz` when it is ready, shut down cleanly on `SIGTERM` (including a
database checkpoint) and serve the UI from the repository's `frontend` directory.

The demo tenant and `MOCK=true` import the bundled sample logs (`backend/mock`), so the numbers for them (1,803
entries, the level distribution, the 12 IFlows) are part of the contract.

## How it is built

- `conftest.py` starts and stops servers (`make_server`, `server`, `Api`). One server per test module; the
  `api` fixture empties it before each test (tenants with their data, schedules, entries, run history).
  Tests that need their own configuration, restarts or crashes make a server of their own.
- `mock_cpi.py` is a mock of the SAP Cloud Integration token endpoint and LogFiles API, served over real HTTP
  on a loopback port. Regular tenants point to it (`cpi.tenant("id")`); status codes, delays and credentials
  are set per test. It is independent of the server's code.
- `helpers.py` has the synthetic log lines (all data is made up), `seed()` and the shared assertions.
- `golden/query_schema.json` is the exact answer of `GET /api/query/schema` without tenants; external tools
  depend on it.

## Adding a test

Write down what the API promises, in terms of requests and answers. If the behaviour is not decided yet, decide
it first and say so in the pull request. A new endpoint, field, filter or error gets a contract test in the same
change, before the code (see CONTRIBUTING, "Test-first").

## Known gaps

Behaviour that takes minutes or needs special conditions is covered by the unit tests of the implementation
instead, not here: a due schedule that finds a fetch running tries again after a minute; retention retries after
five minutes; the run history keeps the newest 1,000 runs; database busy/timeout answers (503 with
`Retry-After`); the storage format upgrade (`DB_STORAGE_UPGRADE`) and the migration of databases from older
versions; TLS errors and timeouts of the connection test.
