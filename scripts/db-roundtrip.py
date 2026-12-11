"""One half of the check that the Python and the Rust implementation can open each other's database files.

    make <dir>    create <dir>/py.duckdb the way the Python backend does (migrated, a few rows)
    check <dir>   open <dir>/rust.duckdb (written by the Rust test `python_roundtrip`) with the Python
                  backend's migration runner and look at what the Rust side wrote

CI runs: make, then the Rust test with CPI_ROUNDTRIP_DIR=<dir>, then check (see .github/workflows/rust.yml).
Run it from backend/ with PYTHONPATH=. so that `app` is importable.
"""

import sys
from pathlib import Path

import duckdb

from app import migrations


def make(directory: Path) -> None:
    path = directory / "py.duckdb"
    path.unlink(missing_ok=True)
    conn = duckdb.connect(str(path), config={"storage_compatibility_version": "v1.5.0"})
    migrations.migrate(conn, "python-roundtrip")
    conn.execute("INSERT INTO settings VALUES ('written_by', 'python')")
    conn.execute(
        "INSERT INTO logs (tenant, log_type, filename, timestamp, level, message, raw_line) VALUES "
        "('dev', 'trace', 'a.log', '2026-01-15 10:00:00.123', 'INFO', 'grüße ✓ from python', 'raw one'), "
        "('dev', 'trace', 'a.log', '2026-01-15 10:00:01', 'ERROR', 'second', NULL)"
    )
    conn.execute("CHECKPOINT")
    conn.close()
    print(f"made {path}")


def check(directory: Path) -> None:
    path = directory / "rust.duckdb"
    conn = duckdb.connect(str(path), config={"storage_compatibility_version": "v1.5.0"})
    applied = migrations.migrate(conn, "python-roundtrip")
    assert applied == [], f"the Rust side left migrations pending: {applied}"
    rows = conn.execute("SELECT message, level, CAST(timestamp AS VARCHAR) FROM logs ORDER BY id").fetchall()
    assert rows == [("hello from rust ✓", "WARNING", "2026-02-03 04:05:06.789")], rows
    assert conn.execute("SELECT value FROM settings WHERE key = 'written_by'").fetchall() == [("rust",)]
    next_id = conn.execute(
        "INSERT INTO logs (tenant, log_type, filename, timestamp) VALUES ('d', 't', 'f', now()) RETURNING id"
    )
    assert next_id.fetchall()[0][0] > 0
    conn.execute("CHECKPOINT")
    conn.close()
    print(f"{path} is fine")


if __name__ == "__main__":
    action, directory = sys.argv[1], Path(sys.argv[2])
    {"make": make, "check": check}[action](directory)
