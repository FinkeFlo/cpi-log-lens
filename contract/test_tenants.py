"""Tenants: create, list (secrets stay hidden), update, delete (with and without purge) and the
connection tests that tell a user what is wrong with the entered details."""

import pytest

from helpers import assert_error, assert_validation_error, log_line, numbered_lines

MASK = "••••••••"


def tenant_body(**overrides) -> dict:
    return {
        "id": "acme",
        "name": "Acme",
        "api_url": "https://acme.example.com",
        "oauth_url": "https://acme.example.com/oauth/token",
        "client_id": "client-1",
        "client_secret": "s3cret-value",
    } | overrides


# ── create and list ──


def test_a_created_tenant_is_listed_with_a_masked_secret(api):
    res = api.post("/api/tenants", json=tenant_body())
    assert res.status_code == 201
    assert res.json() == {"ok": True}

    listed = api.get("/api/tenants")
    assert listed.status_code == 200
    (tenant,) = listed.json()
    assert tenant["id"] == "acme"
    assert tenant["name"] == "Acme"
    assert tenant["api_url"] == "https://acme.example.com"
    assert tenant["oauth_url"] == "https://acme.example.com/oauth/token"
    assert tenant["client_id"] == "client-1"
    assert tenant["client_secret"] == MASK
    assert isinstance(tenant["created_at"], str) and tenant["created_at"]
    assert "s3cret-value" not in listed.text


def test_tenants_are_listed_by_id(api):
    for tenant_id in ("zeta", "alpha", "mid"):
        api.add_tenant(tenant_body(id=tenant_id))
    assert [t["id"] for t in api.get("/api/tenants").json()] == ["alpha", "mid", "zeta"]


def test_creating_a_tenant_with_an_existing_id_replaces_it(api):
    api.add_tenant(tenant_body(name="First"))
    api.add_tenant(tenant_body(name="Second", client_id="client-2"))
    (tenant,) = api.get("/api/tenants").json()
    assert (tenant["name"], tenant["client_id"]) == ("Second", "client-2")


def test_a_secret_is_required_to_create_a_tenant(api):
    res = api.post("/api/tenants", json=tenant_body(client_secret=""))
    assert_error(res, 422, "client_secret is required")
    assert api.get("/api/tenants").json() == []


@pytest.mark.parametrize(
    ("field", "value"),
    [
        ("id", "Acme"),  # upper case
        ("id", "has space"),
        ("id", "-leading-dash"),
        ("id", "x" * 33),
        ("id", ""),
        ("id", "all"),  # reserved for "every tenant"
        ("name", ""),
        ("name", "n" * 101),
        ("api_url", "ftp://acme.example.com"),
        ("api_url", "acme.example.com"),
        ("api_url", "https://has space.example.com"),
        ("oauth_url", "not a url"),
        ("client_id", ""),
        ("client_secret", "s" * 2001),
    ],
)
def test_invalid_tenant_details_are_refused(api, field, value):
    res = api.post("/api/tenants", json=tenant_body(**{field: value}))
    if field == "client_secret" and value == "":
        assert_error(res, 422, "client_secret is required")
    else:
        assert_validation_error(res, field)
    assert api.get("/api/tenants").json() == []


def test_a_missing_field_is_refused(api):
    body = tenant_body()
    del body["client_id"]
    assert_validation_error(api.post("/api/tenants", json=body), "client_id")


def test_a_tenant_id_may_use_digits_dashes_and_underscores(api):
    api.add_tenant(tenant_body(id="0-prod_eu1"))
    assert api.get("/api/tenants").json()[0]["id"] == "0-prod_eu1"


# ── update ──


def test_updating_an_unknown_tenant_answers_404(api):
    assert_error(api.put("/api/tenants/ghost", json=tenant_body(id="ghost")), 404, "Tenant not found")


def test_a_tenant_can_be_updated(api):
    api.add_tenant(tenant_body())
    res = api.put(
        "/api/tenants/acme",
        json=tenant_body(name="Acme EU", api_url="https://eu.example.com", client_id="client-9"),
    )
    assert res.status_code == 200
    assert res.json() == {"ok": True}
    (tenant,) = api.get("/api/tenants").json()
    assert (tenant["name"], tenant["api_url"], tenant["client_id"]) == ("Acme EU", "https://eu.example.com", "client-9")


def test_the_tenant_in_the_path_is_the_one_updated(api):
    api.add_tenant(tenant_body(id="one"))
    api.add_tenant(tenant_body(id="two"))
    api.put("/api/tenants/one", json=tenant_body(id="two", name="Renamed"))
    names = {t["id"]: t["name"] for t in api.get("/api/tenants").json()}
    assert names["one"] == "Renamed"
    assert names["two"] == "Acme"


@pytest.mark.parametrize("secret", ["", MASK])
def test_an_empty_or_masked_secret_keeps_the_stored_one(api, cpi, secret):
    cpi.credentials = ("client", "secret")
    api.add_tenant(cpi.tenant("mock"))
    assert (
        api.put("/api/tenants/mock", json=cpi.tenant("mock", name="Renamed", client_secret=secret)).status_code == 200
    )
    # The stored secret still works against a token endpoint that checks it.
    assert api.post("/api/tenants/mock/test").json()["ok"] is True


@pytest.mark.parametrize("secret", ["", MASK])
@pytest.mark.parametrize("field", ["api_url", "oauth_url"])
def test_a_blank_or_masked_secret_is_not_kept_when_the_urls_change(api, field, secret):
    api.add_tenant(tenant_body())
    changed = tenant_body(name="Renamed", client_secret=secret, **{field: "https://elsewhere.example.com/x"})
    res = api.put("/api/tenants/acme", json=changed)
    body = assert_error(res, 422)
    assert body["detail"].startswith("Enter the client secret to save changed URLs")
    # Nothing changed, not even the name.
    (tenant,) = api.get("/api/tenants").json()
    assert (tenant["name"], tenant["api_url"], tenant["oauth_url"]) == (
        "Acme",
        "https://acme.example.com",
        "https://acme.example.com/oauth/token",
    )


@pytest.mark.parametrize("secret", ["", MASK])
def test_a_blank_or_masked_secret_is_accepted_for_the_saved_urls(api, secret):
    api.add_tenant(tenant_body())
    res = api.put("/api/tenants/acme", json=tenant_body(name="Renamed", client_secret=secret))
    assert res.status_code == 200
    assert api.get("/api/tenants").json()[0]["name"] == "Renamed"


def test_a_new_secret_replaces_the_stored_one(api, cpi):
    cpi.credentials = ("client", "secret")
    api.add_tenant(cpi.tenant("mock"))
    api.put("/api/tenants/mock", json=cpi.tenant("mock", client_secret="another"))
    assert api.post("/api/tenants/mock/test").status_code == 502


def test_update_validates_like_create(api):
    api.add_tenant(tenant_body())
    assert_validation_error(api.put("/api/tenants/acme", json=tenant_body(api_url="nope")), "api_url")


# ── delete ──


def test_deleting_an_unknown_tenant_answers_404(api):
    assert_error(api.delete("/api/tenants/ghost"), 404, "Tenant not found")


def test_deleting_a_tenant_without_data(api):
    api.add_tenant(tenant_body())
    res = api.delete("/api/tenants/acme")
    assert res.status_code == 200
    assert res.json() == {"ok": True, "deleted_entries": 0, "schedules_changed": 0, "schedules_deleted": 0}
    assert api.get("/api/tenants").json() == []


def test_deleting_a_tenant_keeps_its_entries_and_bookkeeping(api, cpi, server):
    cpi.add("trace_a.log", numbered_lines(5))
    api.add_tenant(cpi.tenant("mock"))
    assert api.fetch(tenants=["mock"], log_types=["trace"], hours=0)["imported"] == 5

    res = api.delete("/api/tenants/mock")
    assert res.json()["deleted_entries"] == 0
    assert api.logs()["total"] == 5
    assert (server.data / "logs" / "mock" / "trace_a.log").exists()

    # Created again with the same id, it continues where it stopped: nothing is imported twice.
    api.add_tenant(cpi.tenant("mock"))
    assert api.fetch(tenants=["mock"], log_types=["trace"], hours=0)["imported"] == 0
    assert api.logs()["total"] == 5


def test_purging_a_tenant_deletes_its_entries_bookkeeping_and_files(api, cpi, server):
    cpi.add("trace_a.log", numbered_lines(5))
    api.add_tenant(cpi.tenant("mock"))
    api.add_tenant(cpi.tenant("other"))
    api.fetch(tenants=["mock"], log_types=["trace"], hours=0)

    res = api.delete("/api/tenants/mock", params={"purge": "true"})
    assert res.json() == {"ok": True, "deleted_entries": 5, "schedules_changed": 0, "schedules_deleted": 0}
    assert api.logs()["total"] == 0
    assert not (server.data / "logs" / "mock").exists()

    # The bookkeeping is gone too: the file is imported again.
    api.add_tenant(cpi.tenant("mock"))
    assert api.fetch(tenants=["mock"], log_types=["trace"], hours=0)["imported"] == 5


def test_purging_removes_only_that_tenants_entries(api, cpi):
    cpi.add("trace_a.log", numbered_lines(3))
    api.add_tenant(cpi.tenant("one"))
    api.add_tenant(cpi.tenant("two"))
    api.fetch(tenants=["one", "two"], log_types=["trace"], hours=0)
    api.delete("/api/tenants/one", params={"purge": "true"})
    assert {e["tenant"] for e in api.entries()} == {"two"}


def test_data_of_a_tenant_deleted_earlier_can_still_be_purged(api, cpi):
    cpi.add("trace_a.log", numbered_lines(4))
    api.add_tenant(cpi.tenant("mock"))
    api.fetch(tenants=["mock"], log_types=["trace"], hours=0)
    api.delete("/api/tenants/mock")
    res = api.delete("/api/tenants/mock", params={"purge": "true"})
    assert res.status_code == 200
    assert res.json()["deleted_entries"] == 4
    assert api.logs()["total"] == 0


def test_deleting_a_tenant_removes_it_from_schedules(api):
    for tenant_id in ("one", "two"):
        api.add_tenant(tenant_body(id=tenant_id))
    both = api.post("/api/schedules", json={"name": "both", "tenants": ["one", "two"], "enabled": False}).json()["id"]
    only = api.post("/api/schedules", json={"name": "only", "tenants": ["one"], "enabled": False}).json()["id"]

    res = api.delete("/api/tenants/one")
    assert res.json() == {"ok": True, "deleted_entries": 0, "schedules_changed": 1, "schedules_deleted": 1}
    remaining = {s["id"]: s for s in api.get("/api/schedules").json()}
    assert set(remaining) == {both}
    assert remaining[both]["tenants"] == ["two"]
    assert only not in remaining


# ── connection test ──


def test_the_demo_tenant_needs_no_connection_test(api):
    api.post("/api/demo")
    api.wait_job()
    assert api.post("/api/tenants/demo/test").json() == {"ok": True, "demo": True}


def test_testing_an_unknown_tenant_answers_404(api):
    assert_error(api.post("/api/tenants/ghost/test"), 404, "Tenant not found")


def test_a_saved_tenant_connection_test_counts_the_trace_files(api, cpi):
    cpi.add("trace_a.log", numbered_lines(1))
    cpi.add("trace_b.log", numbered_lines(1))
    cpi.add("http_a.log", numbered_lines(1), log_type="http")
    api.add_tenant(cpi.tenant("mock"))
    res = api.post("/api/tenants/mock/test")
    assert res.status_code == 200
    body = res.json()
    assert body["ok"] is True
    assert body["trace_files"] == 2
    assert cpi.requests == ["token", "list"]


def test_unsaved_details_can_be_tested(api, cpi):
    cpi.add("trace_a.log", numbered_lines(1))
    res = api.post(
        "/api/tenants/test",
        json={
            "api_url": cpi.url,
            "oauth_url": cpi.token_url,
            "client_id": "client",
            "client_secret": "secret",
        },
    )
    assert res.status_code == 200
    assert res.json() == {"ok": True, "trace_files": 1}


def test_the_connection_test_sends_the_entered_credentials(api, cpi):
    cpi.credentials = ("client", "secret")
    ok = {"api_url": cpi.url, "oauth_url": cpi.token_url, "client_id": "client", "client_secret": "secret"}
    assert api.post("/api/tenants/test", json=ok).status_code == 200
    wrong = api.post("/api/tenants/test", json=ok | {"client_secret": "wrong"})
    assert wrong.status_code == 502
    assert wrong.json()["kind"] == "invalid_credentials"


def test_the_stored_secret_is_used_when_the_form_has_none(api, cpi):
    cpi.credentials = ("client", "secret")
    api.add_tenant(cpi.tenant("mock"))
    same_urls = {"id": "mock", "api_url": cpi.url, "oauth_url": cpi.token_url, "client_id": "client"}
    for secret in ("", MASK):
        res = api.post("/api/tenants/test", json=same_urls | {"client_secret": secret})
        assert res.status_code == 200, res.text


def test_the_stored_secret_is_not_sent_to_changed_urls(api, cpi):
    api.add_tenant(cpi.tenant("mock"))
    res = api.post(
        "/api/tenants/test",
        json={
            "id": "mock",
            "api_url": "https://elsewhere.example.com",
            "oauth_url": cpi.token_url,
            "client_id": "client",
            "client_secret": "",
        },
    )
    body = assert_error(res, 422)
    assert body["detail"].startswith("Enter the client secret to test changed URLs")
    assert cpi.requests == []


def test_a_secret_is_needed_to_test_unsaved_details(api, cpi):
    res = api.post(
        "/api/tenants/test",
        json={"api_url": cpi.url, "oauth_url": cpi.token_url, "client_id": "client"},
    )
    assert_error(res, 422, "Enter the client secret.")
    assert cpi.requests == []


def test_the_connection_test_validates_the_urls(api, cpi):
    res = api.post(
        "/api/tenants/test",
        json={"api_url": "nope", "oauth_url": cpi.token_url, "client_id": "c", "client_secret": "s"},
    )
    assert_validation_error(res, "api_url")


def _fail_token(cpi, status):
    cpi.token_status = status


def _fail_list(cpi, status):
    cpi.list_status = status


@pytest.mark.parametrize(
    ("setup", "kind", "step", "upstream_status"),
    [
        (lambda cpi: _fail_token(cpi, 401), "invalid_credentials", "token", 401),
        (lambda cpi: _fail_token(cpi, 404), "not_found", "token", 404),
        (lambda cpi: _fail_token(cpi, 429), "rate_limited", "token", 429),
        (lambda cpi: _fail_token(cpi, 500), "server_error", "token", 500),
        (lambda cpi: _fail_token(cpi, 302), "redirect", "token", 302),
        (lambda cpi: _fail_token(cpi, 418), "failed", "token", 418),
        (lambda cpi: _fail_list(cpi, 401), "token_rejected", "api", 401),
        (lambda cpi: _fail_list(cpi, 403), "missing_role", "api", 403),
        (lambda cpi: _fail_list(cpi, 404), "not_found", "api", 404),
        (lambda cpi: _fail_list(cpi, 429), "rate_limited", "api", 429),
        (lambda cpi: _fail_list(cpi, 500), "server_error", "api", 500),
        (lambda cpi: setattr(cpi, "token_body", "<html>Sign in</html>"), "unexpected_response", "token", None),
        (lambda cpi: setattr(cpi, "token_body", {"no_token": True}), "unexpected_response", "token", None),
        (lambda cpi: setattr(cpi, "list_body", "<html>Sign in</html>"), "unexpected_response", "api", None),
    ],
    ids=lambda v: v if isinstance(v, str) else None,
)
def test_a_failed_connection_test_says_what_failed(api, cpi, setup, kind, step, upstream_status):
    setup(cpi)
    api.add_tenant(cpi.tenant("mock"))
    res = api.post("/api/tenants/mock/test")
    assert res.status_code == 502, res.text
    body = res.json()
    assert (body["kind"], body["step"], body["upstream_status"]) == (kind, step, upstream_status)
    assert isinstance(body["message"], str) and body["message"]
    assert isinstance(body["hint"], str) and body["hint"]
    assert body["detail"] == f"{body['message']} {body['hint']}"


def test_an_unreachable_host_is_reported_as_such(api, cpi):
    # Nothing listens on port 9 (discard) of the loopback interface.
    res = api.post(
        "/api/tenants/test",
        json={
            "api_url": "http://127.0.0.1:9",
            "oauth_url": "http://127.0.0.1:9/oauth/token",
            "client_id": "client",
            "client_secret": "secret",
        },
    )
    assert res.status_code == 502
    body = res.json()
    assert (body["kind"], body["step"], body["upstream_status"]) == ("unreachable", "token", None)


@pytest.mark.parametrize(
    ("oauth_url", "kind"),
    [
        ("http://cpi-log-lens-contract-test.invalid/oauth/token", "unreachable"),  # the host name does not exist
        ("https://[::1/x", "invalid_url"),  # passes the URL pattern, is no URL
    ],
)
def test_unusable_urls_are_reported_as_such(api, oauth_url, kind):
    res = api.post(
        "/api/tenants/test",
        json={"api_url": "http://127.0.0.1:9", "oauth_url": oauth_url, "client_id": "c", "client_secret": "s"},
    )
    assert res.status_code == 502
    body = res.json()
    assert (body["kind"], body["step"], body["upstream_status"]) == (kind, "token", None)


def test_the_api_step_is_tested_after_the_token_step(api, cpi):
    cpi.list_status = 500
    api.add_tenant(cpi.tenant("mock"))
    api.post("/api/tenants/mock/test")
    assert cpi.requests == ["token", "list"]
    cpi.requests.clear()
    cpi.token_status = 401
    api.post("/api/tenants/mock/test")
    assert cpi.requests == ["token"]


def test_a_tenant_is_imported_with_the_cpi_log_format(api, cpi):
    # Guards the test data itself: a line in the trace format is what the other modules import.
    cpi.add("trace_a.log", [log_line()])
    api.add_tenant(cpi.tenant("mock"))
    assert api.fetch(tenants=["mock"], log_types=["trace"], hours=0)["imported"] == 1
