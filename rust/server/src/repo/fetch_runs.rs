//! History of fetch jobs (`backend/app/repositories/fetch_runs.py`). Only what the start of the app needs so far;
//! the rest comes with fetching (phase 4).

use crate::moment::{self, Stamp};
use duckdb::Connection;

/// Runs still marked running were cut off by a stop or crash of the app: they are marked interrupted. Returns how
/// many there were.
pub fn mark_interrupted(conn: &Connection, now: Stamp) -> duckdb::Result<i64> {
    let running: i64 = conn.query_row("SELECT count(*) FROM fetch_runs WHERE status = 'running'", [], |r| r.get(0))?;
    conn.execute(
        "UPDATE fetch_runs SET status = 'interrupted', finished_at = CAST(? AS TIMESTAMP) WHERE status = 'running'",
        [moment::iso_space(now)],
    )?;
    Ok(running)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_that_were_still_running_are_marked_interrupted() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE fetch_runs (id VARCHAR, status VARCHAR, finished_at TIMESTAMP);
             INSERT INTO fetch_runs VALUES ('a', 'running', NULL), ('b', 'done', TIMESTAMP '2026-01-01 00:00:00'), ('c', 'running', NULL);",
        )
        .unwrap();
        let now = moment::to_datetime("2026-01-15 08:00:00", false).unwrap();
        assert_eq!(mark_interrupted(&conn, now).unwrap(), 2);
        let status = |id: &str| -> (String, String) {
            conn.query_row("SELECT status, CAST(finished_at AS VARCHAR) FROM fetch_runs WHERE id = ?", [id], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .unwrap()
        };
        assert_eq!(status("a"), ("interrupted".into(), "2026-01-15 08:00:00".into()));
        assert_eq!(status("b"), ("done".into(), "2026-01-01 00:00:00".into()));
        assert_eq!(mark_interrupted(&conn, now).unwrap(), 0);
    }
}
