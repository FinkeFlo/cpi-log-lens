"""Start and stop: what survives a restart, what a stop in the middle of a fetch leaves behind,
and the jobs that run on their own (schedules, retention)."""

import signal
import time
from datetime import UTC, datetime, timedelta

import httpx
import pytest

from helpers import line, minutes_from_now, numbered_lines


@pytest.fixture
def own(make_server):
    """A server of its own and a client for it that does not reset anything."""
    server = make_server("lifecycle")
    with httpx.Client(base_url=server.url, timeout=60) as client:
        yield server, client


def reconnect(server) -> httpx.Client:
    return httpx.Client(base_url=server.url, timeout=60)


def wait_idle(client, timeout=30) -> dict:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        status = client.get("/api/fetch/status").json()
        if status["status"] != "running":
            return status
        time.sleep(0.05)
    raise AssertionError("the job is still running")


def start_fetch(client, **body):
    res = client.post("/api/fetch", json=body)
    assert res.status_code == 200, res.text
    return res.json()["job_id"]


def add_tenant(client, cpi, tenant="mock"):
    assert client.post("/api/tenants", json=cpi.tenant(tenant)).status_code == 201


# ── a fresh start ──


def test_a_fresh_server_has_no_job_and_no_data(own):
    _, client = own
    assert client.get("/api/fetch/status").json() == {"status": "idle"}
    assert client.get("/api/fetch/runs").json() == []
    assert client.get("/api/tenants").json() == []
    assert client.get("/api/schedules").json() == []
    assert client.get("/api/fetch/default-config").json() is None
    with client.stream("GET", "/api/fetch/stream") as res:
        events = [line for line in res.iter_lines() if line.startswith("data: ")]
    assert events == ['data: {"type": "idle"}']


def test_the_database_and_log_directory_are_created_at_the_first_start(own):
    server, _ = own
    assert (server.data / "cpi.duckdb").is_file()
    assert (server.data / "logs").is_dir()


# ── restarts ──


def test_everything_survives_a_restart(own, cpi):
    server, client = own
    client.post("/api/demo")
    wait_idle(client)
    add_tenant(client, cpi)
    schedule_id = client.post("/api/schedules", json={"name": "keep", "enabled": False}).json()["id"]
    client.put("/api/fetch/default-config", json={"tenants": ["demo"], "log_types": ["trace"], "hours": 6})
    runs = client.get("/api/fetch/runs").json()
    client.close()

    server.restart()
    with reconnect(server) as client:
        assert client.get("/api/logs").json()["total"] == 1803
        assert sorted(t["id"] for t in client.get("/api/tenants").json()) == ["demo", "mock"]
        assert [s["id"] for s in client.get("/api/schedules").json()] == [schedule_id]
        assert client.get("/api/fetch/default-config").json() == {
            "tenants": ["demo"],
            "log_types": ["trace"],
            "hours": 6,
        }
        assert client.get("/api/fetch/runs").json() == runs
        # The bookkeeping survived too: nothing is imported twice.
        client.post("/api/demo")
        assert wait_idle(client)["imported"] == 0
        assert client.get("/api/logs").json()["total"] == 1803


def test_a_restart_forgets_the_last_job_but_keeps_its_history(own):
    server, client = own
    client.post("/api/demo")
    job = wait_idle(client)
    client.close()
    server.restart()
    with reconnect(server) as client:
        assert client.get("/api/fetch/status").json() == {"status": "idle"}
        assert [r["id"] for r in client.get("/api/fetch/runs").json()] == [job["job_id"]]


GRACEFUL = (0, -signal.SIGTERM)  # exit code 0, or the signal itself re-raised after the clean-up (uvicorn)


def test_a_graceful_stop_checkpoints_the_database(own):
    server, client = own
    client.post("/api/demo")
    wait_idle(client)
    client.close()
    assert server.stop() in GRACEFUL
    assert not (server.data / "cpi.duckdb.wal").exists(), "the write-ahead log was not merged into the database"


def test_an_idle_server_stops_cleanly_and_starts_again(own):
    server, client = own
    client.close()
    assert server.stop() in GRACEFUL
    assert not (server.data / "cpi.duckdb.wal").exists(), "the write-ahead log was not merged into the database"
    size = (server.data / "cpi.duckdb").stat().st_size
    assert size > 0
    server.start()  # the same files again
    assert httpx.get(f"{server.url}/readyz", timeout=30).json()["ok"] is True
    assert server.stop() in GRACEFUL


# ── a stop in the middle of a fetch ──


def slow_fetch(client, cpi, files=6):
    for i in range(files):
        cpi.add(f"trace_{i}.log", numbered_lines(5, start_minute=i * 10, first=i * 5))
    add_tenant(client, cpi)
    cpi.download_delay = 0.8
    job_id = start_fetch(client, tenants=["mock"], log_types=["trace"], hours=0)
    time.sleep(1.2)
    return job_id


def test_stopping_during_a_fetch_records_the_run_as_interrupted(own, cpi):
    server, client = own
    job_id = slow_fetch(client, cpi)
    client.close()
    assert server.stop() in GRACEFUL

    cpi.download_delay = 0
    server.start()
    with reconnect(server) as client:
        run = client.get(f"/api/fetch/runs/{job_id}").json()
        assert run["status"] == "interrupted"
        assert run["finished_at"] is not None
        assert client.get("/api/fetch/status").json() == {"status": "idle"}

        # The next fetch continues: every entry exactly once.
        start_fetch(client, tenants=["mock"], log_types=["trace"], hours=0)
        assert wait_idle(client)["status"] == "done"
        entries = client.get("/api/logs", params={"page_size": 500}).json()["items"]
        assert sorted(e["message"] for e in entries) == sorted(f"msg {i}" for i in range(30))


def test_a_killed_server_recovers_and_marks_the_run_interrupted(own, cpi):
    server, client = own
    job_id = slow_fetch(client, cpi)
    client.close()
    server.kill()

    cpi.download_delay = 0
    server.start()
    with reconnect(server) as client:
        assert client.get(f"/api/fetch/runs/{job_id}").json()["status"] == "interrupted"
        start_fetch(client, tenants=["mock"], log_types=["trace"], hours=0)
        assert wait_idle(client)["status"] == "done"
        entries = client.get("/api/logs", params={"page_size": 500}).json()["items"]
        assert sorted(e["message"] for e in entries) == sorted(f"msg {i}" for i in range(30))


# ── jobs that run on their own ──


def last_run_at(client, schedule_id, timeout=15):
    """Wait until a schedule has a successful run recorded; returns the schedule."""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        schedule = next(s for s in client.get("/api/schedules").json() if s["id"] == schedule_id)
        if schedule["last_run_at"]:
            return schedule
        time.sleep(0.1)
    raise AssertionError("the schedule did not run")


def test_schedules_keep_their_timing_over_a_restart(own, cpi):
    server, client = own
    cpi.add("trace_a.log", numbered_lines(2))
    add_tenant(client, cpi)
    schedule_id = client.post(
        "/api/schedules",
        json={"name": "s", "tenants": ["mock"], "log_types": ["trace"], "hours": 0, "interval_minutes": 30},
    ).json()["id"]
    last_run_at(client, schedule_id)
    client.close()

    server.restart()
    with reconnect(server) as client:
        time.sleep(2)
        runs = [r for r in client.get("/api/fetch/runs").json() if r["trigger"] == f"schedule:{schedule_id}"]
        assert len(runs) == 1, "the schedule ran again right after the restart"
        schedule = next(s for s in client.get("/api/schedules").json() if s["id"] == schedule_id)
        assert 25 < minutes_from_now(schedule["next_run_at"]) <= 30


def test_a_schedule_that_never_ran_runs_as_soon_as_it_is_enabled(own, cpi):
    server, client = own
    cpi.add("trace_a.log", numbered_lines(2))
    add_tenant(client, cpi)
    body = {"name": "s", "tenants": ["mock"], "log_types": ["trace"], "hours": 0}
    schedule_id = client.post("/api/schedules", json=body | {"enabled": False}).json()["id"]
    client.close()

    server.restart()
    with reconnect(server) as client:
        assert [r for r in client.get("/api/fetch/runs").json() if r["trigger"].startswith("schedule")] == []
        client.put(f"/api/schedules/{schedule_id}", json=body | {"enabled": True})
        assert last_run_at(client, schedule_id)["last_run"]["rows_imported"] == 2


def test_retention_deletes_old_entries_after_the_start(make_server, cpi):
    stamp = "%Y-%m-%d %H:%M:%S"
    now = datetime.now(UTC).replace(tzinfo=None)
    cpi.add(
        "trace_a.log",
        [
            line((now - timedelta(days=40)).strftime(stamp), "old"),
            line((now - timedelta(hours=2)).strftime(stamp), "recent"),
        ],
    )
    server = make_server("retention")
    with reconnect(server) as client:
        add_tenant(client, cpi)
        start_fetch(client, tenants=["mock"], log_types=["trace"], hours=0)
        wait_idle(client)
        assert client.get("/api/logs").json()["total"] == 2

    server.env["RETENTION_DAYS"] = "7"
    server.restart()
    with reconnect(server) as client:
        deadline = time.monotonic() + 20
        while time.monotonic() < deadline and client.get("/api/logs").json()["total"] != 1:
            time.sleep(0.2)
        assert [e["message"] for e in client.get("/api/logs", params={"page_size": 10}).json()["items"]] == ["recent"]


def test_without_retention_nothing_is_deleted_on_its_own(own, cpi):
    server, client = own
    client.post("/api/demo")
    wait_idle(client)
    client.close()
    server.restart()
    time.sleep(1.5)
    with reconnect(server) as client:
        assert client.get("/api/logs").json()["total"] == 1803
