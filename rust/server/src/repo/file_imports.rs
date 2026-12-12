//! Import bookkeeping: rows imported per (tenant, log type, file name) and the file size seen
//! (`backend/app/repositories/file_imports.py`).

use duckdb::{Connection, OptionalExt};

/// The rows imported so far and the remote size the file had when it was last read to its end (0, 0 when unknown).
pub fn get(conn: &Connection, tenant: &str, log_type: &str, filename: &str) -> duckdb::Result<(i64, i64)> {
    Ok(conn
        .query_row(
            "SELECT lines, size FROM file_imports WHERE tenant = ? AND log_type = ? AND filename = ?",
            [tenant, log_type, filename],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)),
        )
        .optional()?
        .unwrap_or((0, 0)))
}

/// Records the rows imported so far (inside the caller's transaction).
pub fn save_lines(conn: &Connection, tenant: &str, log_type: &str, filename: &str, lines: i64) -> duckdb::Result<()> {
    conn.execute(
        "INSERT INTO file_imports (tenant, log_type, filename, lines, size) VALUES (?, ?, ?, ?, 0)
         ON CONFLICT (tenant, log_type, filename) DO UPDATE SET lines = excluded.lines",
        duckdb::params![tenant, log_type, filename, lines],
    )?;
    Ok(())
}

/// Sets the remote size of a file that was imported before sizes were recorded.
pub fn save_size(conn: &Connection, tenant: &str, log_type: &str, filename: &str, size: i64) -> duckdb::Result<()> {
    conn.execute(
        "UPDATE file_imports SET size = ? WHERE tenant = ? AND log_type = ? AND filename = ?",
        duckdb::params![size, tenant, log_type, filename],
    )?;
    Ok(())
}

/// Records a fully parsed file: its row count and the remote size it had.
pub fn save_complete(
    conn: &Connection,
    tenant: &str,
    log_type: &str,
    filename: &str,
    lines: i64,
    size: i64,
) -> duckdb::Result<()> {
    conn.execute(
        "INSERT INTO file_imports (tenant, log_type, filename, lines, size) VALUES (?, ?, ?, ?, ?)
         ON CONFLICT (tenant, log_type, filename) DO UPDATE SET lines = excluded.lines, size = excluded.size",
        duckdb::params![tenant, log_type, filename, lines, size],
    )?;
    Ok(())
}
