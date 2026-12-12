//! History of fetch jobs (`backend/app/repositories/fetch_runs.py`).

use crate::moment::{self, Stamp};
use duckdb::{Connection, OptionalExt, Row, params, params_from_iter};
use serde_json::{Value, json};
use std::collections::HashMap;

/// The newest runs that are kept; older ones are deleted when a run starts.
pub const KEEP_RUNS: i64 = 1000;

const COLUMNS: &str = "id, trigger, params, status, epoch_us(started_at), epoch_us(finished_at), files_total, \
    files_done, rows_imported, warnings, errors, error";

/// What a run has counted so far; the history shows it while the run goes on and at its end.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Counters {
    pub files_total: i64,
    pub files_done: i64,
    pub rows_imported: i64,
    pub warnings: i64,
    pub errors: i64,
    /// The final error, or the last per-tenant error.
    pub error: Option<String>,
}

/// Records a run that starts now and drops the oldest runs beyond `KEEP_RUNS`. `params` is the JSON of what it
/// fetches.
pub fn insert(conn: &Connection, id: &str, trigger: &str, params: &str, started_at: Stamp) -> duckdb::Result<()> {
    conn.execute(
        "INSERT INTO fetch_runs (id, trigger, params, status, started_at) VALUES (?, ?, ?, 'running', CAST(? AS TIMESTAMP))",
        params![id, trigger, params, moment::iso_space(started_at)],
    )?;
    conn.execute(
        "DELETE FROM fetch_runs WHERE id NOT IN (SELECT id FROM fetch_runs ORDER BY started_at DESC LIMIT ?)",
        params![KEEP_RUNS],
    )?;
    Ok(())
}

/// Saves the counters of a run; with `end` (status and time) the run is over.
pub fn update(conn: &Connection, id: &str, counters: &Counters, end: Option<(&str, Stamp)>) -> duckdb::Result<()> {
    conn.execute(
        "UPDATE fetch_runs SET files_total = ?, files_done = ?, rows_imported = ?, warnings = ?, errors = ?, error = ? \
         WHERE id = ?",
        params![
            counters.files_total,
            counters.files_done,
            counters.rows_imported,
            counters.warnings,
            counters.errors,
            counters.error,
            id
        ],
    )?;
    if let Some((status, finished_at)) = end {
        conn.execute(
            "UPDATE fetch_runs SET status = ?, finished_at = CAST(? AS TIMESTAMP) WHERE id = ?",
            params![status, moment::iso_space(finished_at), id],
        )?;
    }
    Ok(())
}

/// A time as the API shows it: UTC with an offset, a fraction only when there is one (Python's `isoformat()`).
fn utc_text(micros: Option<i64>) -> Value {
    micros.and_then(moment::from_micros).map_or(Value::Null, |stamp| Value::from(moment::iso_utc(stamp)))
}

fn as_json(row: &Row<'_>) -> duckdb::Result<Value> {
    let params_text: String = row.get(2)?;
    let parsed = serde_json::from_str::<Value>(&params_text)
        .map_err(|e| duckdb::Error::FromSqlConversionFailure(2, duckdb::types::Type::Text, Box::new(e)))?;
    Ok(json!({
        "id": row.get::<_, String>(0)?,
        "trigger": row.get::<_, String>(1)?,
        "params": parsed,
        "status": row.get::<_, String>(3)?,
        "started_at": utc_text(row.get(4)?),
        "finished_at": utc_text(row.get(5)?),
        "files_total": row.get::<_, i64>(6)?,
        "files_done": row.get::<_, i64>(7)?,
        "rows_imported": row.get::<_, i64>(8)?,
        "warnings": row.get::<_, i64>(9)?,
        "errors": row.get::<_, i64>(10)?,
        "error": row.get::<_, Option<String>>(11)?,
    }))
}

/// The newest runs first.
pub fn list(conn: &Connection, limit: i64) -> duckdb::Result<Vec<Value>> {
    conn.prepare(&format!("SELECT {COLUMNS} FROM fetch_runs ORDER BY started_at DESC LIMIT ?"))?
        .query_map(params![limit], as_json)?
        .collect()
}

pub fn get(conn: &Connection, id: &str) -> duckdb::Result<Option<Value>> {
    conn.query_row(&format!("SELECT {COLUMNS} FROM fetch_runs WHERE id = ?"), params![id], as_json).optional()
}

/// The newest run of each of the given triggers that has one, by trigger.
pub fn latest_by_trigger(conn: &Connection, triggers: &[String]) -> duckdb::Result<HashMap<String, Value>> {
    if triggers.is_empty() {
        return Ok(HashMap::new());
    }
    let marks = vec!["?"; triggers.len()].join(", ");
    let sql = format!(
        "SELECT {COLUMNS} FROM fetch_runs WHERE trigger IN ({marks}) \
         QUALIFY row_number() OVER (PARTITION BY trigger ORDER BY started_at DESC) = 1"
    );
    let runs =
        conn.prepare(&sql)?.query_map(params_from_iter(triggers), as_json)?.collect::<duckdb::Result<Vec<_>>>()?;
    Ok(runs.into_iter().filter_map(|run| Some((run.get("trigger")?.as_str()?.to_owned(), run))).collect())
}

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

    /// The table as the migrations create it.
    fn history() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE fetch_runs (id TEXT PRIMARY KEY, trigger TEXT NOT NULL, params TEXT NOT NULL,
                status TEXT NOT NULL, started_at TIMESTAMP NOT NULL, finished_at TIMESTAMP,
                files_total INTEGER NOT NULL DEFAULT 0, files_done INTEGER NOT NULL DEFAULT 0,
                rows_imported BIGINT NOT NULL DEFAULT 0, warnings INTEGER NOT NULL DEFAULT 0,
                errors INTEGER NOT NULL DEFAULT 0, error TEXT)",
        )
        .unwrap();
        conn
    }

    fn at(text: &str) -> Stamp {
        moment::to_datetime(text, false).unwrap()
    }

    #[test]
    fn a_new_run_is_running_and_has_counted_nothing() {
        let conn = history();
        insert(
            &conn,
            "r1",
            "manual",
            r#"{"tenants":["a"],"log_types":["trace"],"hours":0}"#,
            at("2026-03-02 14:05:09"),
        )
        .unwrap();
        assert_eq!(
            get(&conn, "r1").unwrap().unwrap(),
            json!({
                "id": "r1", "trigger": "manual", "params": {"tenants": ["a"], "log_types": ["trace"], "hours": 0},
                "status": "running", "started_at": "2026-03-02T14:05:09+00:00", "finished_at": null,
                "files_total": 0, "files_done": 0, "rows_imported": 0, "warnings": 0, "errors": 0, "error": null,
            })
        );
        assert_eq!(get(&conn, "unknown").unwrap(), None);
    }

    #[test]
    fn times_show_a_fraction_only_when_there_is_one() {
        let conn = history();
        insert(&conn, "r1", "manual", "{}", at("2026-03-02 14:05:09.5")).unwrap();
        update(&conn, "r1", &Counters::default(), Some(("done", at("2026-03-02 14:05:10")))).unwrap();
        let run = get(&conn, "r1").unwrap().unwrap();
        assert_eq!(run["started_at"], "2026-03-02T14:05:09.500000+00:00");
        assert_eq!(run["finished_at"], "2026-03-02T14:05:10+00:00");
    }

    #[test]
    fn counters_are_saved_while_the_run_goes_on_and_the_end_sets_status_and_time() {
        let conn = history();
        insert(&conn, "r1", "demo", "{}", at("2026-03-02 14:05:09")).unwrap();
        let counters =
            Counters { files_total: 5, files_done: 2, rows_imported: 1803, warnings: 1, errors: 3, error: None };
        update(&conn, "r1", &counters, None).unwrap();
        let run = get(&conn, "r1").unwrap().unwrap();
        assert_eq!((&run["status"], &run["finished_at"]), (&json!("running"), &Value::Null));
        assert_eq!(
            (&run["files_total"], &run["files_done"], &run["rows_imported"], &run["warnings"], &run["errors"]),
            (&json!(5), &json!(2), &json!(1803), &json!(1), &json!(3))
        );
        let counters = Counters { error: Some("Couldn't list log files.".into()), ..counters };
        update(&conn, "r1", &counters, Some(("error", at("2026-03-02 14:06:00")))).unwrap();
        let run = get(&conn, "r1").unwrap().unwrap();
        assert_eq!((&run["status"], &run["error"]), (&json!("error"), &json!("Couldn't list log files.")));
        assert_eq!(run["finished_at"], "2026-03-02T14:06:00+00:00");
    }

    #[test]
    fn the_list_has_the_newest_run_first_and_stops_at_the_limit() {
        let conn = history();
        for (id, start) in
            [("old", "2026-03-01 10:00:00"), ("new", "2026-03-03 10:00:00"), ("mid", "2026-03-02 10:00:00")]
        {
            insert(&conn, id, "manual", "{}", at(start)).unwrap();
        }
        let ids = |limit| -> Vec<String> {
            list(&conn, limit).unwrap().iter().map(|r| r["id"].as_str().unwrap().to_owned()).collect()
        };
        assert_eq!(ids(20), ["new", "mid", "old"]);
        assert_eq!(ids(2), ["new", "mid"]);
    }

    #[test]
    fn only_the_newest_runs_are_kept() {
        let conn = history();
        let first = at("2026-01-01 00:00:00");
        for n in 0..KEEP_RUNS + 5 {
            insert(&conn, &format!("run{n}"), "manual", "{}", first + moment::hours(n)).unwrap();
        }
        let kept = list(&conn, i64::MAX).unwrap();
        assert_eq!(i64::try_from(kept.len()).unwrap(), KEEP_RUNS);
        assert_eq!(kept[0]["id"], format!("run{}", KEEP_RUNS + 4));
        assert_eq!(kept.last().unwrap()["id"], "run5");
    }

    #[test]
    fn a_run_whose_params_are_not_json_is_an_error_not_a_panic() {
        let conn = history();
        insert(&conn, "r1", "manual", "{broken", at("2026-03-02 14:05:09")).unwrap();
        assert!(get(&conn, "r1").is_err());
    }

    #[test]
    fn the_latest_run_of_each_trigger_is_found() {
        let conn = history();
        for (id, trigger, start) in [
            ("r0", "schedule:a", "2026-01-15 08:00:00"),
            ("r1", "schedule:b", "2026-01-15 08:01:00"),
            ("r2", "schedule:a", "2026-01-15 08:02:00"),
            ("r3", "manual", "2026-01-15 08:03:00"),
        ] {
            insert(&conn, id, trigger, r#"{"hours":1}"#, at(start)).unwrap();
        }
        let wanted: Vec<String> = ["schedule:a", "schedule:b", "schedule:c"].map(String::from).to_vec();
        let latest = latest_by_trigger(&conn, &wanted).unwrap();
        let ids: std::collections::BTreeMap<_, _> =
            latest.iter().map(|(trigger, run)| (trigger.as_str(), run["id"].as_str().unwrap())).collect();
        assert_eq!(ids, [("schedule:a", "r2"), ("schedule:b", "r1")].into());
        assert_eq!(latest["schedule:a"]["params"], json!({"hours": 1}));
        assert!(latest_by_trigger(&conn, &[]).unwrap().is_empty());
    }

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
