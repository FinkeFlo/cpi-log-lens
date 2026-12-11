"""Liveness, readiness, the served UI and what a fresh database looks like."""


def test_healthz_answers_without_the_database(client):
    res = client.get("/healthz")
    assert res.status_code == 200
    body = res.json()
    assert body["ok"] is True
    assert isinstance(body["version"], str) and body["version"]
    assert isinstance(body["loop_lag_s"], int | float)


def test_readyz_reports_the_state_of_the_fetch_job(client):
    assert client.get("/readyz").json() == {"ok": True, "fetch_job": "idle"}


def test_the_ui_is_served_from_the_root(client):
    res = client.get("/")
    assert res.status_code == 200
    assert res.headers["content-type"].startswith("text/html")
    assert "CPI Log Lens" in res.text


def test_static_scripts_are_not_cached(client):
    res = client.get("/js/api.js")
    assert res.status_code == 200
    assert "no-store" in res.headers["cache-control"]


def test_unknown_api_paths_answer_404(client):
    assert client.get("/api/nope").status_code == 404


def test_an_empty_database(api):
    info = api.get("/api/db/info").json()
    assert info["entries"] == 0
    assert info["tenants"] == 0
    assert info["schema_version"] >= 1
    assert info["size_bytes"] > 0
    assert isinstance(info["path"], str)
    assert api.get("/api/logs").json()["items"] == []
