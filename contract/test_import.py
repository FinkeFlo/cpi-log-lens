"""How downloaded log files become entries: parsing, multi-line messages, and never importing a line
twice however often a growing file is fetched."""

import gzip

import pytest

from helpers import log_line, numbered_lines
from mock_cpi import MockFile


def import_lines(api, cpi, lines, name="trace_a.log", **kw):
    cpi.add(name, lines, **kw)
    if not api.get("/api/tenants").json():
        api.add_tenant(cpi.tenant("mock"))
    return api.fetch(tenants=["mock"], log_types=["trace"], hours=0)


def only_entry(api) -> dict:
    (entry,) = api.entries()
    return entry


# ── parsing ──


def test_the_fields_of_a_line_become_the_fields_of_an_entry(api, cpi):
    line = log_line(
        ts="2026-03-02 14:05:09",
        level="WARN",
        logger="com.example.Mapper",
        thread="Camel (Order_Sync) thread 7 - timer://x",
        message="Something odd happened",
        ip="198.51.100.7",
        node="3",
    )
    import_lines(api, cpi, [line])
    entry = only_entry(api)
    assert entry["tenant"] == "mock"
    assert entry["log_type"] == "trace"
    assert entry["filename"] == "trace_a.log"
    assert entry["timestamp"] == "2026-03-02T14:05:09"
    assert entry["level"] == "WARN"
    assert entry["logger"] == "com.example.Mapper"
    assert entry["iflow"] == "Order_Sync"
    assert entry["message"] == "Something odd happened"
    assert entry["ip"] == "198.51.100.7"
    assert entry["node"] == "3"
    assert isinstance(entry["id"], int)
    assert isinstance(entry["imported_at"], str)

    detail = api.get(f"/api/logs/{entry['id']}").json()
    assert detail["raw_line"] == line
    assert {k: v for k, v in detail.items() if k != "raw_line"} == entry


@pytest.mark.parametrize(
    ("thread", "iflow"),
    [
        ("Camel (Order_Sync) thread 7 - timer://x", "Order_Sync"),
        ("scheduler-Order_Sync_Worker-1", "Order_Sync"),
        ("1746228855278-Order_Sync_Worker-1", "Order_Sync"),
        ("123-Plain_Name", "Plain_Name"),
        ("main", "main"),
        ("  Camel (Padded) thread 1  ", "Padded"),
    ],
)
def test_the_iflow_comes_from_the_thread_name(api, cpi, thread, iflow):
    import_lines(api, cpi, [log_line(thread=thread)])
    assert only_entry(api)["iflow"] == iflow


def test_text_around_fields_is_trimmed_and_the_timezone_field_is_ignored(api, cpi):
    line = (
        "2026-01-15 08:00:00#+0200# INFO #  com.example.Logger #anonymous#Camel (F) thread 1#c#na#na#na#na#"
        "  spaced out  #-# 192.0.2.1 # 4 "
    )
    import_lines(api, cpi, [line])
    entry = only_entry(api)
    assert entry["timestamp"] == "2026-01-15T08:00:00"
    assert (entry["level"], entry["logger"], entry["message"]) == ("INFO", "com.example.Logger", "spaced out")
    assert (entry["ip"], entry["node"]) == ("192.0.2.1", "4")


def test_a_message_may_contain_the_separator(api, cpi):
    import_lines(api, cpi, [log_line(message="a#b#c")])
    assert only_entry(api)["message"] == "a#b#c"


def test_lines_that_follow_a_line_are_part_of_its_message(api, cpi):
    stack = ["java.lang.IllegalStateException: boom", "\tat com.example.Foo.bar(Foo.java:42)", "Caused by: x"]
    first = log_line(ts="2026-01-15 08:00:00", level="ERROR", message="Failed")
    second = log_line(ts="2026-01-15 08:00:01", message="next")
    status = import_lines(api, cpi, [first, *stack, second])
    assert status["imported"] == 2

    failed, nxt = api.entries()[1], api.entries()[0]
    assert nxt["message"] == "next"
    assert failed["message"] == "Failed\n" + "\n".join(stack)
    detail = api.get(f"/api/logs/{failed['id']}").json()
    assert detail["raw_line"] == "\n".join([first, *stack])


def test_lines_before_the_first_entry_are_not_imported_as_entries(api, cpi):
    status = import_lines(api, cpi, ["garbage header", "more garbage", log_line(message="real")])
    assert (status["status"], status["warnings"], status["imported"]) == ("done", 0, 1)
    assert only_entry(api)["message"] == "real"


def test_a_file_without_a_single_entry_imports_nothing_and_is_not_an_error(api, cpi):
    status = import_lines(api, cpi, ["nothing", "to see"])
    assert (status["status"], status["status_msg"], status["imported"]) == ("done", "Completed", 0)
    assert api.logs()["total"] == 0


def test_entries_of_many_files_are_all_imported(api, cpi):
    for i in range(5):
        cpi.add(f"trace_{i}.log", numbered_lines(3, start_minute=i * 10))
    api.add_tenant(cpi.tenant("mock"))
    status = api.fetch(tenants=["mock"], log_types=["trace"], hours=0)
    assert (status["files_total"], status["files_done"], status["imported"]) == (5, 5, 15)
    assert api.logs()["total"] == 15


# ── never twice ──


def test_an_unchanged_file_is_not_downloaded_or_imported_again(api, cpi):
    import_lines(api, cpi, numbered_lines(4))
    cpi.requests.clear()
    status = api.fetch(tenants=["mock"], log_types=["trace"], hours=0)
    assert status["imported"] == 0
    assert "download trace_a.log" not in cpi.requests
    assert api.logs()["total"] == 4


def test_a_file_that_grew_adds_only_its_new_lines(api, cpi):
    import_lines(api, cpi, numbered_lines(4))
    cpi.append("trace_a.log", numbered_lines(3, start_minute=4, first=4))
    cpi.requests.clear()

    status = api.fetch(tenants=["mock"], log_types=["trace"], hours=0)
    assert status["imported"] == 3
    assert "download trace_a.log" in cpi.requests
    assert api.logs()["total"] == 7
    assert sorted(e["message"] for e in api.entries()) == sorted(f"msg {i}" for i in range(7))

    assert api.fetch(tenants=["mock"], log_types=["trace"], hours=0)["imported"] == 0
    assert api.logs()["total"] == 7


def test_repeated_identical_lines_are_separate_entries(api, cpi):
    line = log_line(message="heartbeat")
    import_lines(api, cpi, [line, line, line])
    assert api.logs()["total"] == 3
    assert api.fetch(tenants=["mock"], log_types=["trace"], hours=0)["imported"] == 0
    assert api.logs()["total"] == 3


def test_files_with_the_same_name_of_two_tenants_are_kept_apart(api, cpi):
    cpi.add("trace_a.log", numbered_lines(2))
    api.add_tenant(cpi.tenant("one"))
    api.add_tenant(cpi.tenant("two"))
    assert api.fetch(tenants=["one"], log_types=["trace"], hours=0)["imported"] == 2
    assert api.fetch(tenants=["two"], log_types=["trace"], hours=0)["imported"] == 2
    assert api.logs(tenant="one")["total"] == 2
    assert api.logs(tenant="two")["total"] == 2


def test_files_with_the_same_name_of_two_log_types_are_kept_apart(api, cpi):
    cpi.add("same.log", numbered_lines(2))
    cpi.add("same.log", numbered_lines(3, start_minute=30), log_type="http")
    api.add_tenant(cpi.tenant("mock"))
    status = api.fetch(tenants=["mock"], log_types=["trace", "http"], hours=0)
    # The mock keeps one file per name, so the second add replaced the first: one http file.
    assert status["imported"] == 3
    assert {e["log_type"] for e in api.entries()} == {"http"}


def test_a_file_that_cannot_be_read_to_the_end_is_retried_without_duplicates(api, cpi):
    lines = numbered_lines(200)
    good = gzip.compress(("\n".join(lines) + "\n").encode())
    cpi.files["trace_a.log"] = MockFile(content=good[:-20])  # a truncated gzip stream
    api.add_tenant(cpi.tenant("mock"))

    first = api.fetch(tenants=["mock"], log_types=["trace"], hours=0)
    assert first["warnings"] == 1
    assert first["problems"][0]["msg"].startswith("Import failed: trace_a.log")

    cpi.files["trace_a.log"].content = good
    second = api.fetch(tenants=["mock"], log_types=["trace"], hours=0)
    assert second["warnings"] == 0
    assert api.logs()["total"] == 200
    assert sorted(e["message"] for e in api.entries()) == sorted(f"msg {i}" for i in range(200))
