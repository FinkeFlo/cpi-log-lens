"""Recurring fetch schedules: the API, and that they run: right away when new, again one interval
after the last success, "run now", and with the history of what they did."""

import time

import pytest

from helpers import assert_error, assert_validation_error, minutes_from_now, numbered_lines


def create(api, **overrides) -> str:
    body = {"name": "nightly", "enabled": False} | overrides
    res = api.post("/api/schedules", json=body)
    assert res.status_code == 201, res.text
    return res.json()["id"]


def find(api, schedule_id) -> dict:
    return next(s for s in api.get("/api/schedules").json() if s["id"] == schedule_id)


def wait_for_run(api, schedule_id, timeout=15) -> dict:
    """The newest run a schedule started, once it has ended."""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        runs = [r for r in api.get("/api/fetch/runs").json() if r["trigger"] == f"schedule:{schedule_id}"]
        if runs and runs[0]["status"] != "running":
            return runs[0]
        time.sleep(0.1)
    raise AssertionError(f"schedule {schedule_id} did not run in {timeout} s")


# ── create, list, update, delete ──


def test_a_schedule_is_created_with_defaults(api):
    res = api.post("/api/schedules", json={"name": "defaults", "enabled": False})
    assert res.status_code == 201
    body = res.json()
    assert body["ok"] is True and isinstance(body["id"], str)
    schedule = find(api, body["id"])
    assert schedule["name"] == "defaults"
    assert schedule["tenants"] == ["all"]
    assert schedule["log_types"] == ["trace", "http"]
    assert (schedule["hours"], schedule["interval_minutes"], schedule["enabled"]) == (1, 15, False)


def test_a_listed_schedule_has_a_fixed_shape(api):
    schedule_id = create(api, tenants=["a", "b"], log_types=["http"], hours=6, interval_minutes=30)
    schedule = find(api, schedule_id)
    assert set(schedule) == {
        "id",
        "name",
        "tenants",
        "log_types",
        "hours",
        "interval_minutes",
        "enabled",
        "last_run_at",
        "created_at",
        "next_run_at",
        "last_run",
    }
    assert schedule["tenants"] == ["a", "b"]
    assert schedule["log_types"] == ["http"]
    assert (schedule["hours"], schedule["interval_minutes"]) == (6, 30)
    assert schedule["enabled"] is False
    assert (schedule["last_run_at"], schedule["next_run_at"], schedule["last_run"]) == (None, None, None)
    assert isinstance(schedule["created_at"], str) and schedule["created_at"]


def test_schedules_are_listed_in_the_order_they_were_created(api):
    ids = [create(api, name=n) for n in ("one", "two", "three")]
    assert [s["id"] for s in api.get("/api/schedules").json()] == ids


@pytest.mark.parametrize(
    ("body", "field"),
    [
        ({"name": ""}, "name"),
        ({"name": "n" * 101}, "name"),
        ({"tenants": []}, "tenants"),
        ({"log_types": []}, "log_types"),
        ({"log_types": ["debug"]}, "log_types"),
        ({"hours": -1}, "hours"),
        ({"hours": 24 * 365 + 1}, "hours"),
        ({"interval_minutes": 4}, "interval_minutes"),
        ({"interval_minutes": 7 * 24 * 60 + 1}, "interval_minutes"),
        ({"interval_minutes": "often"}, "interval_minutes"),
        ({"enabled": "maybe"}, "enabled"),
    ],
)
def test_invalid_schedules_are_refused(api, body, field):
    assert_validation_error(api.post("/api/schedules", json={"name": "x", "enabled": False} | body), field)
    assert api.get("/api/schedules").json() == []


def test_a_schedule_needs_a_name(api):
    assert_validation_error(api.post("/api/schedules", json={}), "name")


def test_the_limits_of_a_schedule_are_valid(api):
    create(api, interval_minutes=5, hours=0)
    create(api, interval_minutes=7 * 24 * 60, hours=24 * 365)
    assert len(api.get("/api/schedules").json()) == 2


def test_a_schedule_can_be_updated(api):
    schedule_id = create(api)
    res = api.put(
        f"/api/schedules/{schedule_id}",
        json={
            "name": "hourly",
            "tenants": ["x"],
            "log_types": ["trace"],
            "hours": 3,
            "interval_minutes": 60,
            "enabled": False,
        },
    )
    assert res.status_code == 200
    assert res.json() == {"ok": True}
    schedule = find(api, schedule_id)
    assert (schedule["name"], schedule["tenants"], schedule["log_types"]) == ("hourly", ["x"], ["trace"])
    assert (schedule["hours"], schedule["interval_minutes"]) == (3, 60)


def test_updating_an_unknown_schedule_answers_404(api):
    assert_error(api.put("/api/schedules/nope", json={"name": "x"}), 404, "Schedule not found")


def test_an_update_is_validated(api):
    schedule_id = create(api)
    assert_validation_error(
        api.put(f"/api/schedules/{schedule_id}", json={"name": "x", "interval_minutes": 1}), "interval_minutes"
    )


def test_a_schedule_can_be_deleted(api):
    schedule_id = create(api)
    assert api.delete(f"/api/schedules/{schedule_id}").json() == {"ok": True}
    assert api.get("/api/schedules").json() == []
    assert_error(api.delete(f"/api/schedules/{schedule_id}"), 404, "Schedule not found")


# ── running ──


def test_a_new_enabled_schedule_runs_right_away(api, cpi):
    cpi.add("trace_a.log", numbered_lines(4))
    api.add_tenant(cpi.tenant("mock"))
    schedule_id = create(api, tenants=["mock"], log_types=["trace"], hours=0, interval_minutes=5, enabled=True)

    run = wait_for_run(api, schedule_id)
    assert run["status"] == "done"
    assert run["rows_imported"] == 4
    assert run["params"] == {"tenants": ["mock"], "log_types": ["trace"], "hours": 0}
    assert api.logs()["total"] == 4


def test_the_last_run_and_the_next_run_are_shown(api, cpi):
    cpi.add("trace_a.log", numbered_lines(4))
    api.add_tenant(cpi.tenant("mock"))
    schedule_id = create(api, tenants=["mock"], log_types=["trace", "http"], hours=0, interval_minutes=30, enabled=True)
    run = wait_for_run(api, schedule_id)
    time.sleep(0.3)  # the success is recorded just after the run ends

    schedule = find(api, schedule_id)
    assert schedule["last_run_at"] is not None
    last = schedule["last_run"]
    assert set(last) == {
        "id",
        "status",
        "started_at",
        "finished_at",
        "files_total",
        "rows_imported",
        "warnings",
        "errors",
        "error",
        "parts",
    }
    assert last["id"] == run["id"]
    assert (last["status"], last["rows_imported"], last["files_total"], last["parts"]) == ("done", 4, 1, 2)
    assert (last["warnings"], last["errors"], last["error"]) == (0, 0, None)
    # One interval after the last run, not right away again.
    assert 28 < minutes_from_now(schedule["next_run_at"]) <= 30


def test_a_disabled_schedule_does_not_run_and_has_no_next_run(api, cpi):
    cpi.add("trace_a.log", numbered_lines(2))
    api.add_tenant(cpi.tenant("mock"))
    schedule_id = create(api, tenants=["mock"], enabled=False)
    time.sleep(1.5)
    assert api.get("/api/fetch/runs").json() == []
    assert find(api, schedule_id)["next_run_at"] is None


def test_enabling_a_schedule_starts_it(api, cpi):
    cpi.add("trace_a.log", numbered_lines(2))
    api.add_tenant(cpi.tenant("mock"))
    schedule_id = create(api, tenants=["mock"], log_types=["trace"], hours=0, interval_minutes=5)
    api.put(
        f"/api/schedules/{schedule_id}",
        json={
            "name": "nightly",
            "tenants": ["mock"],
            "log_types": ["trace"],
            "hours": 0,
            "interval_minutes": 5,
            "enabled": True,
        },
    )
    assert wait_for_run(api, schedule_id)["rows_imported"] == 2
    assert find(api, schedule_id)["next_run_at"] is not None


def test_disabling_a_schedule_removes_its_next_run(api, cpi):
    api.add_tenant(cpi.tenant("mock"))
    schedule_id = create(api, tenants=["mock"], log_types=["trace"], interval_minutes=60, enabled=True)
    wait_for_run(api, schedule_id)
    assert find(api, schedule_id)["next_run_at"] is not None
    api.put(
        f"/api/schedules/{schedule_id}",
        json={"name": "nightly", "tenants": ["mock"], "interval_minutes": 60, "enabled": False},
    )
    assert find(api, schedule_id)["next_run_at"] is None


def test_a_schedule_run_that_fails_is_recorded_as_such(api):
    schedule_id = create(api, tenants=["all"], enabled=True)  # no tenants exist
    run = wait_for_run(api, schedule_id)
    assert (run["status"], run["error"]) == ("error", "No tenants configured.")
    time.sleep(0.3)
    schedule = find(api, schedule_id)
    assert schedule["last_run_at"] is None  # only a success counts
    assert schedule["last_run"]["status"] == "error"


def test_the_parts_of_a_run_of_all_tenants_are_counted_for_the_tenants_there_are(api, cpi):
    for tenant_id in ("a", "b", "c"):
        api.add_tenant(cpi.tenant(tenant_id))
    schedule_id = create(api, tenants=["all"], log_types=["trace", "http"], hours=0, interval_minutes=5, enabled=True)
    wait_for_run(api, schedule_id)
    assert find(api, schedule_id)["last_run"]["parts"] == 6


# ── run now ──


def test_a_schedule_can_be_run_now_even_when_disabled(api, cpi):
    cpi.add("trace_a.log", numbered_lines(3))
    api.add_tenant(cpi.tenant("mock"))
    schedule_id = create(api, tenants=["mock"], log_types=["trace"], hours=0, enabled=False)

    res = api.post(f"/api/schedules/{schedule_id}/run")
    assert res.status_code == 200
    body = res.json()
    assert body["ok"] is True
    assert api.wait_job()["job_id"] == body["job_id"]
    run = api.get(f"/api/fetch/runs/{body['job_id']}").json()
    assert (run["trigger"], run["status"], run["rows_imported"]) == (f"schedule:{schedule_id}", "done", 3)
    assert find(api, schedule_id)["next_run_at"] is None  # run now does not enable it


def test_running_an_unknown_schedule_answers_404(api):
    assert_error(api.post("/api/schedules/nope/run"), 404, "Schedule not found")


def test_run_now_is_refused_while_a_fetch_runs(api, cpi):
    cpi.add("trace_a.log", numbered_lines(1))
    api.add_tenant(cpi.tenant("mock"))
    schedule_id = create(api, tenants=["mock"], log_types=["trace"], hours=0)
    cpi.download_delay = 1.0
    running = api.start_fetch(tenants=["mock"], log_types=["trace"], hours=0)
    res = api.post(f"/api/schedules/{schedule_id}/run")
    assert res.status_code == 409
    assert res.json() == {"detail": "A fetch is already running.", "job_id": running}
    api.wait_job()
