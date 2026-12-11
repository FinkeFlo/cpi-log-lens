"""Asks the Python backend and the Rust server the same questions about the same database and compares the answers.

The contract tests that look at the log list, the query API and the statistics fill the database with a fetch, which
the Rust server cannot do yet. This script covers the same ground differently: it builds a database of synthetic
entries, records the Python backend's answers to a long list of requests, and the Rust test
(`rust/server/tests/python_logs.rs`) replays the requests against its own server on the same file.

    make <dir>      create <dir>/diff.duckdb: tenants and about 500 synthetic entries
    answers <dir>   start the Python app on a copy of that file, send the requests, write <dir>/answers.json

CI runs: make, answers, `CPI_DIFF_DIR=<dir> cargo test --test python_logs` (see .github/workflows/rust.yml).
Run it from backend/ with PYTHONPATH=. so that `app` is importable. Times are UTC (TZ=UTC), like in the Rust server.
"""

import json
import os
import shutil
import sys
from datetime import UTC, datetime, timedelta
from pathlib import Path

os.environ["TZ"] = "UTC"  # before DuckDB loads: the Python backend then reads times like the Rust server does

import duckdb

from app import migrations

BASE = datetime(2026, 1, 15, 8, 0, 0)
LEVELS = ["INFO", "ERROR", "WARN", "DEBUG", "error", "Info", "INFO", "ERROR", "INFO", "INFO"]
IFLOWS = ["Order_Sync", "order_export", "Pay_Flow", "Odd%Name", "Back\\Slash", None, "", "Order_Sync", "Pay_Flow"]
LOGGERS = ["com.sap.Alpha", "org.other.Gamma", "com.sap.Beta"]
MESSAGES = [
    "Order {i} received",
    "Failed: 50% done_ maybe ({i})",
    "Retry later {i}",
    "lower case DONE {i}",
    "grüße ✓ {i}",
    "plain {i}",
]


def stamp(value: datetime) -> str:
    return value.isoformat(sep=" ")


def rows(now: datetime) -> list[tuple]:
    out = []
    for i in range(300):  # three entries share each second: ties the id has to break
        ts = BASE + timedelta(seconds=i // 3)
        out.append(
            (
                "alpha",
                "trace",
                f"a{i // 100}.log",
                stamp(ts),
                LEVELS[i % 10],
                LOGGERS[i % 3],
                IFLOWS[i % 9],
                MESSAGES[i % 6].format(i=i),
                f"192.0.2.{i % 7}",
                str(i % 3),
                f"raw {i}" if i % 4 else None,
            )
        )
    for i in range(120):  # another tenant and log type, some times with fractions of a second
        ts = datetime(2026, 1, 16, 9, 0, 0) + timedelta(
            seconds=i * 11, microseconds=123456 if i % 10 == 0 else 500000 if i % 25 == 0 else 0
        )
        out.append(
            (
                "beta",
                "http",
                "b0.log",
                stamp(ts),
                LEVELS[(i * 3) % 10],
                LOGGERS[i % 2],
                IFLOWS[(i * 5) % 9],
                MESSAGES[(i * 5) % 6].format(i=i),
                None,
                "1",
                None,
            )
        )
    # recent entries: the 24-hour default of a text search and the 48-hour timeline look at these
    for hours, level, message in [
        (1, "ERROR", "needle recent"),
        (3, "ERROR", "needle recent"),
        (3, "ERROR", "needle recent two"),
        (30, "ERROR", "needle old"),
        (40, "INFO", "needle older"),
        (20, "WARN", "needle recent warn"),
        (47, "ERROR", "needle edge"),
        (60, "ERROR", "needle too old"),
    ]:
        ts = (now - timedelta(hours=hours)).replace(minute=30, second=0, microsecond=0)
        out.append(
            ("alpha", "trace", "recent.log", stamp(ts), level, "com.sap.Alpha", "Recent_Flow", message, None, "1", None)
        )
    return out


def make(directory: Path) -> None:
    path = directory / "diff.duckdb"
    path.unlink(missing_ok=True)
    conn = duckdb.connect(str(path), config={"storage_compatibility_version": "v1.5.0"})
    migrations.migrate(conn, "differential")
    for tenant in (("alpha", "Alpha"), ("beta", "Beta")):
        conn.execute(
            "INSERT INTO tenants (id, name, api_url, oauth_url, client_id, client_secret) "
            "VALUES (?, ?, 'https://x.example', 'https://x.example/t', 'c', 's')",
            list(tenant),
        )
    conn.executemany(
        "INSERT INTO logs (tenant, log_type, filename, timestamp, level, logger, iflow, message, ip, node, raw_line) "
        "VALUES (?, ?, ?, CAST(? AS TIMESTAMP), ?, ?, ?, ?, ?, ?, ?)",
        rows(datetime.now(UTC).replace(tzinfo=None)),
    )
    conn.execute("CHECKPOINT")
    print(f"made {path}: {conn.execute('SELECT count(*) FROM logs').fetchone()[0]} entries")
    conn.close()


class Recorder:
    """Sends requests to the Python app and keeps request and answer."""

    def __init__(self, client) -> None:
        self.client = client
        self.answers: list[dict] = []

    def __call__(self, method: str, path: str, body=None, raw=None, loose: tuple[str, ...] = ()) -> dict:
        res = (
            self.client.request(method, path, json=body)
            if raw is None
            else self.client.request(method, path, content=raw)
        )
        try:
            answer = res.json()
        except ValueError:
            answer = None
        self.answers.append(
            {
                "method": method,
                "path": path,
                "body": body,
                "raw": raw,
                "status": res.status_code,
                "json": answer,
                "loose": list(loose),
            }
        )
        return answer


def requests(call: Recorder) -> None:
    get = lambda path, **kw: call("GET", path, **kw)  # noqa: E731

    # paging by number, and the shape of an answer
    for query in [
        "",
        "?page_size=10",
        "?page_size=500",
        "?page=2&page_size=50",
        "?page=3&page_size=50",
        "?page=9&page_size=50",
        "?page=1&page_size=7&count=false",
        "?page=2&page_size=7&count=false",
        "?count=false",
        "?count=0",
        "?count=no",
        "?page_size=0",
        "?page_size=501",
        "?page=0",
        "?page=1000001",
        "?page=x",
        "?count=maybe",
        "?page_size=1.5",
    ]:
        get(f"/api/logs{query}")

    # cursors: walk the whole list newest to oldest, and back from the oldest page
    for size in (7, 37, 100):
        cursor, first = None, True
        while first or cursor:
            first = False
            page = get(f"/api/logs?page_size={size}" + (f"&cursor={cursor}" if cursor else ""))
            cursor = page["older_cursor"]
    for count in ("true", "false"):
        get(f"/api/logs?page=9&page_size=50&count={count}")
        page = get(f"/api/logs?page=8&page_size=50&count={count}")
        cursor = page["newer_cursor"]
        while cursor:
            page = get(f"/api/logs?page_size=50&count={count}&cursor={cursor}")
            cursor = page["newer_cursor"]
    newest = get("/api/logs?page_size=500")["items"]
    ties = [e for e in newest if e["timestamp"] == "2026-01-15T08:00:10"]
    for entry in ties + newest[100:101] + newest[-1:] + newest[:1]:
        stamp_ = entry["timestamp"].replace("-", "").replace(":", "")
        for kind in "ona":
            for size in (1, 2, 5):
                for count in ("true", "false"):
                    get(f"/api/logs?cursor={kind}{stamp_}_{entry['id']}&page_size={size}&count={count}")
    for cursor in [
        "n20260101T000000_0",
        "o20991231T000000_1",
        "a20260115T080000.5_9223372036854775807",
        "n20260116T090000.123456_1",
        "zzz",
        "o2026",
        "x20260115T080000_1",
        "o20260115T080000_0",
        "o20260115T080000_",
        "o20261301T080000_1",
        "o20260115T250000_1",
        "o" + "1" * 50,
        "o20260115T080000_9223372036854775808",
    ]:
        get(f"/api/logs?cursor={cursor}&page_size=3")
    get("/api/logs?page=1&cursor=o20260115T080000_5")
    get("/api/logs?page=1&at=2026-01-15")
    get("/api/logs?cursor=o20260115T080000_5&at=2026-01-15")
    for at in [
        "2026-01-15T08:00:10",
        "2026-01-15",
        "2026-01-14",
        "2026-01-15T10:00:10+02:00",
        "2026-01-15T08:00:10.5",
        "2030-01-01",
        "nope",
    ]:
        get(f"/api/logs?at={at}&page_size=5")

    # filters
    window = "date_from=2026-01-01&date_to=2026-02-01"
    for query in [
        "level=ERROR",
        "level=error",
        "level=ALL",
        "level=",
        "level=Info",
        "level=none",
        "iflow=order",
        "iflow=PAY_F",
        "iflow=%25",
        "iflow=Odd%25N",
        "iflow=Order_S",
        "iflow=Order.S",
        "iflow=Ord_r",
        "iflow=%5C",
        "iflow=Back%5CS",
        "iflow=Order%5C",
        "iflow=_",
        "iflow=",
        f"grep=DONE&{window}",
        f"grep=50%25&{window}",
        f"grep=done_&{window}",
        f"grep=%25&{window}",
        f"grep=_&{window}",
        f"grep=5_%25&{window}",
        f"grep=org.other&{window}",
        f"grep=gr%C3%BC%C3%9Fe&{window}",
        f"grep=GRÜSSE&{window}",
        f"grep=%5C&{window}",
        "grep=needle",
        "grep=needle&date_to=2026-12-31T23:59:59",
        "grep=nothing-here",
        "grep=done&date_to=2026-01-15 12:00:00",
        "grep=done&date_to=2026-01-16",
        "grep=done&date_to=2026-01-18",
        "grep=done&date_from=2026-01-01",
        "grep=done&date_from=2026-01-15 08:00:30",
        "date_from=2026-01-15 08:00:10&date_to=2026-01-15 08:00:12",
        "date_from=2026-01-16&date_to=2026-01-16",
        "date_to=2026-01-15",
        "date_from=2026-01-16",
        "date_from=2026-01-15T10:00:10%2B02:00&date_to=2026-01-15T10:00:10%2B02:00",
        "date_from=2026-01-15T08:00:10Z&date_to=2026-01-15T08:00:10Z",
        "date_from=2026-01-15 08:00&date_to=2026-01-15T08:00:59",
        "date_from=2026-01-16T09:00:00.123456&date_to=2026-01-16T09:00:00.123456",
        "date_from=2026-01-16T09:00:00.5",
        "date_from=2026-01-16&date_to=2026-01-15",
        "date_from=yesterday",
        "date_to=2026-13-01",
        "date_from=2026-01-15T25:00:00",
        "date_to=15.01.2026",
        "date_from=2026-01-15T08",
        "date_from=2026-01-15T08:00:00%2B24:00",
        "level=INFO&iflow=order_sync&date_from=2026-01-16",
        "level=ERROR&tenant=alpha&grep=Order&" + window,
        "tenant=alpha",
        "tenant=beta",
        "tenant=all",
        "tenant=nobody",
        "tenant=",
        "tenant=beta&page_size=13&page=2",
        "tenant=beta&level=error&page_size=4",
    ]:
        get(f"/api/logs?{query}&page_size=25" if "page_size" not in query else f"/api/logs?{query}")
        get(f"/api/logs?{query}&page_size=500&count=false" if "page_size" not in query else f"/api/logs?{query}")

    # the IFlow list and single entries
    for tenant in ("", "?tenant=alpha", "?tenant=beta", "?tenant=all", "?tenant=nobody", "?tenant="):
        get(f"/api/logs/iflows{tenant}")
    for entry in (newest[0], newest[250], newest[-1]):
        get(f"/api/logs/{entry['id']}")
    for entry_id in ("99999999", "0", "-1", "abc", "1.5", "9223372036854775807", "9223372036854775808"):
        get(f"/api/logs/{entry_id}")

    # the query API
    bodies = [
        {},
        {"limit": 3},
        {"limit": 0},
        {"limit": -5},
        {"limit": 500},
        {"limit": 200},
        {"limit": "7"},
        {"limit": "many"},
        {"limit": 1.5},
        {"tenant": "alpha"},
        {"tenant": "beta", "level": "error"},
        {"level": "WARN", "limit": 5},
        {"iflow": "order_s", "limit": 4},
        {"iflow": "%"},
        {"iflow": "Order_S"},
        {"grep": "done_", "date_from": "2026-01-01", "date_to": "2026-02-01"},
        {"grep": "50%", "date_from": "2026-01-01", "date_to": "2026-02-01", "limit": 2},
        {"date_from": "2026-01-15", "date_to": "2026-01-15 08:00:10"},
        {"date_from": "2026-01-16"},
        {"date_to": "2026-01-15"},
        {"date_from": "2026-01-15T10:00:10+02:00", "date_to": "2026-01-15T10:00:10+02:00"},
        {"date_from": "2026-01-15T08:00:10Z", "date_to": "2026-01-15 08:00:10"},
        {"date_from": "yesterday"},
        {"date_to": "x"},
        {"date_from": "2026-01-16", "date_to": "2026-01-15"},
        {"whatever": 1},
        {"tenant": None, "level": None, "limit": None},
        {"tenant": 5},
        {"grep": ["a"]},
        {
            "limit": 3,
            "level": "ERROR",
            "tenant": "alpha",
            "iflow": "pay",
            "grep": "x",
            "date_from": "2026-01-01",
            "date_to": "2026-02-01",
        },
    ]
    for body in bodies:
        call("POST", "/api/query", body)
    # a text search without a range names today's range in the summary: the items must match, the summary may differ
    for body in [{"grep": "needle"}, {"grep": "nothing"}, {"grep": "needle", "date_from": "2026-01-01"}]:
        call("POST", "/api/query", body, loose=("summary",))
    call("POST", "/api/query", raw="not json")
    call("POST", "/api/query", raw="[1]")
    call("POST", "/api/query", raw="")
    call("GET", "/api/query/schema")

    # statistics
    for tenant in ("", "?tenant=alpha", "?tenant=beta", "?tenant=all", "?tenant=nobody", "?tenant="):
        call("GET", f"/api/stats{tenant}")

    # administration: info, then cleanups of growing reach, then clear. Everything after a deletion looks at the rest.
    info = ("path", "size_bytes", "size_mb")
    call("GET", "/api/db/info", loose=info)
    for body in [
        {},
        {"older_than_days": 0},
        {"older_than_days": -1},
        {"older_than_days": 36501},
        {"older_than_days": "x"},
        {"older_than_days": 1.5},
        {"older_than_days": "7", "tenant": 5},
        {"tenant": "alpha"},
    ]:
        call("POST", "/api/db/cleanup", body)
    call("POST", "/api/db/cleanup", raw="not json")
    for body in [
        {"older_than_days": 36500},
        {"older_than_days": 2, "tenant": "nobody"},
        {"older_than_days": 2, "tenant": "beta"},
        {"older_than_days": 2, "tenant": "beta"},
        {"older_than_days": "2", "tenant": "all"},
        {"older_than_days": 2},
    ]:
        call("POST", "/api/db/cleanup", body)
        call("GET", "/api/logs?page_size=500&count=true")
        call("GET", "/api/stats")
    call("GET", "/api/db/info", loose=info)
    call("POST", "/api/db/clear")
    call("GET", "/api/logs")
    call("GET", "/api/stats")
    call("GET", "/api/tenants")
    call("GET", "/api/db/info", loose=info)
    call("POST", "/api/db/clear")


def answers(directory: Path) -> None:
    # The requests at the end delete entries: Python works on a copy, so diff.duckdb stays what Rust starts from.
    shutil.copyfile(directory / "diff.duckdb", directory / "python-run.duckdb")
    os.environ.update(
        DB_PATH=str(directory / "python-run.duckdb"),
        LOGS_DIR=str(directory / "logs"),
        TENANTS_CONFIG=str(directory / "no-tenants.jsonc"),
        STATS_CACHE_SECONDS="0",
    )
    from fastapi.testclient import TestClient

    from app.main import app

    with TestClient(app, base_url="http://localhost") as client:
        call = Recorder(client)
        requests(call)
    (directory / "answers.json").write_text(json.dumps(call.answers, ensure_ascii=False, indent=1))
    ok = sum(a["status"] < 400 for a in call.answers)
    print(f"{len(call.answers)} answers recorded ({ok} successful) in {directory / 'answers.json'}")


if __name__ == "__main__":
    action, directory = sys.argv[1], Path(sys.argv[2])
    {"make": make, "answers": answers}[action](directory)
