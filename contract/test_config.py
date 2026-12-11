"""Configuration through environment variables: what an invalid value does, the tenant seed file,
the saved default fetch form and the mock mode. The variables are the ones the README lists."""

import json
import time

import httpx
import pytest

from helpers import assert_validation_error, numbered_lines

JSONC = """\
{
  // Seed tenants (JSON with comments)
  "tenants": [
    {"id": "Alpha", "name": "Alpha One", "api_url": "https://a.example.com",
     "oauth_url": "https://a.example.com/oauth/token", "client_id": "ca", "client_secret": "sa"},
    {"id": "beta", "api_url": "https://b.example.com",
     "oauth_url": "https://b.example.com/oauth/token", "client_id": "cb", "client_secret": "sb"},
    {"id": "", "api_url": "https://skipped.example.com", "client_id": "x"},
    {"id": "no-client", "api_url": "https://c.example.com"},
  ],
}
"""


def tenants_by_id(client) -> dict:
    return {t["id"]: t for t in client.get("/api/tenants").json()}


# ── invalid values ──


@pytest.mark.parametrize(
    ("variable", "value"),
    [
        ("FETCH_CONCURRENCY", "0"),
        ("FETCH_CONCURRENCY", "33"),
        ("FETCH_CONCURRENCY", "many"),
        ("RETENTION_DAYS", "-1"),
        ("RETENTION_CHECK_HOURS", "0"),
        ("DUCKDB_THREADS", "0"),
        ("QUERY_TIMEOUT_S", "0"),
        ("LOG_LEVEL", "loud"),
        ("LOG_FORMAT", "xml"),
        ("TENANTS_SEED_MODE", "merge"),
        ("MOCK", "maybe"),
    ],
)
def test_an_invalid_value_stops_the_start_and_names_the_variable(make_server, variable, value):
    with pytest.raises(RuntimeError) as stopped:
        make_server("invalid", **{variable: value})
    assert variable.lower() in str(stopped.value).lower()


def test_an_empty_value_counts_as_unset(make_server):
    server = make_server("empty", FETCH_CONCURRENCY="", RETENTION_DAYS="", LOG_LEVEL="", DUCKDB_THREADS="")
    assert httpx.get(f"{server.url}/healthz").status_code == 200


def test_values_are_read_case_insensitively_where_they_are_names(make_server):
    server = make_server("case", LOG_LEVEL="WARNING", LOG_FORMAT="Text", TENANTS_SEED_MODE="CREATE")
    assert httpx.get(f"{server.url}/healthz").status_code == 200


def test_the_server_answers_without_the_ui_when_its_directory_is_missing(make_server, tmp_path):
    server = make_server("noui", FRONTEND_DIR=str(tmp_path / "missing"))
    assert httpx.get(f"{server.url}/healthz").status_code == 200
    assert httpx.get(f"{server.url}/").status_code == 404
    assert httpx.get(f"{server.url}/api/tenants").json() == []


# ── logging ──


def test_logs_can_be_written_as_json_lines(make_server):
    server = make_server("json-log", LOG_LEVEL="info", LOG_FORMAT="json")
    httpx.get(f"{server.url}/api/nothing-here")
    server.stop()
    entries = [json.loads(text) for text in server.log_path.read_text().splitlines() if text.strip()]
    assert entries, "the server logged nothing"
    for entry in entries:
        assert {"ts", "level", "logger", "msg"} <= set(entry)
    request = next(e for e in entries if e.get("path") == "/api/nothing-here")
    assert (request["method"], request["status"]) == ("GET", 404)
    assert isinstance(request["dur_ms"], int | float)


def test_logs_are_text_by_default_and_the_level_filters(make_server):
    server = make_server("text-log", LOG_LEVEL="info")
    httpx.get(f"{server.url}/api/nothing-here")
    httpx.get(f"{server.url}/healthz")
    server.stop()
    text = server.log_path.read_text()
    assert "GET /api/nothing-here 404" in text
    assert "/healthz" not in text  # liveness checks are only logged at debug level


# ── the tenant seed file ──


def test_tenants_are_seeded_from_the_file(make_server):
    server = make_server("seed", files={"tenants.jsonc": JSONC})
    with httpx.Client(base_url=server.url) as client:
        tenants = tenants_by_id(client)
        assert sorted(tenants) == ["alpha", "beta"]  # ids are lower-cased; entries without id or client_id are skipped
        assert tenants["alpha"]["name"] == "Alpha One"
        assert tenants["alpha"]["api_url"] == "https://a.example.com"
        assert tenants["alpha"]["client_id"] == "ca"
        assert tenants["alpha"]["client_secret"] == "••••••••"
        assert tenants["beta"]["name"] == "BETA"  # the name defaults to the upper-cased id


def test_in_create_mode_the_file_does_not_overwrite_changes_made_in_the_ui(make_server):
    server = make_server("seed-create", files={"tenants.jsonc": JSONC})
    with httpx.Client(base_url=server.url) as client:
        body = json.loads(json.dumps(tenants_by_id(client)["alpha"])) | {"name": "Renamed", "client_secret": ""}
        assert client.put("/api/tenants/alpha", json=body).status_code == 200
        client.delete("/api/tenants/beta")
    server.restart()
    with httpx.Client(base_url=server.url) as client:
        tenants = tenants_by_id(client)
        assert tenants["alpha"]["name"] == "Renamed"
        assert sorted(tenants) == ["alpha", "beta"]  # a tenant deleted in the UI is created again from the file


def test_in_sync_mode_the_file_overwrites_stored_tenants(make_server):
    server = make_server("seed-sync", files={"tenants.jsonc": JSONC}, TENANTS_SEED_MODE="sync")
    with httpx.Client(base_url=server.url) as client:
        body = tenants_by_id(client)["alpha"] | {"name": "Renamed", "client_secret": ""}
        client.put("/api/tenants/alpha", json=body)
        assert tenants_by_id(client)["alpha"]["name"] == "Renamed"
    server.restart()
    with httpx.Client(base_url=server.url) as client:
        assert tenants_by_id(client)["alpha"]["name"] == "Alpha One"


def test_a_broken_seed_file_does_not_stop_the_server(make_server):
    server = make_server("seed-broken", files={"tenants.jsonc": "{ this is not json"})
    with httpx.Client(base_url=server.url) as client:
        assert client.get("/api/tenants").json() == []
        assert client.get("/readyz").status_code == 200


def test_a_seed_path_that_is_a_directory_is_ignored(make_server, tmp_path):
    (tmp_path / "seed-dir").mkdir()
    server = make_server("seed-dir", TENANTS_CONFIG=str(tmp_path / "seed-dir"))
    assert httpx.get(f"{server.url}/api/tenants").json() == []


# ── mock mode ──


def test_in_mock_mode_every_tenant_imports_the_sample_logs(make_server):
    server = make_server("mock-mode", MOCK="true")
    with httpx.Client(base_url=server.url, timeout=60) as client:
        body = {
            "id": "unreachable",
            "name": "Unreachable",
            "api_url": "http://127.0.0.1:9",
            "oauth_url": "http://127.0.0.1:9/oauth/token",
            "client_id": "c",
            "client_secret": "s",
        }
        assert client.post("/api/tenants", json=body).status_code == 201
        client.post("/api/fetch", json={"tenants": ["unreachable"], "log_types": ["trace"], "hours": 0})
        status = client.get("/api/fetch/status").json()
        while status["status"] == "running":
            time.sleep(0.05)
            status = client.get("/api/fetch/status").json()
        assert (status["status"], status["imported"]) == ("done", 1803)


# ── the saved default of the fetch form ──


def test_the_fetch_form_default_can_be_saved_and_read(make_server):
    server = make_server("default-config")
    with httpx.Client(base_url=server.url) as client:
        assert client.get("/api/fetch/default-config").json() is None
        saved = {"tenants": ["a", "b"], "log_types": ["http"], "hours": 6}
        res = client.put("/api/fetch/default-config", json=saved)
        assert (res.status_code, res.json()) == (200, {"ok": True})
        assert client.get("/api/fetch/default-config").json() == saved
        again = {"tenants": ["all"], "log_types": ["trace", "http"], "hours": 0}
        client.put("/api/fetch/default-config", json=again)
        assert client.get("/api/fetch/default-config").json() == again


def test_the_fetch_form_default_has_defaults_of_its_own(api):
    assert api.put("/api/fetch/default-config", json={}).status_code == 200
    assert api.get("/api/fetch/default-config").json() == {
        "tenants": ["all"],
        "log_types": ["trace", "http"],
        "hours": 24,
    }


@pytest.mark.parametrize(
    ("body", "field"),
    [
        ({"tenants": []}, "tenants"),
        ({"log_types": []}, "log_types"),
        ({"log_types": ["debug"]}, "log_types"),
        ({"hours": -1}, "hours"),
        ({"hours": 24 * 365 + 1}, "hours"),
    ],
)
def test_an_invalid_fetch_form_default_is_refused(api, body, field):
    assert_validation_error(api.put("/api/fetch/default-config", json=body), field)


def test_clearing_the_database_keeps_the_fetch_form_default(api, cpi):
    cpi.add("trace_a.log", numbered_lines(1))
    api.put("/api/fetch/default-config", json={"tenants": ["x"], "log_types": ["trace"], "hours": 3})
    api.post("/api/db/clear")
    assert api.get("/api/fetch/default-config").json() == {"tenants": ["x"], "log_types": ["trace"], "hours": 3}
