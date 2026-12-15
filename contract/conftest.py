"""Harness: starts the server under test as a real process and talks plain HTTP to it.

Which server runs is decided by two environment variables, so the same suite checks any
implementation of the API:

    CONTRACT_SERVER_CMD   command that starts the server; `{port}` is replaced by a free port. It must
                          run the server itself, not through a wrapper that would outlive a signal.
                          Default: the release build of the server in this repository,
                          `rust/target/release/cpi-log-lens serve --port {port}` (build it first with
                          `cargo build --release -p cpi-log-lens` in rust/).
    CONTRACT_SERVER_CWD   working directory of that command. Default: the repository root, so that the
                          server finds the UI in `frontend/`.
    CONTRACT_SCOPE_FILE   optional: a text file with one test id prefix per line (`#` starts a comment). Only
                          tests whose id starts with one of them run. For a server that does not implement
                          the whole API yet. Without it, everything runs.

The server is configured only through environment variables (the names the README documents):
DB_PATH, LOGS_DIR, BACKUP_DIR, TENANTS_CONFIG, LOG_LEVEL, ... Every test module gets a server with
a fresh data directory; state is reset between the tests of a module."""

import os
import shlex
import signal
import socket
import subprocess
import time
from collections.abc import Iterator
from dataclasses import dataclass, field
from pathlib import Path

import httpx
import pytest

from mock_cpi import MockCpi, MockServer

ROOT = Path(__file__).resolve().parent
DEFAULT_CWD = ROOT.parent
DEFAULT_BINARY = DEFAULT_CWD / "rust" / "target" / "release" / "cpi-log-lens"
DEFAULT_CMD = f"{shlex.quote(str(DEFAULT_BINARY))} serve --port {{port}}"
START_TIMEOUT_S = 90
STOP_TIMEOUT_S = 60


def free_port() -> int:
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


@dataclass
class Server:
    """One server process with its own data directory."""

    data: Path
    env: dict[str, str]
    port: int = 0
    proc: subprocess.Popen | None = None
    log_path: Path = field(init=False)

    def __post_init__(self) -> None:
        self.log_path = self.data / "server.log"

    @property
    def url(self) -> str:
        return f"http://127.0.0.1:{self.port}"

    def start(self, port: int | None = None) -> None:
        self.port = port or free_port()
        cmd = os.environ.get("CONTRACT_SERVER_CMD", DEFAULT_CMD).format(port=self.port)
        cwd = os.environ.get("CONTRACT_SERVER_CWD", str(DEFAULT_CWD))
        env = {k: v for k, v in os.environ.items() if k not in ("VIRTUAL_ENV", "UV_PROJECT_ENVIRONMENT")}
        env.update(self.env)
        self.data.mkdir(parents=True, exist_ok=True)
        log = self.log_path.open("ab")
        self.proc = subprocess.Popen(
            shlex.split(cmd), cwd=cwd, env=env, stdout=log, stderr=subprocess.STDOUT, start_new_session=True
        )
        self._wait_ready()

    def _wait_ready(self) -> None:
        deadline = time.monotonic() + START_TIMEOUT_S
        while time.monotonic() < deadline:
            assert self.proc is not None
            if self.proc.poll() is not None:
                raise RuntimeError(f"the server exited with {self.proc.returncode} at start:\n{self.log_tail()}")
            try:
                if httpx.get(f"{self.url}/readyz", timeout=2).status_code == 200:
                    return
            except httpx.TransportError:
                pass
            time.sleep(0.1)
        raise RuntimeError(f"the server did not become ready in {START_TIMEOUT_S} s:\n{self.log_tail()}")

    def stop(self) -> int | None:
        """Graceful stop (SIGTERM); returns the exit code."""
        if self.proc is None or self.proc.poll() is not None:
            return self.proc.returncode if self.proc else None
        self.proc.send_signal(signal.SIGTERM)
        try:
            return self.proc.wait(timeout=STOP_TIMEOUT_S)
        except subprocess.TimeoutExpired:
            self.kill()
            return self.proc.returncode

    def kill(self) -> None:
        """Stop without a chance to clean up (power loss)."""
        if self.proc is not None and self.proc.poll() is None:
            os.killpg(self.proc.pid, signal.SIGKILL)  # the whole process group, in case of child processes
            self.proc.wait()

    def restart(self) -> None:
        self.stop()
        self.start()

    def log_tail(self, lines: int = 40) -> str:
        if not self.log_path.exists():
            return ""
        return "\n".join(self.log_path.read_text(errors="replace").splitlines()[-lines:])


class ServerFactory:
    """Makes servers with their own data directory and stops them all when closed."""

    def __init__(self, tmp_path_factory: pytest.TempPathFactory) -> None:
        self._tmp = tmp_path_factory
        self._servers: list[Server] = []

    def __call__(
        self, name: str = "server", files: dict[str, str] | None = None, start: bool = True, **env: str
    ) -> Server:
        """`files` are written into the data directory before the start (relative path -> text)."""
        data = self._tmp.mktemp(name)
        for relative, text in (files or {}).items():
            (data / relative).parent.mkdir(parents=True, exist_ok=True)
            (data / relative).write_text(text)
        base = {
            "DB_PATH": str(data / "cpi.duckdb"),
            "LOGS_DIR": str(data / "logs"),
            "BACKUP_DIR": str(data / "backups"),
            "TENANTS_CONFIG": str(data / "tenants.jsonc"),
            "LOG_LEVEL": "warning",
            "MOCK": "false",
            "RETENTION_DAYS": "0",
        }
        server = Server(data=data, env=base | env)
        self._servers.append(server)
        if start:
            server.start()
        return server

    def close(self) -> None:
        for server in self._servers:
            server.stop()


@pytest.fixture(scope="session")
def server_ready() -> None:
    if "CONTRACT_SERVER_CMD" not in os.environ and not DEFAULT_BINARY.is_file():
        pytest.exit(
            f"{DEFAULT_BINARY} does not exist: build it with `cargo build --release -p cpi-log-lens` in rust/, "
            "or set CONTRACT_SERVER_CMD",
            returncode=2,
        )


@pytest.fixture
def make_server(tmp_path_factory, server_ready) -> Iterator[ServerFactory]:
    """Factory for servers of one test; they are stopped when the test ends."""
    factory = ServerFactory(tmp_path_factory)
    yield factory
    factory.close()


@pytest.fixture(scope="module")
def server(tmp_path_factory, server_ready) -> Iterator[Server]:
    """A server for the tests of one module."""
    factory = ServerFactory(tmp_path_factory)
    yield factory()
    factory.close()


@pytest.fixture(scope="session")
def mock_cpi_server() -> Iterator[MockCpi]:
    cpi = MockCpi()
    mock = MockServer(cpi, free_port())
    mock.start()
    yield cpi
    mock.stop()


@pytest.fixture
def cpi(mock_cpi_server: MockCpi) -> MockCpi:
    """The mock CPI, reset for this test. Tenants that point to it: `cpi.tenant("id")`."""
    mock_cpi_server.reset()
    return mock_cpi_server


class Api(httpx.Client):
    """An HTTP client for one server, with the calls most tests need."""

    def __init__(self, server: Server) -> None:
        super().__init__(base_url=server.url, timeout=60)
        self.server = server

    def add_tenant(self, body: dict) -> None:
        res = self.post("/api/tenants", json=body)
        assert res.status_code == 201, res.text

    def wait_job(self, max_seconds: float = 30) -> dict:
        """Poll /api/fetch/status until the job is no longer running."""
        deadline = time.monotonic() + max_seconds
        while True:
            status = self.get("/api/fetch/status").json()
            if status["status"] != "running":
                return status
            if time.monotonic() > deadline:
                raise AssertionError(f"the fetch job is still running: {status}")
            time.sleep(0.05)

    def start_fetch(self, **body) -> str:
        res = self.post("/api/fetch", json=body)
        assert res.status_code == 200, res.text
        assert res.json()["ok"] is True
        return res.json()["job_id"]

    def fetch(self, **body) -> dict:
        """Start a fetch job and wait for it to end; returns the final status."""
        self.start_fetch(**body)
        return self.wait_job()

    def logs(self, **params) -> dict:
        res = self.get("/api/logs", params=params)
        assert res.status_code == 200, res.text
        return res.json()

    def entries(self, **params) -> list[dict]:
        """All matching entries, newest first (one big page)."""
        return self.logs(page_size=500, **params)["items"]

    def query(self, **body) -> dict:
        res = self.post("/api/query", json=body)
        assert res.status_code == 200, res.text
        return res.json()

    def reset(self) -> None:
        """Back to an empty app: no running job, tenants (with their data), schedules, entries, history, backups.

        With CONTRACT_SCOPE_FILE a server may not have every endpoint yet; what answers 404 or 405 is left out of
        the reset (it has no state to reset). A complete server must answer all of them."""
        scoped = bool(os.environ.get("CONTRACT_SCOPE_FILE"))

        def call(method: str, path: str, **kwargs) -> httpx.Response | None:
            res = self.request(method, path, **kwargs)
            if scoped and res.status_code in (404, 405):
                return None
            return res

        if call("POST", "/api/fetch/cancel") is not None:
            self.wait_job()
        schedules = call("GET", "/api/schedules")
        for schedule in schedules.json() if schedules is not None else []:
            self.delete(f"/api/schedules/{schedule['id']}")
        for tenant in self.get("/api/tenants").json():
            self.delete(f"/api/tenants/{tenant['id']}", params={"purge": "true"})
        cleared = call("POST", "/api/db/clear")
        assert cleared is None or cleared.status_code == 200
        for backup in (self.server.data / "backups").glob("*.duckdb"):
            backup.unlink()  # backups are files the server writes; a test starts without those of earlier tests


@pytest.fixture
def client(server: Server) -> Iterator[httpx.Client]:
    """A plain HTTP client for the module's server. Unlike `api` it does not reset anything first, so it also
    works against a server that has no tenants, schedules or database endpoints yet."""
    with httpx.Client(base_url=server.url, timeout=60) as http:
        yield http


def pytest_collection_modifyitems(config, items):
    scope_file = os.environ.get("CONTRACT_SCOPE_FILE")
    if not scope_file:
        return
    lines = (line.split("#", 1)[0].strip() for line in Path(scope_file).read_text().splitlines())
    prefixes = tuple(line for line in lines if line)
    selected = [item for item in items if item.nodeid.startswith(prefixes)]
    config.hook.pytest_deselected(items=[item for item in items if item not in selected])
    items[:] = selected


@pytest.fixture
def api(server: Server) -> Iterator[Api]:
    """HTTP client for the module's server, which is empty at the start of every test."""
    client = Api(server)
    client.reset()
    yield client
    client.close()
