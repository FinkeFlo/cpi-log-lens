//! A database file written by the Python backend opens in Rust, and the other way round. Needs the files of
//! `scripts/db-roundtrip.py`, so it only runs when `CPI_ROUNDTRIP_DIR` is set (CI does; see rust.yml):
//!
//! ```text
//! (cd backend && PYTHONPATH=. uv run python ../scripts/db-roundtrip.py make "$DIR")
//! CPI_ROUNDTRIP_DIR="$DIR" cargo test -p cpi-log-lens-server --test python_roundtrip
//! (cd backend && PYTHONPATH=. uv run python ../scripts/db-roundtrip.py check "$DIR")
//! ```

#![allow(clippy::unwrap_used)] // a test file: a failed unwrap is a failed test

use cpi_log_lens_server::config::Settings;
use cpi_log_lens_server::db::Database;
use std::path::PathBuf;
use std::time::Duration;

fn settings() -> Settings {
    Settings::from_lookup(|name| (name == "APP_VERSION").then(|| "rust-roundtrip".to_owned())).unwrap()
}

#[tokio::test]
async fn a_database_of_the_python_backend_opens_and_a_rust_one_opens_in_python() {
    let Some(dir) = std::env::var_os("CPI_ROUNDTRIP_DIR").map(PathBuf::from) else {
        eprintln!("CPI_ROUNDTRIP_DIR is not set: skipped");
        return;
    };

    // Python -> Rust: nothing is pending, the rows are all there, the texts are intact.
    let db = Database::open(&dir.join("py.duckdb"), &settings()).unwrap();
    let rows: Vec<(String, Option<String>, String)> = db
        .read(|c| {
            c.prepare("SELECT message, raw_line, CAST(timestamp AS VARCHAR) FROM logs ORDER BY id")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .collect()
        })
        .await
        .unwrap();
    assert_eq!(
        rows,
        [
            ("grüße ✓ from python".to_owned(), Some("raw one".to_owned()), "2026-01-15 10:00:00.123".to_owned()),
            ("second".to_owned(), None, "2026-01-15 10:00:01".to_owned()),
        ]
    );
    let migrations: i64 =
        db.read(|c| c.query_row("SELECT count(*) FROM schema_version", [], |r| r.get(0))).await.unwrap();
    assert_eq!(migrations, 5);
    let written_by: String = db
        .read(|c| c.query_row("SELECT value FROM settings WHERE key = 'written_by'", [], |r| r.get(0)))
        .await
        .unwrap();
    assert_eq!(written_by, "python");
    db.write(|c| c.execute("INSERT INTO settings VALUES ('rust_was_here', 'yes')", [])).await.unwrap();
    db.close(Duration::from_secs(5)).await;

    // Rust -> Python: written here, checked by `scripts/db-roundtrip.py check`.
    let path = dir.join("rust.duckdb");
    let _ = std::fs::remove_file(&path);
    let db = Database::open(&path, &settings()).unwrap();
    db.write(|c| {
        c.execute("INSERT INTO settings VALUES ('written_by', 'rust')", [])?;
        c.execute(
            "INSERT INTO logs (tenant, log_type, filename, timestamp, level, message) \
             VALUES ('dev', 'trace', 'r.log', '2026-02-03 04:05:06.789', 'WARNING', 'hello from rust ✓')",
            [],
        )
    })
    .await
    .unwrap();
    db.close(Duration::from_secs(5)).await;
}
