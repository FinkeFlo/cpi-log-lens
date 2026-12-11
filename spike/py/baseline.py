"""Python baseline for the spike: writes the 1M-row log file and imports it with the app's own code
(same DuckDB settings as the scale test), then times the scale-test queries. Prints one line per number."""
import asyncio
import json
import os
import resource
import sys
import time
from datetime import datetime, timedelta
from pathlib import Path

DATA = Path(sys.argv[1])
ROWS = int(sys.argv[2]) if len(sys.argv) > 2 else 1_000_000
os.environ.update(
    DB_PATH=str(DATA / "python.duckdb"), LOGS_DIR=str(DATA / "logs"), DUCKDB_MEMORY_LIMIT="256MB",
    DUCKDB_CHECKPOINT_THRESHOLD="64MB", TENANTS_CONFIG="/nonexistent", LOG_LEVEL="warning",
)
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "backend"))
from tests.support import log_line  # noqa: E402

from app.repositories import logs as logs_repo  # noqa: E402
from app.repositories.database import Database  # noqa: E402
from app.services import importer, stats  # noqa: E402

START = datetime(2026, 1, 15)
source = DATA / "large.log"
if not source.exists():
    with source.open("w", encoding="utf-8") as out:
        for i in range(ROWS):
            level = "ERROR" if i % 20 == 0 else "INFO"
            needle = " needle" if i % 5000 == 0 else ""
            out.write(log_line(ts=(START + timedelta(seconds=i)).strftime("%Y-%m-%d %H:%M:%S"), level=level,
                               thread=f"1-Scale_Flow_{i % 50}_Worker-1", message=f"processing step {i}{needle}") + "\n")

def rss_mb():
    return resource.getrusage(resource.RUSAGE_SELF).ru_maxrss / 1048576  # macOS: bytes

async def main():
    db = Database.open(DATA / "python.duckdb")
    before = rss_mb()
    t = time.perf_counter()
    n = await importer.import_log_file(db, "scale", "trace", source, source.name, 0, source.stat().st_size)
    print(json.dumps({"py_import_rows": n, "py_import_s": round(time.perf_counter() - t, 2), "py_rss_growth_mb": round(rss_mb() - before)}))
    span = dict(date_from="2026-01-15", date_to="2026-02-15")
    async def timed(name, **kw):
        t = time.perf_counter(); r = await logs_repo.query_logs(db, **kw); ms = (time.perf_counter() - t) * 1000
        print(json.dumps({"py_query": name, "ms": round(ms), "items": len(r["items"])})); return r
    first = await timed("first page (tenant)", tenant="scale", **span)
    await timed("level ERROR", level="ERROR", **span)
    await timed("iflow", iflow="Scale_Flow_7", **span)
    await timed("grep needle", grep="needle", **span)
    page = first
    for i in range(5):
        page = await timed(f"cursor page {i+1}", tenant="scale", cursor=logs_repo.Cursor.parse(page["older_cursor"]), **span)
    t = time.perf_counter(); s = await stats.get_stats(db); print(json.dumps({"py_query": "stats", "ms": round((time.perf_counter() - t) * 1000), "total": s["total"]}))
    await db.close()

asyncio.run(main())
