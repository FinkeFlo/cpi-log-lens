"""Database administration: size and counts, clear, delete old entries, backups."""

import re
import shutil
import time
from datetime import UTC, datetime, timedelta

import httpx
import pytest

from helpers import assert_error, assert_validation_error, line, numbered_lines, seed

STAMP = "%Y-%m-%d %H:%M:%S"


def days_ago(days: float) -> str:
    return (datetime.now(UTC).replace(tzinfo=None) - timedelta(days=days)).strftime(STAMP)


# ── info ──


def test_the_database_info(api, cpi, server):
    seed(api, cpi, numbered_lines(6))
    info = api.get("/api/db/info").json()
    assert set(info) == {"path", "size_bytes", "size_mb", "entries", "tenants", "schema_version"}
    assert info["path"] == str(server.data / "cpi.duckdb")
    assert (info["entries"], info["tenants"]) == (6, 1)
    assert info["size_bytes"] > 0
    assert info["size_mb"] == pytest.approx(info["size_bytes"] / 1024 / 1024, abs=0.05)
    assert isinstance(info["schema_version"], int)


# ── clear ──


def test_clearing_deletes_entries_and_history_but_keeps_tenants_and_schedules(api, cpi):
    seed(api, cpi, numbered_lines(6))
    api.post("/api/schedules", json={"name": "keep", "enabled": False})
    res = api.post("/api/db/clear")
    assert res.status_code == 200
    assert res.json() == {"ok": True}
    assert api.logs()["total"] == 0
    assert api.get("/api/fetch/runs").json() == []
    assert [t["id"] for t in api.get("/api/tenants").json()] == ["mock"]
    assert [s["name"] for s in api.get("/api/schedules").json()] == ["keep"]


def test_after_clearing_the_files_are_imported_again(api, cpi):
    seed(api, cpi, numbered_lines(6))
    api.post("/api/db/clear")
    assert api.fetch(tenants=["mock"], log_types=["trace"], hours=0)["imported"] == 6
    assert api.logs()["total"] == 6


def test_clearing_an_empty_database_is_fine(api):
    assert api.post("/api/db/clear").json() == {"ok": True}


# ── cleanup of old entries ──


@pytest.fixture
def old_and_new(api, cpi):
    seed(
        api,
        cpi,
        [
            line(days_ago(40), "forty days"),
            line(days_ago(10), "ten days"),
            line(days_ago(0.5), "half a day"),
        ],
    )


def test_old_entries_can_be_deleted(api, old_and_new):
    res = api.post("/api/db/cleanup", json={"older_than_days": 7})
    assert res.status_code == 200
    assert res.json() == {"ok": True, "deleted": 2, "remaining": 1}
    assert [e["message"] for e in api.entries()] == ["half a day"]


def test_the_age_decides_what_is_deleted(api, old_and_new):
    assert api.post("/api/db/cleanup", json={"older_than_days": 60}).json()["deleted"] == 0
    assert api.post("/api/db/cleanup", json={"older_than_days": 30}).json()["deleted"] == 1
    assert api.post("/api/db/cleanup", json={"older_than_days": 1}).json() == {"ok": True, "deleted": 1, "remaining": 1}


def test_a_cleanup_can_be_limited_to_a_tenant(api, cpi):
    seed(api, cpi, [line(days_ago(40), "old one")], tenant="one", name="a.log")
    seed(api, cpi, [line(days_ago(40), "old two")], tenant="two", name="b.log")
    assert api.post("/api/db/cleanup", json={"older_than_days": 7, "tenant": "one"}).json()["deleted"] == 1
    assert [e["message"] for e in api.entries()] == ["old two"]
    assert api.post("/api/db/cleanup", json={"older_than_days": 7, "tenant": "all"}).json()["deleted"] == 1
    assert api.logs()["total"] == 0


def test_a_cleanup_does_not_make_files_import_again(api, old_and_new, cpi):
    api.post("/api/db/cleanup", json={"older_than_days": 7})
    assert api.fetch(tenants=["mock"], log_types=["trace"], hours=0)["imported"] == 0
    assert api.logs()["total"] == 1


@pytest.mark.parametrize("days", [0, -1, 36501])
def test_the_age_of_a_cleanup_must_be_between_1_and_36500_days(api, days):
    assert_validation_error(api.post("/api/db/cleanup", json={"older_than_days": days}), "older_than_days")


def test_a_cleanup_needs_an_age(api):
    assert_validation_error(api.post("/api/db/cleanup", json={}), "older_than_days")


def test_the_statistics_follow_a_cleanup(api, old_and_new):
    assert api.get("/api/stats").json()["total"] == 3
    api.post("/api/db/cleanup", json={"older_than_days": 7})
    assert api.get("/api/stats").json()["total"] == 1


# ── backups ──


def test_a_backup_is_written_to_the_backup_directory(api, cpi, server):
    seed(api, cpi, numbered_lines(5))
    assert api.get("/api/db/backups").json() == []

    res = api.post("/api/db/backup")
    assert res.status_code == 201
    body = res.json()
    assert set(body) == {"path", "size_bytes", "duration_s"}
    assert re.fullmatch(r"cpi-\d{8}-\d{6}\.duckdb", body["path"].rsplit("/", 1)[-1])
    assert body["path"].startswith(str(server.data / "backups"))
    assert body["size_bytes"] > 0
    assert isinstance(body["duration_s"], int | float)
    assert (server.data / "backups" / body["path"].rsplit("/", 1)[-1]).stat().st_size == body["size_bytes"]

    (listed,) = api.get("/api/db/backups").json()
    assert set(listed) == {"name", "size_bytes", "created_at"}
    assert listed["name"] == body["path"].rsplit("/", 1)[-1]
    assert listed["size_bytes"] == body["size_bytes"]
    assert re.fullmatch(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d(\+00:00|Z)", listed["created_at"])


def test_backups_are_listed_newest_first(api, cpi, server):
    seed(api, cpi, numbered_lines(2))
    first = api.post("/api/db/backup").json()["path"].rsplit("/", 1)[-1]
    time.sleep(1.1)
    second = api.post("/api/db/backup").json()["path"].rsplit("/", 1)[-1]
    assert first != second
    assert [b["name"] for b in api.get("/api/db/backups").json()] == [second, first]
    (server.data / "backups" / "notes.txt").write_text("not a backup")
    assert len(api.get("/api/db/backups").json()) == 2


def test_a_backup_is_refused_while_a_fetch_runs(api, cpi):
    cpi.add("trace_a.log", numbered_lines(2))
    api.add_tenant(cpi.tenant("mock"))
    cpi.download_delay = 1.0
    api.start_fetch(tenants=["mock"], log_types=["trace"], hours=0)
    assert_error(api.post("/api/db/backup"), 409, "A fetch is running; start the backup when it has finished.")
    api.wait_job()
    assert api.post("/api/db/backup").status_code == 201


def test_a_backup_is_a_database_a_server_can_start_with(api, cpi, server, make_server):
    seed(api, cpi, numbered_lines(9))
    api.post("/api/schedules", json={"name": "saved", "enabled": False})
    name = api.post("/api/db/backup").json()["path"].rsplit("/", 1)[-1]

    restored = make_server("restored", start=False)
    shutil.copy(server.data / "backups" / name, restored.data / "cpi.duckdb")
    restored.start()
    with httpx.Client(base_url=restored.url) as client:
        assert client.get("/api/db/info").json()["entries"] == 9
        assert client.get("/api/logs", params={"page_size": 100}).json()["total"] == 9
        assert [t["id"] for t in client.get("/api/tenants").json()] == ["mock"]
        assert [s["name"] for s in client.get("/api/schedules").json()] == ["saved"]
