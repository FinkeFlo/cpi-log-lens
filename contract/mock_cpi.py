"""A mock of the SAP Cloud Integration OAuth token endpoint and LogFiles OData API, served over
real HTTP on a loopback port, so that the server under test makes real requests to it.

Behaviour (the same the app's own fake has): the token endpoint answers with a bearer token;
`GET /api/v1/LogFiles` lists files (filtered by `LogFileType`); `$value` streams a file. Status
codes, a delay and credentials can be set per test to exercise errors and retries."""

import asyncio
import base64
import re
import threading
import time
from dataclasses import dataclass, field

import uvicorn
from starlette.applications import Starlette
from starlette.requests import Request
from starlette.responses import JSONResponse, Response
from starlette.routing import Route


@dataclass
class MockFile:
    content: bytes
    log_type: str = "trace"
    application: str = "sample"
    size: int | None = None  # announced size; defaults to len(content)
    last_modified_ms: int | None = None  # default: the time of the listing


@dataclass
class MockCpi:
    files: dict[str, MockFile] = field(default_factory=dict)
    token_status: int = 200
    # Client ID and secret the token endpoint accepts (401 for others); None: any.
    credentials: tuple[str, str] | None = None
    # Answer of the token endpoint with status 200 instead of a token (for "unexpected response" cases).
    token_body: dict | str | None = None
    list_status: int = 200
    # Answer of the file list with status 200 instead of the OData list (e.g. a login page).
    list_body: str | None = None
    # File name -> HTTP status per download attempt; once used up, downloads succeed.
    download_status: dict[str, list[int]] = field(default_factory=dict)
    download_delay: float = 0.0
    # "token", "list" and "download <name>", in the order received.
    requests: list[str] = field(default_factory=list)
    # Port the mock listens on (set by serve()).
    port: int = 0

    def __post_init__(self) -> None:
        self.app = Starlette(
            routes=[
                Route("/oauth/token", self._token, methods=["POST"]),
                Route("/api/v1/{rest:path}", self._odata, methods=["GET"]),
            ]
        )

    # ── test API ──
    @property
    def url(self) -> str:
        return f"http://127.0.0.1:{self.port}"

    @property
    def token_url(self) -> str:
        return f"{self.url}/oauth/token"

    def reset(self) -> None:
        self.files.clear()
        self.token_status = 200
        self.credentials = None
        self.token_body = None
        self.list_status = 200
        self.list_body = None
        self.download_status.clear()
        self.download_delay = 0.0
        self.requests.clear()

    def add(self, name: str, lines: list[str], **kw) -> MockFile:
        f = MockFile(content=("\n".join(lines) + "\n").encode(), **kw)
        self.files[name] = f
        return f

    def append(self, name: str, lines: list[str]) -> None:
        """Grow a file the way a log file grows during the day."""
        self.files[name].content += ("\n".join(lines) + "\n").encode()

    def tenant(self, tenant_id: str = "mock", **overrides) -> dict:
        """A tenant body for POST /api/tenants that points to this mock."""
        body = {
            "id": tenant_id,
            "name": tenant_id.title(),
            "api_url": self.url,
            "oauth_url": self.token_url,
            "client_id": "client",
            "client_secret": "secret",
        }
        return body | overrides

    # ── endpoints ──
    async def _token(self, request: Request) -> Response:
        self.requests.append("token")
        if self.token_status != 200:
            return JSONResponse({"error": "unauthorized"}, status_code=self.token_status)
        if self.credentials is not None:
            expected = "Basic " + base64.b64encode(":".join(self.credentials).encode()).decode()
            if request.headers.get("authorization") != expected:
                return JSONResponse({"error": "unauthorized"}, status_code=401)
        if self.token_body is not None:
            if isinstance(self.token_body, str):
                return Response(self.token_body, media_type="text/html")
            return JSONResponse(self.token_body)
        return JSONResponse({"access_token": "mock-token", "expires_in": 3600})

    async def _odata(self, request: Request) -> Response:
        rest = request.path_params["rest"]
        if rest == "LogFiles":
            return self._list(request)
        m = re.match(r"LogFiles\(Name='([^']*)',Application='([^']*)'\)/\$value$", rest)
        if not m:
            return JSONResponse({"error": "not found"}, status_code=404)
        name = m.group(1)  # Starlette has already percent-decoded the path
        self.requests.append(f"download {name}")
        await asyncio.sleep(self.download_delay)
        statuses = self.download_status.get(name)
        if statuses:
            status = statuses.pop(0)
            if status != 200:
                return JSONResponse({"error": "boom"}, status_code=status)
        f = self.files.get(name)
        if f is None:
            return JSONResponse({"error": "not found"}, status_code=404)
        return Response(f.content, media_type="application/octet-stream")

    def _list(self, request: Request) -> Response:
        self.requests.append("list")
        if self.list_status != 200:
            return JSONResponse({"error": "boom"}, status_code=self.list_status)
        if self.list_body is not None:
            return Response(self.list_body, media_type="text/html")
        m = re.search(r"LogFileType eq '([^']*)'", request.query_params.get("$filter", ""))
        log_type = m.group(1) if m else None
        now_ms = int(time.time() * 1000)
        results = [
            {
                "Name": name,
                "Application": f.application,
                "LogFileType": f.log_type,
                "NodeScope": "worker",
                "Size": f.size if f.size is not None else len(f.content),
                "LastModified": f"/Date({f.last_modified_ms if f.last_modified_ms is not None else now_ms})/",
            }
            for name, f in self.files.items()
            if log_type is None or f.log_type == log_type
        ]
        return JSONResponse({"d": {"results": results}})


class MockServer:
    """Runs a MockCpi in a thread on a free loopback port."""

    def __init__(self, cpi: MockCpi, port: int) -> None:
        self.cpi = cpi
        cpi.port = port
        config = uvicorn.Config(cpi.app, host="127.0.0.1", port=port, log_level="warning", lifespan="off")
        self._server = uvicorn.Server(config)
        self._thread = threading.Thread(target=self._server.run, name="mock-cpi", daemon=True)

    def start(self) -> None:
        self._thread.start()
        deadline = time.monotonic() + 10
        while not self._server.started:
            if time.monotonic() > deadline:
                raise RuntimeError("the mock CPI server did not start")
            time.sleep(0.02)

    def stop(self) -> None:
        self._server.should_exit = True
        self._thread.join(timeout=10)
