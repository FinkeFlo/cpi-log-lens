//! Recurring fetch schedules (`backend/app/repositories/schedules.py`). `tenants` and `log_types` are stored as JSON
//! arrays of text.

use crate::moment::{self, Stamp};
use duckdb::{Connection, OptionalExt, Row, params};
use serde_json::{Value, json};

/// What a schedule is, as the API takes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Definition {
    pub name: String,
    pub tenants: Vec<String>,
    pub log_types: Vec<String>,
    /// How far back each run fetches (0 = every file the API lists).
    pub hours: i64,
    pub interval_minutes: i64,
    pub enabled: bool,
}

/// A stored schedule.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Schedule {
    pub id: String,
    pub definition: Definition,
    /// When its last successful run ended, as text the way the database wrote it (Python wrote `+00` offsets).
    pub last_run_at: Option<String>,
    pub created_at: Option<String>,
}

fn list_of(row: &Row<'_>, column: &str) -> duckdb::Result<Vec<String>> {
    let text: String = row.get(column)?;
    serde_json::from_str(&text)
        .map_err(|e| duckdb::Error::FromSqlConversionFailure(0, duckdb::types::Type::Text, Box::new(e)))
}

impl Schedule {
    fn from_row(row: &Row<'_>) -> duckdb::Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            definition: Definition {
                name: row.get("name")?,
                tenants: list_of(row, "tenants")?,
                log_types: list_of(row, "log_types")?,
                hours: row.get("hours")?,
                interval_minutes: row.get("interval_minutes")?,
                enabled: row.get("enabled")?,
            },
            last_run_at: row.get("last_run_at")?,
            created_at: row.get("created_at")?,
        })
    }

    /// The schedule as the list shows it, before `next_run_at` and `last_run` are added.
    pub fn to_json(&self) -> Value {
        let d = &self.definition;
        json!({
            "id": self.id,
            "name": d.name,
            "tenants": d.tenants,
            "log_types": d.log_types,
            "hours": d.hours,
            "interval_minutes": d.interval_minutes,
            "enabled": d.enabled,
            "last_run_at": self.last_run_at,
            "created_at": self.created_at,
        })
    }
}

fn json_list(items: &[String]) -> String {
    Value::from(items.to_vec()).to_string()
}

pub fn create(conn: &Connection, id: &str, definition: &Definition) -> duckdb::Result<()> {
    conn.execute(
        "INSERT INTO fetch_schedules (id, name, tenants, log_types, hours, interval_minutes, enabled) \
         VALUES (?, ?, ?, ?, ?, ?, ?)",
        params![
            id,
            definition.name,
            json_list(&definition.tenants),
            json_list(&definition.log_types),
            definition.hours,
            definition.interval_minutes,
            definition.enabled
        ],
    )
    .map(|_| ())
}

/// Replaces the definition of a schedule; its last run stays. False when there is no such schedule.
pub fn update(conn: &Connection, id: &str, definition: &Definition) -> duckdb::Result<bool> {
    conn.execute(
        "UPDATE fetch_schedules SET name = ?, tenants = ?, log_types = ?, hours = ?, interval_minutes = ?, enabled = ? \
         WHERE id = ?",
        params![
            definition.name,
            json_list(&definition.tenants),
            json_list(&definition.log_types),
            definition.hours,
            definition.interval_minutes,
            definition.enabled,
            id
        ],
    )
    .map(|changed| changed > 0)
}

/// The schedules in the order they were created.
pub fn list(conn: &Connection) -> duckdb::Result<Vec<Schedule>> {
    conn.prepare("SELECT * FROM fetch_schedules ORDER BY created_at, rowid")?
        .query_map([], Schedule::from_row)?
        .collect()
}

pub fn get(conn: &Connection, id: &str) -> duckdb::Result<Option<Schedule>> {
    conn.query_row("SELECT * FROM fetch_schedules WHERE id = ?", params![id], Schedule::from_row).optional()
}

/// False when there is no such schedule.
pub fn delete(conn: &Connection, id: &str) -> duckdb::Result<bool> {
    conn.execute("DELETE FROM fetch_schedules WHERE id = ?", params![id]).map(|deleted| deleted > 0)
}

/// A run of the schedule succeeded and ended at `at`. Written the way `CURRENT_TIMESTAMP` is as text in UTC.
pub fn touch_last_run(conn: &Connection, id: &str, at: Stamp) -> duckdb::Result<()> {
    let shown = moment::iso_space(at);
    // DuckDB leaves the zeros of the fraction away (`.25`, not `.250000`).
    let shown = if shown.contains('.') { shown.trim_end_matches('0') } else { &shown };
    let text = format!("{shown}+00");
    conn.execute("UPDATE fetch_schedules SET last_run_at = ? WHERE id = ?", params![text, id]).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The table as the migrations create it.
    fn table() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE fetch_schedules (
                id TEXT PRIMARY KEY, name TEXT NOT NULL, tenants TEXT NOT NULL, log_types TEXT NOT NULL,
                hours INTEGER NOT NULL DEFAULT 24, interval_minutes INTEGER NOT NULL DEFAULT 15,
                enabled BOOLEAN NOT NULL DEFAULT true, last_run_at TEXT, created_at TEXT DEFAULT CURRENT_TIMESTAMP)",
        )
        .unwrap();
        conn
    }

    fn definition(name: &str) -> Definition {
        Definition {
            name: name.into(),
            tenants: vec!["a".into(), "b".into()],
            log_types: vec!["trace".into()],
            hours: 3,
            interval_minutes: 30,
            enabled: true,
        }
    }

    #[test]
    fn a_schedule_is_stored_and_read_back_in_the_order_it_was_created() {
        let conn = table();
        for (id, name) in [("z", "first"), ("a", "second"), ("m", "third")] {
            create(&conn, id, &definition(name)).unwrap();
        }
        let all = list(&conn).unwrap();
        assert_eq!(all.iter().map(|s| s.id.as_str()).collect::<Vec<_>>(), ["z", "a", "m"]);
        let first = &all[0];
        assert_eq!(first.definition, definition("first"));
        assert_eq!(first.last_run_at, None);
        assert!(first.created_at.as_deref().is_some_and(|t| t.starts_with("20")), "{:?}", first.created_at);
        assert_eq!(get(&conn, "a").unwrap().unwrap().definition.name, "second");
        assert_eq!(get(&conn, "nope").unwrap(), None);
    }

    #[test]
    fn the_lists_are_stored_as_json_arrays_that_python_reads_too() {
        let conn = table();
        create(&conn, "s", &Definition { tenants: vec!["a\"b".into()], ..definition("quotes") }).unwrap();
        let (tenants, log_types): (String, String) = conn
            .query_row("SELECT tenants, log_types FROM fetch_schedules", [], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap();
        assert_eq!((tenants.as_str(), log_types.as_str()), (r#"["a\"b"]"#, r#"["trace"]"#));
        assert_eq!(get(&conn, "s").unwrap().unwrap().definition.tenants, ["a\"b"]);
    }

    #[test]
    fn an_update_replaces_the_definition_and_keeps_the_last_run() {
        let conn = table();
        create(&conn, "s", &definition("old")).unwrap();
        touch_last_run(&conn, "s", moment::to_datetime("2026-01-15 08:00:00", false).unwrap()).unwrap();
        let new = Definition {
            name: "new".into(),
            tenants: vec!["x".into()],
            log_types: vec!["http".into()],
            hours: 0,
            interval_minutes: 5,
            enabled: false,
        };
        assert!(update(&conn, "s", &new).unwrap());
        let stored = get(&conn, "s").unwrap().unwrap();
        assert_eq!(stored.definition, new);
        assert_eq!(stored.last_run_at.as_deref(), Some("2026-01-15 08:00:00+00"));
        assert!(!update(&conn, "ghost", &new).unwrap());
    }

    #[test]
    fn a_schedule_is_deleted_once() {
        let conn = table();
        create(&conn, "s", &definition("x")).unwrap();
        create(&conn, "t", &definition("y")).unwrap();
        assert!(delete(&conn, "s").unwrap());
        assert!(!delete(&conn, "s").unwrap());
        assert_eq!(list(&conn).unwrap().len(), 1);
    }

    #[test]
    fn the_last_run_is_written_like_the_database_did_and_read_back_as_a_time() {
        let conn = table();
        create(&conn, "s", &definition("x")).unwrap();
        touch_last_run(&conn, "s", moment::to_datetime("2026-01-15 08:00:00.25", false).unwrap()).unwrap();
        let text = get(&conn, "s").unwrap().unwrap().last_run_at.unwrap();
        assert_eq!(text, "2026-01-15 08:00:00.25+00", "DuckDB writes the fraction without trailing zeros");
        let whole = moment::to_datetime("2026-01-15 08:00:00", false).unwrap();
        touch_last_run(&conn, "s", whole).unwrap();
        assert_eq!(get(&conn, "s").unwrap().unwrap().last_run_at.as_deref(), Some("2026-01-15 08:00:00+00"));
        touch_last_run(&conn, "s", whole + time::Duration::microseconds(100_000)).unwrap();
        assert_eq!(get(&conn, "s").unwrap().unwrap().last_run_at.as_deref(), Some("2026-01-15 08:00:00.1+00"));
        assert_eq!(moment::from_stored(&text), moment::to_datetime("2026-01-15 08:00:00.25", false));
        touch_last_run(&conn, "ghost", moment::now()).unwrap(); // nothing to change is not an error
    }

    #[test]
    fn a_schedule_shows_as_json_with_its_lists_as_lists() {
        let conn = table();
        create(&conn, "s", &Definition { enabled: false, ..definition("shown") }).unwrap();
        let mut shown = get(&conn, "s").unwrap().unwrap().to_json();
        let created = shown.as_object_mut().unwrap().remove("created_at").unwrap();
        assert!(created.is_string());
        assert_eq!(
            shown,
            json!({
                "id": "s", "name": "shown", "tenants": ["a", "b"], "log_types": ["trace"], "hours": 3,
                "interval_minutes": 30, "enabled": false, "last_run_at": null,
            })
        );
    }

    #[test]
    fn a_stored_list_that_is_not_json_is_an_error_not_a_panic() {
        let conn = table();
        conn.execute_batch(
            "INSERT INTO fetch_schedules (id, name, tenants, log_types) VALUES ('bad', 'bad', 'x', '[]')",
        )
        .unwrap();
        assert!(list(&conn).is_err());
        assert!(get(&conn, "bad").is_err());
    }
}
