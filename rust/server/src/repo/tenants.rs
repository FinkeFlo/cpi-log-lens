//! Tenants (CPI connections), `repositories/tenants.py`.

use duckdb::{Connection, OptionalExt, Row, params};
use serde_json::{Value, json};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tenant {
    pub id: String,
    pub name: String,
    pub api_url: String,
    pub oauth_url: String,
    pub client_id: String,
    pub client_secret: String,
    pub created_at: Option<String>,
}

impl Tenant {
    fn from_row(row: &Row<'_>) -> duckdb::Result<Self> {
        Ok(Self {
            id: row.get("id")?,
            name: row.get("name")?,
            api_url: row.get("api_url")?,
            oauth_url: row.get("oauth_url")?,
            client_id: row.get("client_id")?,
            client_secret: row.get("client_secret")?,
            created_at: row.get("created_at")?,
        })
    }

    /// The tenant as the API shows it: the secret is replaced by a mask.
    pub fn masked_json(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "api_url": self.api_url,
            "oauth_url": self.oauth_url,
            "client_id": self.client_id,
            "client_secret": if self.client_secret.is_empty() { "" } else { crate::schemas::SECRET_MASK },
            "created_at": self.created_at,
        })
    }
}

/// What a tenant needs besides its id.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Details {
    pub name: String,
    pub api_url: String,
    pub oauth_url: String,
    pub client_id: String,
    pub client_secret: String,
}

/// Creates the tenant or replaces its details (`created_at` stays).
pub fn upsert(conn: &Connection, id: &str, details: &Details) -> duckdb::Result<()> {
    conn.execute(
        "INSERT INTO tenants (id, name, api_url, oauth_url, client_id, client_secret) VALUES (?, ?, ?, ?, ?, ?)
         ON CONFLICT (id) DO UPDATE SET name = excluded.name, api_url = excluded.api_url,
             oauth_url = excluded.oauth_url, client_id = excluded.client_id, client_secret = excluded.client_secret",
        params![id, details.name, details.api_url, details.oauth_url, details.client_id, details.client_secret],
    )
    .map(|_| ())
}

pub fn list(conn: &Connection) -> duckdb::Result<Vec<Tenant>> {
    conn.prepare("SELECT * FROM tenants ORDER BY id")?.query_map([], Tenant::from_row)?.collect()
}

pub fn get(conn: &Connection, id: &str) -> duckdb::Result<Option<Tenant>> {
    conn.query_row("SELECT * FROM tenants WHERE id = ?", params![id], Tenant::from_row).optional()
}

/// What deleting a tenant changed besides the tenant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Deleted {
    pub entries: i64,
    pub schedules_changed: i64,
    pub schedules_deleted: i64,
}

/// Deletes a tenant in one transaction. Schedules no longer name it, and a schedule left without tenants is deleted.
/// With `purge`, its log entries, import bookkeeping and unparsed lines are deleted as well; without, they are kept
/// together, so a tenant created again with the same id continues where it stopped instead of importing its files a
/// second time.
pub fn delete(conn: &mut Connection, id: &str, purge: bool) -> duckdb::Result<Deleted> {
    let tx = conn.transaction()?;
    tx.execute("DELETE FROM tenants WHERE id = ?", params![id])?;
    let mut entries = 0;
    if purge {
        entries = tx.query_row("SELECT count(*) FROM logs WHERE tenant = ?", params![id], |row| row.get(0))?;
        for table in ["logs", "file_imports", "unparsed_lines"] {
            tx.execute(&format!("DELETE FROM {table} WHERE tenant = ?"), params![id])?;
        }
    }
    let schedules: Vec<(String, String)> = tx
        .prepare("SELECT id, tenants FROM fetch_schedules")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<duckdb::Result<_>>()?;
    let (mut schedules_changed, mut schedules_deleted) = (0, 0);
    for (schedule, tenants) in schedules {
        let tenants: Vec<String> =
            serde_json::from_str(&tenants).map_err(|e| duckdb::Error::ToSqlConversionFailure(Box::new(e)))?;
        if !tenants.iter().any(|t| t == id) {
            continue;
        }
        let rest: Vec<&String> = tenants.iter().filter(|t| *t != id).collect();
        if rest.is_empty() {
            tx.execute("DELETE FROM fetch_schedules WHERE id = ?", params![schedule])?;
            schedules_deleted += 1;
        } else {
            let rest = serde_json::to_string(&rest).map_err(|e| duckdb::Error::ToSqlConversionFailure(Box::new(e)))?;
            tx.execute("UPDATE fetch_schedules SET tenants = ? WHERE id = ?", params![rest, schedule])?;
            schedules_changed += 1;
        }
    }
    tx.commit()?;
    Ok(Deleted { entries, schedules_changed, schedules_deleted })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Settings;
    use crate::db::Database;
    use std::time::Duration;

    pub(crate) fn details(name: &str) -> Details {
        Details {
            name: name.into(),
            api_url: "https://a.example".into(),
            oauth_url: "https://a.example/t".into(),
            client_id: "c".into(),
            client_secret: "s".into(),
        }
    }

    async fn database(dir: &tempfile::TempDir) -> Database {
        let settings = Settings::from_lookup(|_| None).unwrap();
        let path = dir.path().join("t.duckdb");
        tokio::task::spawn_blocking(move || Database::open(&path, &settings).unwrap()).await.unwrap()
    }

    #[tokio::test]
    async fn a_tenant_is_created_replaced_listed_and_found() {
        let dir = tempfile::tempdir().unwrap();
        let db = database(&dir).await;
        db.write(|c| {
            upsert(c, "zeta", &details("Z"))?;
            upsert(c, "alpha", &details("First"))
        })
        .await
        .unwrap();
        let before = db.read(|c| get(c, "alpha")).await.unwrap().unwrap();
        assert!(before.created_at.as_deref().is_some_and(|t| !t.is_empty()));
        db.write(|c| upsert(c, "alpha", &Details { client_id: "c2".into(), ..details("Second") })).await.unwrap();
        let after = db.read(|c| get(c, "alpha")).await.unwrap().unwrap();
        assert_eq!((after.name.as_str(), after.client_id.as_str()), ("Second", "c2"));
        assert_eq!(after.created_at, before.created_at, "created_at stays");
        let ids: Vec<_> = db.read(list).await.unwrap().into_iter().map(|t| t.id).collect();
        assert_eq!(ids, ["alpha", "zeta"]);
        assert_eq!(db.read(|c| get(c, "ghost")).await.unwrap(), None);
        db.close(Duration::from_secs(1)).await;
    }

    #[test]
    fn the_secret_is_masked_in_json() {
        let mut tenant = Tenant {
            id: "a".into(),
            name: "A".into(),
            api_url: "u".into(),
            oauth_url: "o".into(),
            client_id: "c".into(),
            client_secret: "s3cret".into(),
            created_at: None,
        };
        assert_eq!(tenant.masked_json()["client_secret"], "••••••••");
        assert_eq!(tenant.masked_json()["created_at"], Value::Null);
        assert!(!tenant.masked_json().to_string().contains("s3cret"));
        tenant.client_secret.clear();
        assert_eq!(tenant.masked_json()["client_secret"], "");
    }

    fn seed_data(conn: &Connection) {
        conn.execute_batch(
            "INSERT INTO logs (tenant, log_type, filename, timestamp) VALUES
                 ('one', 'trace', 'a', now()), ('one', 'trace', 'a', now()), ('two', 'trace', 'a', now());
             INSERT INTO file_imports (tenant, log_type, filename, lines) VALUES ('one', 'trace', 'a', 2), ('two', 'trace', 'a', 1);
             INSERT INTO unparsed_lines (tenant, log_type, filename, line_no) VALUES ('one', 'trace', 'a', 1), ('two', 'trace', 'a', 1);
             INSERT INTO fetch_schedules (id, name, tenants, log_types) VALUES
                 ('both', 'both', '[\"one\",\"two\"]', '[\"trace\"]'),
                 ('only', 'only', '[\"one\"]', '[\"trace\"]'),
                 ('other', 'other', '[\"two\"]', '[\"trace\"]'),
                 ('everyone', 'everyone', '[\"all\"]', '[\"trace\"]');",
        )
        .unwrap();
    }

    fn count(conn: &Connection, table: &str, tenant: &str) -> i64 {
        conn.query_row(&format!("SELECT count(*) FROM {table} WHERE tenant = ?"), params![tenant], |r| r.get(0))
            .unwrap()
    }

    #[tokio::test]
    async fn deleting_a_tenant_keeps_its_data_and_fixes_the_schedules() {
        let dir = tempfile::tempdir().unwrap();
        let db = database(&dir).await;
        db.write(|c| {
            upsert(c, "one", &details("One"))?;
            upsert(c, "two", &details("Two"))?;
            seed_data(c);
            Ok(())
        })
        .await
        .unwrap();
        let deleted = db.write(|c| delete(c, "one", false)).await.unwrap();
        assert_eq!(deleted, Deleted { entries: 0, schedules_changed: 1, schedules_deleted: 1 });
        db.read(|c| {
            assert_eq!(get(c, "one")?, None);
            assert_eq!(
                (count(c, "logs", "one"), count(c, "file_imports", "one"), count(c, "unparsed_lines", "one")),
                (2, 1, 1)
            );
            let schedules: Vec<(String, String)> = c
                .prepare("SELECT id, tenants FROM fetch_schedules ORDER BY id")?
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
                .collect::<duckdb::Result<_>>()?;
            let expected = [("both", "[\"two\"]"), ("everyone", "[\"all\"]"), ("other", "[\"two\"]")];
            assert_eq!(schedules, expected.map(|(a, b)| (a.to_owned(), b.to_owned())));
            Ok(())
        })
        .await
        .unwrap();
        db.close(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn purging_deletes_the_data_of_that_tenant_only_even_when_the_tenant_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let db = database(&dir).await;
        db.write(|c| {
            upsert(c, "two", &details("Two"))?;
            seed_data(c); // "one" has data but no tenant row
            Ok(())
        })
        .await
        .unwrap();
        let deleted = db.write(|c| delete(c, "one", true)).await.unwrap();
        assert_eq!(deleted, Deleted { entries: 2, schedules_changed: 1, schedules_deleted: 1 });
        db.read(|c| {
            assert_eq!(
                (count(c, "logs", "one"), count(c, "file_imports", "one"), count(c, "unparsed_lines", "one")),
                (0, 0, 0)
            );
            assert_eq!(
                (count(c, "logs", "two"), count(c, "file_imports", "two"), count(c, "unparsed_lines", "two")),
                (1, 1, 1)
            );
            Ok(())
        })
        .await
        .unwrap();
        db.close(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn a_schedule_that_cannot_be_read_stops_the_delete_and_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let db = database(&dir).await;
        db.write(|c| {
            upsert(c, "one", &details("One"))?;
            c.execute_batch(
                "INSERT INTO fetch_schedules (id, name, tenants, log_types) VALUES ('bad', 'bad', 'not json', '[]')",
            )
        })
        .await
        .unwrap();
        assert!(db.write(|c| delete(c, "one", false)).await.is_err());
        assert!(db.read(|c| get(c, "one")).await.unwrap().is_some(), "the tenant is still there");
        db.close(Duration::from_secs(1)).await;
    }
}
