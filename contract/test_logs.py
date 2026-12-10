"""The log list (Browse page): order, paging by number and by cursor, filters and the entry detail."""

import re
from datetime import UTC, datetime, timedelta

import pytest

from helpers import assert_error, assert_validation_error, line, seed

CURSOR = re.compile(r"^[ona][0-9]{8}T[0-9]{6}(\.[0-9]{1,6})?_[0-9]+$")


def newest_first(entries):
    return sorted(entries, key=lambda e: (e["timestamp"], e["id"]), reverse=True)


@pytest.fixture
def forty(api, cpi):
    """40 entries, one per minute from 08:00, in file order (so ids rise with the time)."""
    seed(api, cpi, [line(f"2026-01-15 08:{m:02d}:00", message=f"m{m}") for m in range(40)])
    return api.entries()


# ── order and shape ──


def test_entries_come_newest_first(api, forty):
    assert [e["message"] for e in forty] == [f"m{m}" for m in range(39, -1, -1)]
    assert forty == newest_first(forty)


def test_the_answer_has_a_fixed_shape(api, forty):
    page = api.logs(page_size=10)
    assert set(page) == {"total", "page", "page_size", "pages", "offset", "newer_cursor", "older_cursor", "items"}
    assert (page["total"], page["page"], page["page_size"], page["pages"], page["offset"]) == (40, 1, 10, 4, 0)
    assert page["newer_cursor"] is None
    assert CURSOR.match(page["older_cursor"]) and page["older_cursor"].startswith("o")
    assert set(page["items"][0]) == {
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


def test_the_default_page_size_is_one_hundred(api, forty):
    assert api.logs()["page_size"] == 100


def test_ties_in_the_timestamp_are_ordered_by_id_newest_first(api, cpi):
    seed(api, cpi, [line("2026-01-15 08:00:00", message=f"same{i}") for i in range(5)])
    entries = api.entries()
    assert [e["id"] for e in entries] == sorted((e["id"] for e in entries), reverse=True)


def test_an_empty_list(api):
    page = api.logs()
    assert (page["total"], page["items"], page["newer_cursor"], page["older_cursor"]) == (0, [], None, None)
    assert (page["page"], page["pages"]) == (1, 1)


# ── paging by page number ──


def test_pages_by_number_cover_every_entry_once(api, forty):
    seen = []
    for number in range(1, 5):
        page = api.logs(page=number, page_size=10)
        assert (page["page"], page["offset"], page["total"]) == (number, (number - 1) * 10, 40)
        assert len(page["items"]) == 10
        seen += [e["id"] for e in page["items"]]
    assert seen == [e["id"] for e in forty]


def test_the_last_page_may_be_short_and_has_no_older_neighbour(api, forty):
    page = api.logs(page=3, page_size=15)
    assert len(page["items"]) == 10
    assert page["older_cursor"] is None
    assert page["newer_cursor"].startswith("n")


def test_a_page_beyond_the_end_is_empty(api, forty):
    page = api.logs(page=9, page_size=10)
    assert page["items"] == []
    assert (page["total"], page["pages"], page["offset"]) == (40, 4, None)
    assert page["older_cursor"] is None


def test_without_the_count_there_is_no_total(api, forty):
    page = api.logs(page_size=10, count="false")
    assert (page["total"], page["pages"]) == (None, None)
    assert len(page["items"]) == 10
    assert page["older_cursor"] is not None
    assert api.logs(page=2, page_size=10, count="false")["offset"] == 10


@pytest.mark.parametrize(
    ("params", "field"),
    [
        ({"page_size": 0}, "page_size"),
        ({"page_size": 501}, "page_size"),
        ({"page": 0}, "page"),
        ({"page": 1_000_001}, "page"),
        ({"page": "x"}, "page"),
    ],
)
def test_paging_limits(api, params, field):
    assert_validation_error(api.get("/api/logs", params=params), field)


def test_the_largest_page_size_is_five_hundred(api, forty):
    assert api.logs(page_size=500)["page_size"] == 500


# ── paging by cursor ──


def test_following_the_older_cursor_walks_the_whole_list(api, forty):
    ids, cursor, steps = [], None, 0
    while True:
        page = api.logs(page_size=7, **({"cursor": cursor} if cursor else {}))
        ids += [e["id"] for e in page["items"]]
        cursor = page["older_cursor"]
        steps += 1
        if cursor is None:
            break
    assert ids == [e["id"] for e in forty]
    assert steps == 6


def test_following_the_newer_cursor_walks_back_to_the_newest_page(api, forty):
    oldest = api.logs(page=4, page_size=10)
    ids, cursor = [e["id"] for e in oldest["items"]][::-1], oldest["newer_cursor"]
    while cursor:
        page = api.logs(cursor=cursor, page_size=10)
        ids += [e["id"] for e in page["items"]][::-1]
        cursor = page["newer_cursor"]
    assert ids == [e["id"] for e in forty][::-1]


def test_a_cursor_page_has_both_neighbours_in_the_middle(api, forty):
    first = api.logs(page_size=10)
    middle = api.logs(cursor=first["older_cursor"], page_size=10)
    assert middle["newer_cursor"].startswith("n")
    assert middle["older_cursor"].startswith("o")
    assert middle["items"][0]["id"] == forty[10]["id"]
    assert middle["total"] == 40
    assert middle["page"] is None and middle["pages"] is None
    assert middle["offset"] == 10


def test_a_cursor_never_skips_or_repeats_entries_that_share_a_second(api, cpi):
    seed(api, cpi, [line("2026-01-15 08:00:00", message=f"same{i}") for i in range(7)])
    expected = [e["id"] for e in api.entries()]
    ids, cursor = [], None
    while True:
        page = api.logs(page_size=2, **({"cursor": cursor} if cursor else {}))
        ids += [e["id"] for e in page["items"]]
        cursor = page["older_cursor"]
        if cursor is None:
            break
    assert ids == expected


def test_a_cursor_names_its_own_entry_or_not_by_its_kind(api, cpi):
    seed(api, cpi, [line("2026-01-15 08:00:00", message=f"same{i}") for i in range(5)])
    ids = [e["id"] for e in api.entries()]  # newest (highest id) first
    stamp = "20260115T080000"
    third = ids[2]

    def walk(kind, page_size=100):
        return [e["id"] for e in api.logs(cursor=f"{kind}{stamp}_{third}", page_size=page_size)["items"]]

    assert walk("o") == ids[3:]  # older than the entry
    assert walk("a") == ids[2:]  # the entry and the older ones
    assert walk("n", page_size=2) == ids[:2]  # the entries newer than it, in the list's order


def test_cursors_survive_new_entries_at_the_top(api, cpi):
    seed(api, cpi, [line(f"2026-01-15 08:{m:02d}:00", message=f"m{m}") for m in range(10)])
    first = api.logs(page_size=4)
    cpi.append("trace_mock.log", [line("2026-01-15 09:00:00", message="late")])
    api.fetch(tenants=["mock"], log_types=["trace"], hours=0)
    second = api.logs(cursor=first["older_cursor"], page_size=4)
    assert [e["message"] for e in second["items"]] == ["m5", "m4", "m3", "m2"]


@pytest.mark.parametrize("cursor", ["zzz", "o2026", "x20260115T080000_1", "o20260115T080000_0", "o20260115T080000_"])
def test_an_invalid_cursor_is_refused(api, cursor):
    body = assert_error(api.get("/api/logs", params={"cursor": cursor}), 422)
    assert body["detail"] == "cursor is invalid: pass newer_cursor or older_cursor of an answer"


def test_a_too_long_cursor_is_refused(api):
    assert_validation_error(api.get("/api/logs", params={"cursor": "o" + "1" * 50}), "cursor")


def test_only_one_way_of_choosing_the_page_is_allowed(api, forty):
    cursor = api.logs(page_size=5)["older_cursor"]
    for params in (
        {"page": 1, "cursor": cursor},
        {"page": 1, "at": "2026-01-15"},
        {"cursor": cursor, "at": "2026-01-15"},
    ):
        assert_error(api.get("/api/logs", params=params), 422, "Use only one of page, cursor and at")


def test_at_starts_the_list_at_a_time(api, forty):
    page = api.logs(at="2026-01-15T08:10:00", page_size=5)
    assert [e["message"] for e in page["items"]] == ["m10", "m9", "m8", "m7", "m6"]
    assert page["newer_cursor"] is not None


def test_at_with_a_date_means_the_end_of_that_day(api, forty):
    assert api.logs(at="2026-01-15", page_size=1)["items"][0]["message"] == "m39"
    assert api.logs(at="2026-01-14", page_size=1)["items"] == []


def test_at_with_an_offset_is_converted_to_utc(api, forty):
    page = api.logs(at="2026-01-15T10:10:00+02:00", page_size=1)  # 08:10 UTC
    assert page["items"][0]["message"] == "m10"


# ── filters ──


@pytest.fixture
def mixed(api, cpi):
    seed(
        api,
        cpi,
        [
            line("2026-01-15 08:00:00", "Order 100 received", "INFO", "com.sap.Alpha", "Order_Sync"),
            line("2026-01-15 08:00:01", "Failed: 50% done_ maybe", "ERROR", "com.sap.Beta", "order_export"),
            line("2026-01-15 08:00:02", "Retry later", "WARN", "org.other.Gamma", "Pay_Flow"),
            line("2026-01-15 08:00:03", "lower case level", "error", "com.sap.Alpha", "Pay_Flow"),
            line("2026-01-15 09:30:00", "debug stuff", "DEBUG", "com.sap.Alpha", "Pay_Flow"),
            line("2026-01-16 10:00:00", "next day 100 done", "INFO", "org.other.Gamma", "Order_Sync"),
            line("2026-01-17 23:59:59", "last second", "INFO", "com.sap.Alpha", "Odd%Name"),
        ],
    )
    return {e["message"]: e for e in api.entries()}


def messages(api, **params):
    return [e["message"] for e in api.entries(**params)]


def test_filtering_by_level_ignores_case(api, mixed):
    assert messages(api, level="ERROR") == ["lower case level", "Failed: 50% done_ maybe"]
    assert messages(api, level="error") == ["lower case level", "Failed: 50% done_ maybe"]
    assert messages(api, level="DEBUG") == ["debug stuff"]


def test_the_level_all_is_no_filter(api, mixed):
    assert len(api.entries(level="ALL")) == 7
    assert len(api.entries(level="")) == 7


def test_filtering_by_iflow_is_a_case_insensitive_substring_match(api, mixed):
    assert sorted(messages(api, iflow="order")) == sorted(
        ["Order 100 received", "Failed: 50% done_ maybe", "next day 100 done"]
    )
    assert messages(api, iflow="PAY_F") == ["debug stuff", "lower case level", "Retry later"]


def test_percent_and_underscore_in_an_iflow_filter_are_ordinary_characters(api, mixed):
    assert messages(api, iflow="%") == ["last second"]
    assert messages(api, iflow="Odd%N") == ["last second"]
    assert messages(api, iflow="Order_S") == ["next day 100 done", "Order 100 received"]
    assert messages(api, iflow="Order.S") == []
    assert messages(api, iflow="Ord_r") == []  # "_" is not "any one character"


def test_a_backslash_in_a_filter_is_an_ordinary_character(api, mixed):
    assert messages(api, iflow="\\") == []
    assert messages(api, iflow="Order\\") == []


def test_grep_searches_message_and_logger_case_insensitively(api, mixed):
    window = {"date_from": "2026-01-01", "date_to": "2026-02-01"}
    assert sorted(messages(api, grep="DONE", **window)) == ["Failed: 50% done_ maybe", "next day 100 done"]
    assert sorted(messages(api, grep="org.other", **window)) == ["Retry later", "next day 100 done"]
    assert messages(api, grep="no such text", **window) == []


def test_percent_and_underscore_in_grep_are_ordinary_characters(api, mixed):
    window = {"date_from": "2026-01-01", "date_to": "2026-02-01"}
    assert messages(api, grep="50%", **window) == ["Failed: 50% done_ maybe"]
    assert messages(api, grep="done_", **window) == ["Failed: 50% done_ maybe"]
    assert messages(api, grep="%", **window) == ["Failed: 50% done_ maybe"]
    assert messages(api, grep="_", **window) == ["Failed: 50% done_ maybe"]
    assert messages(api, grep="5_%", **window) == []


def test_text_search_without_a_range_looks_at_the_last_24_hours(api, cpi):
    now = datetime.now(UTC).replace(microsecond=0, tzinfo=None)
    stamp = "%Y-%m-%d %H:%M:%S"
    seed(
        api,
        cpi,
        [
            line((now - timedelta(hours=30)).strftime(stamp), "needle old"),
            line((now - timedelta(hours=1)).strftime(stamp), "needle recent"),
        ],
    )
    assert messages(api, grep="needle") == ["needle recent"]
    assert api.logs(grep="needle")["total"] == 1
    # Without text search, nothing is cut off.
    assert len(api.entries()) == 2
    # With both bounds the caller decides.
    both = {"date_from": (now - timedelta(hours=48)).strftime(stamp), "date_to": now.strftime(stamp)}
    assert sorted(messages(api, grep="needle", **both)) == ["needle old", "needle recent"]


def test_text_search_defaults_to_the_last_day_before_date_to(api, mixed):
    # Only date_to: the 24 hours before it.
    assert messages(api, grep="done", date_to="2026-01-16 12:00:00") == ["next day 100 done"]
    assert messages(api, grep="done", date_to="2026-01-15 12:00:00") == ["Failed: 50% done_ maybe"]
    assert messages(api, grep="done", date_to="2026-01-16 18:00:00") == ["next day 100 done"]
    assert messages(api, grep="done", date_to="2026-01-18") == []


def test_text_search_with_only_date_from_runs_up_to_now(api, mixed):
    assert sorted(messages(api, grep="done", date_from="2026-01-01")) == [
        "Failed: 50% done_ maybe",
        "next day 100 done",
    ]


def test_date_bounds_are_inclusive(api, mixed):
    exact = messages(api, date_from="2026-01-15 08:00:01", date_to="2026-01-15 08:00:02")
    assert exact == ["Retry later", "Failed: 50% done_ maybe"]


def test_a_bare_date_to_covers_the_whole_day(api, mixed):
    assert "last second" in messages(api, date_to="2026-01-17")
    assert messages(api, date_from="2026-01-16", date_to="2026-01-16") == ["next day 100 done"]


def test_a_bare_date_from_starts_at_midnight(api, mixed):
    assert messages(api, date_from="2026-01-17") == ["last second"]


def test_offset_dates_are_converted_to_utc(api, mixed):
    assert messages(api, date_from="2026-01-15T11:30:00+02:00", date_to="2026-01-15T11:30:00+02:00") == ["debug stuff"]
    assert messages(api, date_from="2026-01-15T09:30:00Z", date_to="2026-01-15T09:30:00Z") == ["debug stuff"]


def test_a_date_with_a_space_or_a_t_is_the_same(api, mixed):
    assert messages(api, date_from="2026-01-15 09:30", date_to="2026-01-15T09:30:59") == ["debug stuff"]


@pytest.mark.parametrize("value", ["yesterday", "2026-13-01", "2026-01-15T25:00:00", "15.01.2026", "2026-01-15T08"])
@pytest.mark.parametrize("field", ["date_from", "date_to"])
def test_an_invalid_date_is_refused(api, field, value):
    assert_error(api.get("/api/logs", params={field: value}), 422, f"{field} must be an ISO date or datetime")


def test_an_inverted_range_is_refused(api, mixed):
    res = api.get("/api/logs", params={"date_from": "2026-01-16", "date_to": "2026-01-15"})
    assert_error(res, 422, "date_from must be earlier than or equal to date_to")


def test_filters_combine(api, mixed):
    assert messages(api, level="INFO", iflow="order_sync", date_from="2026-01-16") == ["next day 100 done"]


def test_the_total_counts_only_matching_entries(api, mixed):
    assert api.logs(level="INFO", page_size=1)["total"] == 3
    assert api.logs(level="INFO", page_size=1)["pages"] == 3


def test_filtering_by_tenant(api, cpi):
    seed(api, cpi, [line("2026-01-15 08:00:00", "from one")], tenant="one", name="a.log")
    seed(api, cpi, [line("2026-01-15 08:00:00", "from two")], tenant="two", name="b.log")
    assert messages(api, tenant="one") == ["from one"]
    assert messages(api, tenant="two") == ["from two"]
    assert sorted(messages(api, tenant="all")) == ["from one", "from two"]
    assert sorted(messages(api)) == ["from one", "from two"]
    assert messages(api, tenant="nobody") == []


# ── the iflow list ──


def test_the_iflow_list_is_sorted_ignoring_case_and_has_no_duplicates(api, mixed):
    items = api.get("/api/logs/iflows").json()["items"]
    assert items == ["Odd%Name", "order_export", "Order_Sync", "Pay_Flow"]


def test_the_iflow_list_can_be_limited_to_a_tenant(api, cpi):
    seed(api, cpi, [line("2026-01-15 08:00:00", iflow="Only_One")], tenant="one", name="a.log")
    seed(api, cpi, [line("2026-01-15 08:00:00", iflow="Only_Two")], tenant="two", name="b.log")
    assert api.get("/api/logs/iflows", params={"tenant": "one"}).json() == {"items": ["Only_One"]}
    assert api.get("/api/logs/iflows", params={"tenant": "all"}).json() == {"items": ["Only_One", "Only_Two"]}
    assert api.get("/api/logs/iflows").json() == {"items": ["Only_One", "Only_Two"]}


def test_the_iflow_list_of_an_empty_database(api):
    assert api.get("/api/logs/iflows").json() == {"items": []}


# ── one entry ──


def test_an_entry_by_id(api, forty):
    entry = forty[0]
    detail = api.get(f"/api/logs/{entry['id']}")
    assert detail.status_code == 200
    assert detail.json()["id"] == entry["id"]
    assert "raw_line" in detail.json()


def test_an_unknown_entry_answers_404(api, forty):
    assert_error(api.get("/api/logs/99999999"), 404, "Entry not found")


def test_an_entry_id_must_be_a_number(api):
    assert_validation_error(api.get("/api/logs/abc"), "entry_id")
