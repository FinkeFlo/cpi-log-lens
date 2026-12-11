"""The query API for scripts and LLM tools (POST /api/query and its schema), and the statistics."""

import json
from datetime import UTC, datetime, timedelta
from pathlib import Path

import pytest

from helpers import assert_validation_error, line, log_line, seed

GOLDEN = Path(__file__).parent / "golden"


@pytest.fixture
def data(api, cpi):
    seed(
        api,
        cpi,
        [
            line("2026-01-15 08:00:00", "Order received", "INFO", "com.sap.Alpha", "Order_Sync"),
            line("2026-01-15 08:00:01", "Order failed: 50% done_", "ERROR", "com.sap.Beta", "Order_Sync"),
            line("2026-01-15 08:00:02", "Payment retry", "WARN", "org.other.Gamma", "Pay_Flow"),
            line("2026-01-15 08:00:03", "Payment failed", "ERROR", "com.sap.Alpha", "Pay_Flow"),
            line("2026-01-16 09:00:00", "Next day", "INFO", "com.sap.Alpha", "Order_Sync"),
        ],
    )


# ── the schema ──


def test_the_schema_describes_the_api_and_lists_the_tenants(api, cpi):
    res = api.get("/api/query/schema")
    assert res.status_code == 200
    assert res.json() == json.loads((GOLDEN / "query_schema.json").read_text())

    api.add_tenant(cpi.tenant("b", name="Bee"))
    api.add_tenant(cpi.tenant("a", name="Ay"))
    tenants = api.get("/api/query/schema").json()["available_tenants"]
    assert tenants == [{"id": "a", "name": "Ay"}, {"id": "b", "name": "Bee"}]


# ── queries ──


def test_a_query_without_filters_returns_the_newest_entries(api, data):
    body = api.query()
    assert set(body) == {"total_matching", "returned", "summary", "items"}
    assert (body["total_matching"], body["returned"]) == (5, 5)
    assert [e["message"] for e in body["items"]][:2] == ["Next day", "Payment failed"]
    assert set(body["items"][0]) == {
        "id",
        "tenant",
        "log_type",
        "filename",
        "timestamp",
        "level",
        "logger",
        "iflow",
        "message",
        "ip",
        "node",
        "imported_at",
    }


def test_the_filters_of_a_query(api, data):
    assert api.query(level="error")["total_matching"] == 2
    assert api.query(iflow="pay")["total_matching"] == 2
    assert api.query(tenant="mock")["total_matching"] == 5
    assert api.query(tenant="nobody")["total_matching"] == 0
    assert api.query(level="ERROR", iflow="Order")["items"][0]["message"] == "Order failed: 50% done_"
    both = {"date_from": "2026-01-15", "date_to": "2026-01-15"}
    assert api.query(**both)["total_matching"] == 4
    assert api.query(grep="50%", **both)["total_matching"] == 1
    assert api.query(grep="com.sap", **both)["total_matching"] == 3


def test_the_limit_is_kept_between_1_and_200(api, data):
    assert api.query(limit=2)["returned"] == 2
    assert api.query(limit=2)["total_matching"] == 5
    assert api.query(limit=0)["returned"] == 1
    assert api.query(limit=-5)["returned"] == 1
    assert api.query(limit=100000)["returned"] == 5


def test_at_most_200_entries_are_returned(api, cpi):
    seed(api, cpi, [line(f"2026-01-15 08:{m // 60:02d}:{m % 60:02d}", f"m{m}") for m in range(230)])
    body = api.query(limit=1000)
    assert (body["returned"], body["total_matching"]) == (200, 230)
    assert "increase limit (max 200)" in body["summary"]


def test_the_default_limit_is_fifty(api, cpi):
    seed(api, cpi, [line(f"2026-01-15 08:{m // 60:02d}:{m % 60:02d}", f"m{m}") for m in range(70)])
    assert api.query()["returned"] == 50


def test_a_text_search_without_a_range_covers_the_last_day(api, data):
    assert api.query(grep="Order")["total_matching"] == 0
    assert api.query(grep="Order", date_from="2026-01-01")["total_matching"] == 2


def test_dates_are_normalized_like_in_the_log_list(api, data):
    assert api.query(date_from="2026-01-15T10:00:03+02:00", date_to="2026-01-15T10:00:03+02:00")["total_matching"] == 1
    assert api.query(date_from="2026-01-15T08:00:02Z", date_to="2026-01-15 08:00:02")["items"][0]["message"] == (
        "Payment retry"
    )


@pytest.mark.parametrize("field", ["date_from", "date_to"])
def test_an_invalid_date_in_a_query_is_refused(api, field):
    assert_validation_error(api.post("/api/query", json={field: "yesterday"}), field)


def test_an_inverted_range_in_a_query_is_refused(api):
    res = api.post("/api/query", json={"date_from": "2026-01-16", "date_to": "2026-01-15"})
    assert res.status_code == 422
    assert "date_from must be earlier than or equal to date_to" in json.dumps(res.json()["detail"])


def test_a_limit_that_is_not_a_number_is_refused(api):
    assert_validation_error(api.post("/api/query", json={"limit": "many"}), "limit")


def test_unknown_fields_in_a_query_are_ignored(api, data):
    assert api.query(whatever=1)["total_matching"] == 5


# ── the summary ──


def test_the_summary_names_the_filters_and_the_counts(api, data):
    assert api.query()["summary"] == "Found 5 log entries matching no filters. Returning 5 of 5."
    assert api.query(level="error", tenant="mock", iflow="Order")["summary"] == (
        "Found 1 log entry matching tenant=mock, level=ERROR, iflow~'Order'. Returning 1 of 1."
    )
    assert api.query(date_from="2026-01-15", date_to="2026-01-15 08:00:01")["summary"] == (
        "Found 2 log entries matching range=[2026-01-15 → 2026-01-15 08:00:01]. Returning 2 of 2."
    )
    assert api.query(date_from="2026-01-16")["summary"] == (
        "Found 1 log entry matching range=[2026-01-16 → ...]. Returning 1 of 1."
    )


def test_the_summary_names_a_text_search(api, data):
    summary = api.query(grep="Order", date_from="2026-01-01", date_to="2026-02-01")["summary"]
    assert summary == ("Found 2 log entries matching grep='Order', range=[2026-01-01 → 2026-02-01]. Returning 2 of 2.")


def test_the_summary_shows_the_day_a_text_search_defaults_to(api, data):
    summary = api.query(grep="nothing")["summary"]
    assert summary.startswith("Found 0 log entries matching grep='nothing', range=[")
    assert summary.endswith(". Returning 0 of 0.")


def test_the_summary_says_when_there_is_more(api, data):
    assert api.query(limit=2)["summary"] == (
        "Found 5 log entries matching no filters. Returning 2 of 5. "
        "Use a stricter filter or increase limit (max 200) to see more."
    )


def test_a_query_finds_recent_entries_of_a_text_search(api, cpi):
    now = datetime.now(UTC).replace(microsecond=0, tzinfo=None)
    seed(api, cpi, [log_line(ts=(now - timedelta(minutes=5)).strftime("%Y-%m-%d %H:%M:%S"), message="just now")])
    assert api.query(grep="just now")["returned"] == 1


# ── statistics ──


def test_the_statistics_of_an_empty_database(api):
    assert api.get("/api/stats").json() == {
        "total": 0,
        "levels": [],
        "top_errors": [],
        "iflow_stats": [],
        "iflow_error_count": 0,
        "tenant_count": 0,
        "timeline": [],
        "per_tenant": [],
    }


def test_the_statistics_of_the_demo_data(api):
    api.post("/api/demo")
    api.wait_job()
    stats = api.get("/api/stats").json()
    assert stats["total"] == 1803
    assert stats["levels"] == [
        {"lvl": "INFO", "cnt": 1264},
        {"lvl": "WARN", "cnt": 201},
        {"lvl": "DEBUG", "cnt": 185},
        {"lvl": "ERROR", "cnt": 153},
    ]
    assert stats["tenant_count"] == 1
    assert stats["iflow_error_count"] == 12
    assert stats["per_tenant"] == [
        {"tenant": "demo", "log_type": "trace", "cnt": 1803, "last_ts": "2026-01-15T13:00:13"}
    ]
    assert stats["timeline"] == []  # errors of the last 48 hours: the sample data is older
    assert stats["top_errors"][:3] == [
        {"iflow": "Demo_Delivery_Notification", "cnt": 21},
        {"iflow": "Demo_Invoice_Sync", "cnt": 18},
        {"iflow": "Demo_Stock_Update_Webshop", "cnt": 16},
    ]
    assert stats["iflow_stats"][0] == {
        "iflow": "Demo_Delivery_Notification",
        "error": 21,
        "warn": 14,
        "info": 103,
        "total": 157,
    }
    assert sum(r["cnt"] for r in stats["top_errors"]) == 153
    assert len(stats["iflow_stats"]) == 12


def test_the_statistics_are_computed_from_the_entries(api, data):
    stats = api.get("/api/stats").json()
    assert stats["total"] == 5
    assert {r["lvl"]: r["cnt"] for r in stats["levels"]} == {"INFO": 2, "ERROR": 2, "WARN": 1}
    assert stats["top_errors"] == [{"iflow": "Order_Sync", "cnt": 1}, {"iflow": "Pay_Flow", "cnt": 1}]
    assert stats["iflow_stats"] == [
        {"iflow": "Order_Sync", "error": 1, "warn": 0, "info": 2, "total": 3},
        {"iflow": "Pay_Flow", "error": 1, "warn": 1, "info": 0, "total": 2},
    ]
    assert stats["iflow_error_count"] == 2


def test_the_levels_of_the_statistics_ignore_case(api, cpi):
    seed(api, cpi, [line("2026-01-15 08:00:00", level="error"), line("2026-01-15 08:00:01", level="ERROR")])
    assert api.get("/api/stats").json()["levels"] == [{"lvl": "ERROR", "cnt": 2}]


def test_the_timeline_counts_the_errors_of_the_last_48_hours_per_hour(api, cpi):
    now = datetime.now(UTC).replace(minute=30, second=0, microsecond=0, tzinfo=None)
    stamp = "%Y-%m-%d %H:%M:%S"
    seed(
        api,
        cpi,
        [
            line((now - timedelta(hours=60)).strftime(stamp), level="ERROR"),
            line((now - timedelta(hours=2)).strftime(stamp), level="ERROR"),
            line((now - timedelta(hours=2, minutes=-10)).strftime(stamp), level="ERROR"),
            line((now - timedelta(hours=1)).strftime(stamp), level="INFO"),
        ],
    )
    timeline = api.get("/api/stats").json()["timeline"]
    assert timeline == [{"hour": (now - timedelta(hours=2)).strftime("%Y-%m-%d %H"), "cnt": 2}]


def test_the_statistics_can_be_limited_to_a_tenant(api, cpi):
    seed(api, cpi, [line("2026-01-15 08:00:00", level="ERROR")], tenant="one", name="a.log")
    seed(api, cpi, [line("2026-01-15 08:00:00"), line("2026-01-15 08:00:01")], tenant="two", name="b.log")
    assert api.get("/api/stats", params={"tenant": "one"}).json()["total"] == 1
    assert api.get("/api/stats", params={"tenant": "two"}).json()["total"] == 2
    assert api.get("/api/stats", params={"tenant": "all"}).json()["total"] == 3
    both = api.get("/api/stats").json()
    assert [(r["tenant"], r["cnt"]) for r in both["per_tenant"]] == [("one", 1), ("two", 2)]
    assert both["tenant_count"] == 2


def test_the_statistics_follow_the_data(api, cpi):
    seed(api, cpi, [line("2026-01-15 08:00:00")])
    assert api.get("/api/stats").json()["total"] == 1
    cpi.append("trace_mock.log", [line("2026-01-15 08:00:05")])
    api.fetch(tenants=["mock"], log_types=["trace"], hours=0)
    assert api.get("/api/stats").json()["total"] == 2
    api.post("/api/db/clear")
    assert api.get("/api/stats").json()["total"] == 0
