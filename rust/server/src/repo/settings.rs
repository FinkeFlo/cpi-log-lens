//! Key/value settings stored in the database, e.g. the default fetch form (`repositories/app_settings.py`).

use duckdb::{Connection, OptionalExt, params};

pub fn get(conn: &Connection, key: &str) -> duckdb::Result<Option<String>> {
    conn.query_row("SELECT value FROM settings WHERE key = ?", params![key], |row| row.get(0)).optional()
}

pub fn set(conn: &Connection, key: &str, value: &str) -> duckdb::Result<()> {
    conn.execute(
        "INSERT INTO settings (key, value) VALUES (?, ?) ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )
    .map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn conn() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE settings (key TEXT PRIMARY KEY, value TEXT NOT NULL)").unwrap();
        conn
    }

    #[test]
    fn a_setting_is_stored_and_replaced() {
        let conn = conn();
        assert_eq!(get(&conn, "k").unwrap(), None);
        set(&conn, "k", "one").unwrap();
        set(&conn, "other", "x").unwrap();
        set(&conn, "k", "two").unwrap();
        assert_eq!(get(&conn, "k").unwrap().as_deref(), Some("two"));
        assert_eq!(get(&conn, "other").unwrap().as_deref(), Some("x"));
    }
}
