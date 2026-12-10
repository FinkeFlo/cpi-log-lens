"""Behaviour with a lot of data: memory while importing and the speed of the common queries.

Marked `perf`: not part of the normal run (about 5 s and a few hundred MB), run it with
`uv run pytest -m perf`. DuckDB gets a small memory limit, so importing a 150 MB file must not raise
the process's peak memory by anything like the file size: that catches a change that reads a file
whole. The time limits are 20 to 100 times what a healthy build needs (queries take 10 to 50 ms
here), so a slow CI machine does not trip them but a query that starts scanning everything does.
SCALE_ROWS changes the data size (default 1000000, a 150 MB file).
"""

import os
import resource
import sys
import time
from datetime import datetime, timedelta
from pathlib import Path

import pytest

from app.services import importer
from tests.support import app_db, log_line

pytestmark = [pytest.mark.anyio, pytest.mark.perf]

ROWS = int(os.environ.get("SCALE_ROWS", "1000000"))
START = datetime(2026, 1, 15, 0, 0, 0)
STEP_SECONDS = 1  # 1000000 rows span about 11.5 days
IFLOWS = 50
NEEDLE_EVERY = 5000


def write_large_log(path: Path, rows: int) -> None:
    """A trace file of `rows` synthetic entries: 5 % errors, 50 IFlows, a rare word every 5000 rows."""
    with path.open("w", encoding="utf-8") as out:
        for i in range(rows):
            level = "ERROR" if i % 20 == 0 else "INFO"
            needle = " needle" if i % NEEDLE_EVERY == 0 else ""
            out.write(
                log_line(
                    ts=(START + timedelta(seconds=i * STEP_SECONDS)).strftime("%Y-%m-%d %H:%M:%S"),
                    level=level,
                    thread=f"1-Scale_Flow_{i % IFLOWS}_Worker-1",
                    message=f"processing step {i}{needle}",
                )
                + "\n"
            )


def peak_rss_mb() -> float:
    peak = resource.getrusage(resource.RUSAGE_SELF).ru_maxrss
    return peak / (1024 * 1024) if sys.platform == "darwin" else peak / 1024  # bytes on macOS, KiB on Linux


@pytest.fixture
def small_duckdb(settings, monkeypatch):
    """A DuckDB that may use only a little memory, as in a small container. Listed before `client`."""
    monkeypatch.setattr(settings, "duckdb_memory_limit", "256MB")
    monkeypatch.setattr(settings, "duckdb_checkpoint_threshold", "64MB")


async def timed(client, path: str, params: dict, budget_seconds: float) -> dict:
    started = time.perf_counter()
    response = await client.get(path, params=params)
    elapsed = time.perf_counter() - started
    assert response.status_code == 200, response.text
    print(f"  {path} {params}: {elapsed * 1000:.0f} ms")
    assert elapsed < budget_seconds, f"{path} {params} took {elapsed:.1f} s (budget {budget_seconds} s)"
    return response.json()


async def test_import_memory_is_bounded_and_queries_stay_fast(small_duckdb, client, tmp_path):
    source = tmp_path / "large.log"
    write_large_log(source, ROWS)
    size_mb = source.stat().st_size / (1024 * 1024)

    rss_before = peak_rss_mb()
    started = time.perf_counter()
    inserted = await importer.import_log_file(app_db(), "scale", "trace", source, source.name, 0, source.stat().st_size)
    import_seconds = time.perf_counter() - started
    growth = peak_rss_mb() - rss_before
    print(f"\n  import: {ROWS} rows, {size_mb:.0f} MB file, {import_seconds:.1f} s, peak memory +{growth:.0f} MB")
    assert inserted == ROWS
    # The file is read in batches: memory must not grow with the file size.
    assert growth < 450, f"importing a {size_mb:.0f} MB file raised peak memory by {growth:.0f} MB"
    assert import_seconds < 60

    span = {"date_from": "2026-01-15", "date_to": "2026-02-15"}
    first = await timed(client, "/api/logs", {"tenant": "scale", **span}, 1)
    assert first["items"], "the first page has entries"

    errors = await timed(client, "/api/logs", {"level": "ERROR", **span}, 1)
    assert errors["items"] and {item["level"] for item in errors["items"]} == {"ERROR"}

    one_flow = await timed(client, "/api/logs", {"iflow": "Scale_Flow_7", **span}, 1)
    assert one_flow["items"] and {item["iflow"] for item in one_flow["items"]} == {"Scale_Flow_7"}

    needle = await timed(client, "/api/logs", {"grep": "needle", **span}, 2)
    assert needle["items"] and all("needle" in item["message"] for item in needle["items"])

    # Walk five pages with the cursors: each page costs about the same, none scans from the start.
    page = first
    for _ in range(5):
        cursor = page.get("older_cursor")
        assert cursor, "there are more pages"
        page = await timed(client, "/api/logs", {"tenant": "scale", "cursor": cursor, **span}, 1)

    stats = await timed(client, "/api/stats", {}, 2)
    assert stats["total"] == ROWS
