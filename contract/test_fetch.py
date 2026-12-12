"""Fetch jobs: start, progress (status and SSE), cancel, history, and how errors are reported.

Regular tenants talk to the mock CPI; the demo tenant has the bundled sample logs built in."""

import json
import threading
import time

import httpx
import pytest

from helpers import assert_error, assert_validation_error, numbered_lines


def one_file_tenant(api, cpi, tenant="mock", name="trace_a.log", rows=3, **kw):
    cpi.add(name, numbered_lines(rows), **kw)
    api.add_tenant(cpi.tenant(tenant))


# ── demo ──


def test_the_demo_imports_the_bundled_sample_logs(api):
    res = api.post("/api/demo")
    assert res.status_code == 200
    body = res.json()
    assert body["ok"] is True and isinstance(body["job_id"], str)

    status = api.wait_job()
    assert status["job_id"] == body["job_id"]
    assert status["status"] == "done"
    assert status["status_msg"] == "Completed"
    assert status["imported"] == 1803
    assert status["files_total"] == status["files_done"] == 1
    assert (status["warnings"], status["errors"]) == (0, 0)
    assert status["problems"] == []
    assert status["parts"] == [
        {
            "index": 0,
            "tenant": "demo",
            "tenant_name": "Demo",
            "log_type": "trace",
            "status": "done",
            "files_total": 1,
            "files_done": 1,
            "imported": 1803,
            "warnings": 0,
            "error": "",
        }
    ]
    assert api.logs()["total"] == 1803


def test_the_demo_creates_a_demo_tenant(api):
    api.post("/api/demo")
    api.wait_job()
    (tenant,) = api.get("/api/tenants").json()
    assert (tenant["id"], tenant["name"], tenant["client_id"]) == ("demo", "Demo", "demo")
    assert tenant["api_url"].startswith("demo://")
    assert tenant["client_secret"] == "••••••••"


def test_the_demo_does_not_use_the_proxy_of_the_system(make_server):
    # A system proxy must not get in the way of the built-in sample: nothing may leave the machine for it.
    dead = "http://127.0.0.1:9"
    proxies = {name: dead for name in ("HTTP_PROXY", "HTTPS_PROXY", "ALL_PROXY", "http_proxy", "https_proxy")}
    server = make_server("demo-proxy", **proxies)
    with httpx.Client(base_url=server.url, timeout=60) as client:
        assert client.post("/api/demo").status_code == 200
        deadline = time.monotonic() + 30
        while (status := client.get("/api/fetch/status").json())["status"] == "running":
            assert time.monotonic() < deadline, status
            time.sleep(0.05)
        assert (status["status"], status["imported"], status["errors"]) == ("done", 1803, 0)


def test_running_the_demo_again_imports_nothing_new(api):
    api.post("/api/demo")
    api.wait_job()
    api.post("/api/demo")
    assert api.wait_job()["imported"] == 0
    assert api.logs()["total"] == 1803


def test_the_demo_run_is_recorded_with_the_demo_trigger(api):
    job_id = api.post("/api/demo").json()["job_id"]
    api.wait_job()
    run = api.get(f"/api/fetch/runs/{job_id}").json()
    assert run["trigger"] == "demo"
    assert run["params"] == {"tenants": ["demo"], "log_types": ["trace"], "hours": 0}


# ── starting a fetch ──


def test_a_fetch_imports_the_files_of_a_tenant(api, cpi):
    one_file_tenant(api, cpi, rows=4)
    status = api.fetch(tenants=["mock"], log_types=["trace"], hours=0)
    assert status["status"] == "done"
    assert status["imported"] == 4
    assert status["current_file"] == "trace_a.log"
    assert (status["current_tenant"], status["current_log_type"]) == ("Mock", "trace")
    assert (status["done"], status["total"]) == (1, 1)
    assert status["error_msg"] == ""
    assert cpi.requests == ["token", "list", "download trace_a.log"]
    assert api.logs()["total"] == 4


def test_a_fetch_without_parameters_uses_the_defaults(api, cpi):
    one_file_tenant(api, cpi)
    job_id = api.post("/api/fetch", json={}).json()["job_id"]
    api.wait_job()
    run = api.get(f"/api/fetch/runs/{job_id}").json()
    assert run["params"] == {"tenants": ["all"], "log_types": ["trace", "http"], "hours": 24}
    assert run["trigger"] == "manual"


def test_the_log_types_are_fetched_separately(api, cpi):
    cpi.add("trace_a.log", numbered_lines(2))
    cpi.add("http_a.log", numbered_lines(3, start_minute=60), log_type="http")
    api.add_tenant(cpi.tenant("mock"))

    api.fetch(tenants=["mock"], log_types=["trace"], hours=0)
    assert {e["log_type"] for e in api.entries()} == {"trace"}

    status = api.fetch(tenants=["mock"], log_types=["trace", "http"], hours=0)
    assert status["imported"] == 3
    assert [(p["log_type"], p["imported"]) for p in status["parts"]] == [("trace", 0), ("http", 3)]
    assert {e["log_type"] for e in api.entries()} == {"trace", "http"}


def test_all_tenants_are_fetched_in_id_order_and_explicit_ones_in_the_given_order(api, cpi):
    cpi.add("trace_a.log", numbered_lines(1))
    for tenant_id in ("b", "a", "c"):
        api.add_tenant(cpi.tenant(tenant_id))
    status = api.fetch(tenants=["all"], log_types=["trace"], hours=0)
    assert [p["tenant"] for p in status["parts"]] == ["a", "b", "c"]
    status = api.fetch(tenants=["c", "a"], log_types=["trace"], hours=0)
    assert [p["tenant"] for p in status["parts"]] == ["c", "a"]


def test_tenant_ids_in_a_fetch_are_case_insensitive(api, cpi):
    one_file_tenant(api, cpi)
    assert api.fetch(tenants=["MOCK"], log_types=["trace"], hours=0)["imported"] == 3


def test_a_fetch_without_tenants_to_fetch_ends_with_an_error(api):
    status = api.fetch(tenants=["all"], log_types=["trace"], hours=0)
    assert status["status"] == "error"
    assert status["error_msg"] == "No tenants configured."
    run = api.get(f"/api/fetch/runs/{status['job_id']}").json()
    assert (run["status"], run["error"]) == ("error", "No tenants configured.")


def test_a_fetch_of_unknown_tenants_ends_with_an_error(api, cpi):
    one_file_tenant(api, cpi)
    status = api.fetch(tenants=["ghost"], log_types=["trace"], hours=0)
    assert (status["status"], status["error_msg"]) == ("error", "No tenants configured.")


@pytest.mark.parametrize(
    ("body", "field"),
    [
        ({"tenants": []}, "tenants"),
        ({"log_types": []}, "log_types"),
        ({"log_types": ["debug"]}, "log_types"),
        ({"hours": -1}, "hours"),
        ({"hours": 24 * 365 + 1}, "hours"),
        ({"hours": "many"}, "hours"),
    ],
)
def test_invalid_fetch_requests_are_refused(api, body, field):
    assert_validation_error(api.post("/api/fetch", json=body), field)
    assert api.get("/api/fetch/runs").json() == []  # nothing was started


def test_the_hours_limit_is_a_year(api, cpi):
    one_file_tenant(api, cpi)
    assert api.post("/api/fetch", json={"tenants": ["mock"], "hours": 24 * 365}).status_code == 200
    api.wait_job()


def test_only_files_modified_within_the_hours_are_fetched(api, cpi):
    now_ms = int(time.time() * 1000)
    hour = 3600 * 1000
    cpi.add("recent.log", numbered_lines(1), last_modified_ms=now_ms - 2 * hour)
    cpi.add("old.log", numbered_lines(2, start_minute=10), last_modified_ms=now_ms - 48 * hour)
    api.add_tenant(cpi.tenant("mock"))

    assert api.fetch(tenants=["mock"], log_types=["trace"], hours=24)["imported"] == 1
    assert api.fetch(tenants=["mock"], log_types=["trace"], hours=72)["imported"] == 2
    assert {e["filename"] for e in api.entries()} == {"recent.log", "old.log"}


def test_zero_hours_fetches_every_file(api, cpi):
    cpi.add("ancient.log", numbered_lines(2), last_modified_ms=1_000_000_000_000)
    api.add_tenant(cpi.tenant("mock"))
    assert api.fetch(tenants=["mock"], log_types=["trace"], hours=0)["imported"] == 2


def test_downloaded_files_are_kept_below_the_tenants_log_directory(api, cpi, server):
    one_file_tenant(api, cpi)
    api.fetch(tenants=["mock"], log_types=["trace"], hours=0)
    stored = server.data / "logs" / "mock" / "trace_a.log"
    assert stored.read_bytes()[:2] == b"\x1f\x8b"  # kept compressed


# ── one job at a time ──


def test_a_second_fetch_is_refused_while_one_runs(api, cpi):
    one_file_tenant(api, cpi)
    cpi.download_delay = 1.0
    first = api.start_fetch(tenants=["mock"], log_types=["trace"], hours=0)

    res = api.post("/api/fetch", json={"tenants": ["mock"], "log_types": ["trace"], "hours": 0})
    assert res.status_code == 409
    assert res.json() == {"detail": "A fetch is already running.", "job_id": first}
    assert api.post("/api/demo").status_code == 409
    assert api.get("/readyz").json() == {"ok": True, "fetch_job": "running"}
    assert api.get("/api/fetch/status").json()["status"] == "running"
    api.wait_job()


def test_cancelling_without_a_running_fetch_answers_409(api):
    assert_error(api.post("/api/fetch/cancel"), 409, "No fetch is running.")


def test_a_running_fetch_can_be_cancelled(api, cpi):
    for i in range(8):
        cpi.add(f"trace_{i}.log", numbered_lines(2, start_minute=i * 10))
    api.add_tenant(cpi.tenant("mock"))
    cpi.download_delay = 0.6
    job_id = api.start_fetch(tenants=["mock"], log_types=["trace"], hours=0)
    time.sleep(0.3)

    res = api.post("/api/fetch/cancel")
    assert res.status_code == 200
    assert res.json() == {"ok": True, "job_id": job_id}

    status = api.wait_job()
    assert (status["status"], status["status_msg"]) == ("cancelled", "Cancelled")
    # The files in flight are finished, the rest is not started.
    assert 0 < status["imported"] < 16
    assert status["parts"][0]["status"] == "cancelled"
    assert api.get(f"/api/fetch/runs/{job_id}").json()["status"] == "cancelled"
    assert api.logs()["total"] == status["imported"]


def test_a_new_fetch_can_start_after_a_cancelled_one(api, cpi):
    for i in range(6):
        cpi.add(f"trace_{i}.log", numbered_lines(1, start_minute=i))
    api.add_tenant(cpi.tenant("mock"))
    cpi.download_delay = 0.4
    api.start_fetch(tenants=["mock"], log_types=["trace"], hours=0)
    time.sleep(0.2)
    api.post("/api/fetch/cancel")
    api.wait_job()
    cpi.download_delay = 0
    api.fetch(tenants=["mock"], log_types=["trace"], hours=0)
    assert api.logs()["total"] == 6


# ── errors are reported per tenant and per file ──


def test_a_tenant_whose_token_is_refused_does_not_stop_the_others(api, cpi):
    cpi.credentials = ("client", "secret")
    cpi.add("trace_a.log", numbered_lines(2))
    api.add_tenant(cpi.tenant("good"))
    api.add_tenant(cpi.tenant("bad", name="Bad Tenant", client_secret="wrong"))

    status = api.fetch(tenants=["all"], log_types=["trace"], hours=0)
    assert (status["status"], status["status_msg"]) == ("done", "Completed with errors")
    assert (status["errors"], status["imported"]) == (1, 2)
    bad, good = status["parts"]
    assert (bad["tenant"], bad["status"], good["tenant"], good["status"]) == ("bad", "failed", "good", "done")
    assert bad["error"].startswith("Couldn't get an OAuth token for Bad Tenant.")
    (problem,) = status["problems"]
    assert problem == {
        "level": "error",
        "tenant": "bad",
        "tenant_name": "Bad Tenant",
        "log_type": "trace",
        "file": "",
        "msg": bad["error"],
    }
    run = api.get(f"/api/fetch/runs/{status['job_id']}").json()
    assert (run["status"], run["errors"], run["rows_imported"]) == ("done", 1, 2)
    assert run["error"] == bad["error"]


def test_a_failing_file_list_is_an_error_of_that_part(api, cpi):
    cpi.list_status = 403
    api.add_tenant(cpi.tenant("mock", name="Mock"))
    status = api.fetch(tenants=["mock"], log_types=["trace", "http"], hours=0)
    assert status["status_msg"] == "Completed with errors"
    assert status["errors"] == 2
    assert [p["status"] for p in status["parts"]] == ["failed", "failed"]
    assert status["parts"][0]["error"].startswith("Couldn't list log files for Mock.")


def test_a_file_that_cannot_be_downloaded_is_a_warning_and_the_rest_is_imported(api, cpi):
    cpi.add("a_broken.log", numbered_lines(2))
    cpi.add("b_fine.log", numbered_lines(3, start_minute=30))
    cpi.download_status["a_broken.log"] = [404]
    api.add_tenant(cpi.tenant("mock"))

    status = api.fetch(tenants=["mock"], log_types=["trace"], hours=0)
    assert (status["status"], status["status_msg"]) == ("done", "Completed with warnings")
    assert (status["warnings"], status["errors"], status["imported"]) == (1, 0, 3)
    assert status["parts"][0]["warnings"] == 1
    (problem,) = status["problems"]
    assert (problem["level"], problem["file"]) == ("warn", "a_broken.log")
    assert problem["msg"].startswith("Download failed for a_broken.log:")

    # The next fetch retries the file that failed.
    again = api.fetch(tenants=["mock"], log_types=["trace"], hours=0)
    assert (again["warnings"], again["imported"]) == (0, 2)


def test_a_failed_download_is_retried(api, cpi):
    cpi.add("trace_a.log", numbered_lines(2))
    cpi.download_status["trace_a.log"] = [503]
    api.add_tenant(cpi.tenant("mock"))
    status = api.fetch(tenants=["mock"], log_types=["trace"], hours=0)
    assert (status["warnings"], status["imported"]) == (0, 2)
    assert cpi.requests.count("download trace_a.log") == 2


def test_a_download_is_given_up_after_three_attempts(api, cpi):
    cpi.add("trace_a.log", numbered_lines(2))
    cpi.download_status["trace_a.log"] = [500, 500, 500]
    api.add_tenant(cpi.tenant("mock"))
    status = api.fetch(tenants=["mock"], log_types=["trace"], hours=0)
    assert (status["warnings"], status["imported"]) == (1, 0)
    assert cpi.requests.count("download trace_a.log") == 3


def test_a_file_name_that_points_outside_the_log_directory_is_skipped(api, cpi):
    cpi.add("../escape.log", numbered_lines(1))
    cpi.add("trace_a.log", numbered_lines(2))
    api.add_tenant(cpi.tenant("mock"))
    status = api.fetch(tenants=["mock"], log_types=["trace"], hours=0)
    assert (status["warnings"], status["imported"]) == (1, 2)
    assert status["problems"][0]["msg"].startswith("Skipped file with unsafe name")
    assert not [r for r in cpi.requests if r.startswith("download ../")]


# ── status, history, progress stream ──


def test_the_run_history_lists_the_newest_run_first(api, cpi):
    one_file_tenant(api, cpi)
    first = api.start_fetch(tenants=["mock"], log_types=["trace"], hours=0)
    api.wait_job()
    second = api.start_fetch(tenants=["mock"], log_types=["trace", "http"], hours=12)
    api.wait_job()

    runs = api.get("/api/fetch/runs").json()
    assert [r["id"] for r in runs] == [second, first]
    newest = runs[0]
    assert set(newest) == {
        "id",
        "trigger",
        "params",
        "status",
        "started_at",
        "finished_at",
        "files_total",
        "files_done",
        "rows_imported",
        "warnings",
        "errors",
        "error",
    }
    assert newest["params"] == {"tenants": ["mock"], "log_types": ["trace", "http"], "hours": 12}
    assert newest["status"] == "done"
    assert newest["finished_at"] >= newest["started_at"]
    assert (newest["files_total"], newest["files_done"], newest["rows_imported"]) == (1, 1, 0)
    assert runs[1]["rows_imported"] == 3


def test_the_run_history_limit(api, cpi):
    one_file_tenant(api, cpi)
    for _ in range(3):
        api.fetch(tenants=["mock"], log_types=["trace"], hours=0)
    assert len(api.get("/api/fetch/runs", params={"limit": 2}).json()) == 2
    assert len(api.get("/api/fetch/runs").json()) == 3
    for bad in (0, 201):
        assert_validation_error(api.get("/api/fetch/runs", params={"limit": bad}), "limit")


def test_an_unknown_run_answers_404(api):
    assert_error(api.get("/api/fetch/runs/nope"), 404, "Fetch run not found")


def _read_events(url: str, sink: list[dict], ready: threading.Event) -> None:
    with httpx.stream("GET", url, timeout=60) as res:
        head = {"_status": res.status_code, "_type": res.headers["content-type"]}
        sink.append(head | {"_cache": res.headers.get("cache-control")})
        ready.set()
        for line in res.iter_lines():
            if line.startswith("data: "):
                sink.append(json.loads(line[6:]))


def test_the_event_stream_follows_a_running_job_to_its_end(api, cpi):
    one_file_tenant(api, cpi, rows=5)
    cpi.download_delay = 0.5
    api.start_fetch(tenants=["mock"], log_types=["trace"], hours=0)

    events: list[dict] = []
    ready = threading.Event()
    reader = threading.Thread(target=_read_events, args=(f"{api.server.url}/api/fetch/stream", events, ready))
    reader.start()
    assert ready.wait(10)
    reader.join(30)
    assert not reader.is_alive()

    head, *body = events
    assert head["_status"] == 200
    assert head["_type"].startswith("text/event-stream")
    assert head["_cache"] == "no-cache"
    assert body[0]["type"] == "snapshot"
    assert body[0]["status"] == "running"
    kinds = [e["type"] for e in body]
    # The file list may have been announced before the reader attached; then the snapshot already carries it.
    assert "files_found" in kinds or body[0]["files_total"] == 1
    assert "progress" in kinds  # the download takes 0.5 s, so this one comes after the reader is attached
    final = body[-1]
    assert final["type"] == "done"
    assert (final["imported"], final["warnings"], final["errors"]) == (5, 0, 0)
    assert final["parts"][0]["status"] == "done"
    progress = next(e for e in body if e["type"] == "progress")
    assert (progress["file"], progress["new_rows"], progress["total"]) == ("trace_a.log", 5, 1)


def test_the_event_stream_of_a_finished_job_is_its_snapshot(api, cpi):
    one_file_tenant(api, cpi, rows=2)
    api.fetch(tenants=["mock"], log_types=["trace"], hours=0)
    events: list[dict] = []
    _read_events(f"{api.server.url}/api/fetch/stream", events, threading.Event())
    assert [e["type"] for e in events[1:]] == ["snapshot"]
    assert events[1]["status"] == "done" and events[1]["imported"] == 2
