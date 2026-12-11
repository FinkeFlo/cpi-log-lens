"""What the server refuses on purpose: wrong host names (DNS rebinding), writes from other web pages,
and the way errors are answered. The defaults are for an app on the user's own machine without login."""

import httpx
import pytest

from helpers import assert_error, numbered_lines


def request(server, method, path, **kw) -> httpx.Response:
    return httpx.request(method, f"{server.url}{path}", timeout=30, **kw)


# ── host names ──


def test_a_request_for_another_host_name_is_refused(server):
    res = request(server, "GET", "/healthz", headers={"Host": "evil.example"})
    assert res.status_code == 400
    assert res.text == "Invalid host header"


@pytest.mark.parametrize("host", ["localhost", "localhost:8080", "127.0.0.1", f"127.0.0.1:{12345}"])
def test_the_local_host_names_are_accepted(server, host):
    assert request(server, "GET", "/healthz", headers={"Host": host}).status_code == 200


def test_the_api_is_not_reachable_through_another_host_name(server):
    assert request(server, "GET", "/api/tenants", headers={"Host": "evil.example"}).status_code == 400
    assert request(server, "POST", "/api/db/clear", headers={"Host": "evil.example"}).status_code == 400


def test_more_host_names_can_be_allowed(make_server):
    server = make_server("hosts", ALLOWED_HOSTS="localhost,127.0.0.1, logs.example.com")
    assert request(server, "GET", "/healthz", headers={"Host": "logs.example.com"}).status_code == 200
    assert request(server, "GET", "/healthz", headers={"Host": "other.example.com"}).status_code == 400


def test_a_star_allows_every_host_name(make_server):
    server = make_server("hosts-star", ALLOWED_HOSTS="*")
    assert request(server, "GET", "/healthz", headers={"Host": "anything.example"}).status_code == 200


# ── other web pages ──


CROSS_ORIGIN_WRITES = (
    ("POST", "/api/db/clear"),
    ("POST", "/api/demo"),
    ("DELETE", "/api/tenants/x"),
    ("PUT", "/api/fetch/default-config"),
)


@pytest.mark.parametrize(("method", "path"), CROSS_ORIGIN_WRITES)
def test_a_write_from_another_origin_is_refused(server, method, path):
    res = request(server, method, path, headers={"Origin": "https://evil.example"}, json={})
    assert_error(res, 403, "cross-origin request refused")


def test_a_refused_write_changes_nothing(api):
    for method, path in CROSS_ORIGIN_WRITES:
        request(api.server, method, path, headers={"Origin": "https://evil.example"}, json={})
    assert api.get("/api/fetch/runs").json() == []  # nothing was started
    assert api.get("/api/db/info").json()["entries"] == 0


def test_a_write_from_the_apps_own_origin_is_accepted(api):
    res = request(api.server, "POST", "/api/db/clear", headers={"Origin": api.server.url})
    assert res.status_code == 200


def test_a_write_without_an_origin_is_accepted(api):
    assert request(api.server, "POST", "/api/db/clear").status_code == 200


def test_reading_from_another_origin_is_possible_but_not_readable_by_the_page(server):
    res = request(server, "GET", "/healthz", headers={"Origin": "https://evil.example"})
    assert res.status_code == 200
    assert "access-control-allow-origin" not in res.headers  # the browser keeps the answer from the page


def test_a_preflight_from_another_origin_is_not_allowed_by_default(server):
    res = request(
        server,
        "OPTIONS",
        "/api/db/clear",
        headers={"Origin": "https://evil.example", "Access-Control-Request-Method": "POST"},
    )
    assert "access-control-allow-origin" not in res.headers


def test_configured_origins_may_call_the_api(make_server):
    server = make_server("cors", CORS_ORIGINS="https://ui.example.com")
    allowed = {"Origin": "https://ui.example.com"}
    res = request(server, "GET", "/healthz", headers=allowed)
    assert res.headers["access-control-allow-origin"] == "https://ui.example.com"
    preflight = request(
        server,
        "OPTIONS",
        "/healthz",
        headers=allowed | {"Access-Control-Request-Method": "POST", "Access-Control-Request-Headers": "content-type"},
    )
    assert preflight.status_code == 200
    assert preflight.headers["access-control-allow-origin"] == "https://ui.example.com"
    assert request(server, "POST", "/api/db/clear", headers=allowed).status_code != 403  # passes the origin check
    assert request(server, "POST", "/api/db/clear", headers={"Origin": "https://evil.example"}).status_code == 403


# ── errors ──


def test_a_wrong_method_answers_405_with_a_json_message(api):
    res = api.delete("/api/fetch/status")
    assert_error(res, 405, "Method Not Allowed")


def test_an_unknown_path_answers_404_with_a_json_message(client):
    assert_error(client.get("/api/nothing/here"), 404, "Not Found")


def test_a_body_that_is_not_json_is_refused_with_a_list_of_problems(api):
    res = api.post("/api/fetch", content="not json", headers={"content-type": "application/json"})
    assert res.status_code == 422
    assert isinstance(res.json()["detail"], list)


def test_a_body_of_the_wrong_type_is_refused(api):
    assert api.post("/api/fetch", json=["all"]).status_code == 422


# ── static files ──


@pytest.mark.parametrize(
    "path", ["/../../etc/passwd", "/..%2f..%2fetc%2fpasswd", "/%2e%2e/%2e%2e/etc/passwd", "/js/../../../README.md"]
)
def test_files_outside_the_ui_directory_are_not_served(server, path):
    res = httpx.get(f"{server.url}{path}", timeout=30)
    assert res.status_code in (400, 404)
    assert "root:" not in res.text


def test_the_ui_files_are_served_with_their_types(server):
    js = httpx.get(f"{server.url}/js/api.js", timeout=30)
    assert js.headers["content-type"].split(";")[0] in ("text/javascript", "application/javascript")
    assert httpx.get(f"{server.url}/does-not-exist.js", timeout=30).status_code == 404


def test_the_server_does_not_expose_log_directories(api, cpi, server):
    cpi.add("trace_a.log", numbered_lines(1))
    api.add_tenant(cpi.tenant("mock"))
    api.fetch(tenants=["mock"], log_types=["trace"], hours=0)
    for path in ("/logs/mock/trace_a.log", "/data/logs/mock/trace_a.log", "/mock/trace_a.log"):
        assert httpx.get(f"{server.url}{path}", timeout=30).status_code == 404
