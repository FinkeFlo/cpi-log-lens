"""Synthetic CPI log lines and small assertions shared by the tests. Data is made up."""

from datetime import UTC, datetime, timedelta


def log_line(
    ts: str = "2026-01-15 08:00:00",
    level: str = "INFO",
    logger: str = "com.example.Logger",
    thread: str = "Camel (Demo_Flow) thread 1 - timer://Demo_Flow",
    message: str = "hello",
    ip: str = "192.0.2.10",
    node: str = "1",
) -> str:
    """One line in the CPI trace format (15 '#'-separated fields)."""
    return f"{ts}#+0000#{level}#{logger}#anonymous#{thread}#com.example.category#na#na#na#na#{message}#-#{ip}#{node}"


def numbered_lines(n: int, start_minute: int = 0, first: int = 0, **kw) -> list[str]:
    """n parsable lines with increasing timestamps (one per minute) and messages 'msg <first + i>'."""
    start = datetime(2026, 1, 15, 8, 0, 0) + timedelta(minutes=start_minute)
    return [
        log_line(ts=(start + timedelta(minutes=i)).strftime("%Y-%m-%d %H:%M:%S"), message=f"msg {first + i}", **kw)
        for i in range(n)
    ]


def assert_validation_error(res, field: str) -> None:
    """A 422 whose `detail` is the list of invalid fields (what the UI turns into "field: message")."""
    assert res.status_code == 422, res.text
    detail = res.json()["detail"]
    assert isinstance(detail, list) and detail, detail
    assert all(isinstance(e["msg"], str) and isinstance(e["loc"], list) for e in detail), detail
    assert any(field in e["loc"] for e in detail), f"no error for {field!r}: {detail}"


def assert_error(res, status: int, detail: str | None = None) -> dict:
    """An error answer: the status and a JSON body with a `detail` message."""
    assert res.status_code == status, res.text
    body = res.json()
    assert isinstance(body["detail"], str), body
    if detail is not None:
        assert body["detail"] == detail
    return body


def line(ts, message="m", level="INFO", logger="com.example.Logger", iflow="Flow_A"):
    return log_line(ts=ts, message=message, level=level, logger=logger, thread=f"Camel ({iflow}) thread 1 - x")


def seed(api, cpi, lines, tenant="mock", name=None):
    """Import `lines` as one trace file of `tenant`."""
    if not any(t["id"] == tenant for t in api.get("/api/tenants").json()):
        api.add_tenant(cpi.tenant(tenant))
    cpi.files.clear()
    cpi.add(name or f"trace_{tenant}.log", lines)
    status = api.fetch(tenants=[tenant], log_types=["trace"], hours=0)
    assert status["status"] == "done" and status["errors"] == 0, status


def minutes_from_now(stamp: str) -> float:
    """Minutes from now until an ISO timestamp with an offset (negative: in the past)."""
    return (datetime.fromisoformat(stamp) - datetime.now(UTC)).total_seconds() / 60
