//! Versioned schema migrations.
//!
//! The `.sql` migrations are the files in `rust/server/migrations`, embedded with `include_str!`; the others are
//! functions below. They run in order of their number at start-up, each in its own transaction together
//! with its row in `schema_version`, so a failed migration leaves no trace and runs again on the next start.
//! Migrations that have run are never changed; a schema change is a new file with the next number, which has
//! to be registered in `ALL` (a test fails when the lists differ).
//!
//! Files from app versions before the table existed have no `schema_version`; they run the idempotent baseline
//! (0001) and the legacy fix-ups (0002) like a new file. A database whose version is higher than the newest
//! migration known here was written by a newer app version: the start is refused instead of guessing.

use super::storage;
use duckdb::{Connection, params};
use std::time::Instant;

const TARGET: &str = "cpi.db";

#[derive(Debug, thiserror::Error)]
pub enum MigrateError {
    #[error(
        "The database schema is at version {current}, but this app only knows versions up to {head}: it was written \
         by a newer app version. Use that version (or newer), or restore a backup made before the upgrade."
    )]
    SchemaTooNew { current: i32, head: i32 },
    #[error("migration {version:04} {name} failed: {source}")]
    Failed { version: i32, name: &'static str, source: duckdb::Error },
    #[error(transparent)]
    Duckdb(#[from] duckdb::Error),
}

pub struct Migration {
    pub version: i32,
    pub name: &'static str,
    apply: fn(&Connection) -> duckdb::Result<()>,
}

impl std::fmt::Debug for Migration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:04}_{}", self.version, self.name)
    }
}

/// All migrations, in order. `v0001` to `v0005` were also applied by the earlier Python implementation.
pub const ALL: &[Migration] = &[
    Migration {
        version: 1,
        name: "baseline",
        apply: |c| c.execute_batch(include_str!("../../migrations/v0001_baseline.sql")),
    },
    Migration { version: 2, name: "legacy_fixups", apply: legacy_fixups },
    Migration { version: 3, name: "compressed_log_texts", apply: compressed_log_texts },
    Migration { version: 4, name: "file_imports_log_type", apply: file_imports_log_type },
    Migration {
        version: 5,
        name: "fetch_run_history",
        apply: |c| c.execute_batch(include_str!("../../migrations/v0005_fetch_run_history.sql")),
    },
];

pub fn has_table(conn: &Connection, name: &str) -> duckdb::Result<bool> {
    let count: i64 = conn.query_row(
        "SELECT count(*) FROM duckdb_tables() \
         WHERE database_name = current_database() AND schema_name = 'main' AND table_name = ?",
        [name],
        |row| row.get(0),
    )?;
    Ok(count > 0)
}

/// Highest applied migration (0 for a database without `schema_version`).
pub fn current_version(conn: &Connection) -> duckdb::Result<i32> {
    if !has_table(conn, "schema_version")? {
        return Ok(0);
    }
    conn.query_row("SELECT coalesce(max(version), 0) FROM schema_version", [], |row| row.get(0))
}

/// Applies all pending migrations; returns the versions that were applied.
pub fn migrate(conn: &mut Connection, app_version: &str) -> Result<Vec<i32>, MigrateError> {
    migrate_with(conn, app_version, ALL)
}

pub fn migrate_with(
    conn: &mut Connection,
    app_version: &str,
    migrations: &[Migration],
) -> Result<Vec<i32>, MigrateError> {
    let head = migrations.last().map_or(0, |m| m.version);
    let existing = has_table(conn, "logs")?;
    let current = current_version(conn)?;
    if current > head {
        return Err(MigrateError::SchemaTooNew { current, head });
    }
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_version (
            version     INTEGER PRIMARY KEY,
            name        TEXT NOT NULL,
            applied_at  TIMESTAMP NOT NULL DEFAULT current_timestamp,
            app_version TEXT
        )",
    )?;
    let applied: Vec<i32> = {
        let mut statement = conn.prepare("SELECT version FROM schema_version")?;
        statement.query_map([], |row| row.get(0))?.collect::<duckdb::Result<_>>()?
    };
    let pending: Vec<&Migration> = migrations.iter().filter(|m| !applied.contains(&m.version)).collect();
    if pending.is_empty() {
        tracing::info!(target: TARGET, "database schema is up to date (version {current})");
        return Ok(Vec::new());
    }
    if existing && applied.is_empty() {
        tracing::info!(target: TARGET, "database from an app version without schema versions: applying baseline and fix-ups");
    }
    for m in &pending {
        let started = Instant::now();
        tracing::info!(target: TARGET, "migration {:04} {}: applying", m.version, m.name);
        let run = |conn: &mut Connection| -> duckdb::Result<()> {
            let tx = conn.transaction()?;
            (m.apply)(&tx)?;
            tx.execute(
                "INSERT INTO schema_version (version, name, app_version) VALUES (?, ?, ?)",
                params![m.version, m.name, app_version],
            )?;
            tx.commit()
        };
        if let Err(source) = run(conn) {
            tracing::error!(target: TARGET, "migration {:04} {} failed; the database is unchanged", m.version, m.name);
            return Err(MigrateError::Failed { version: m.version, name: m.name, source });
        }
        tracing::info!(target: TARGET, "migration {:04} {}: done in {:.1}s", m.version, m.name, started.elapsed().as_secs_f64());
    }
    conn.execute_batch("CHECKPOINT")?;
    Ok(pending.iter().map(|m| m.version).collect())
}

// ── 0002: bring files of app versions before versioned migrations to the baseline ──

/// Secondary indexes of old versions; they slowed down imports (ADR 0002) and block the column changes.
const LEGACY_INDEXES: [&str; 7] = [
    "idx_logs_tenant",
    "idx_logs_level",
    "idx_logs_iflow",
    "idx_logs_timestamp",
    "idx_logs_tenant_ts",
    "idx_logs_level_ts",
    "idx_logs_tenant_level",
];

/// Each step checks the schema first and does nothing when it is already done, so on current files the whole
/// migration only records its version.
fn legacy_fixups(conn: &Connection) -> duckdb::Result<()> {
    for name in LEGACY_INDEXES {
        conn.execute_batch(&format!("DROP INDEX IF EXISTS {name}"))?;
    }
    drop_logs_unique_constraint(conn)?;
    timestamp_to_native(conn)?;
    add_raw_line_column(conn)
}

/// Old files enforce UNIQUE (tenant, log_type, filename, timestamp, level, logger, message) on logs, which made
/// imports ever slower. A constraint cannot be dropped in place, so the table is rebuilt without it.
fn drop_logs_unique_constraint(conn: &Connection) -> duckdb::Result<()> {
    let has_unique: i64 = conn.query_row(
        "SELECT count(*) FROM duckdb_constraints() \
         WHERE database_name = current_database() AND table_name = 'logs' AND constraint_type = 'UNIQUE'",
        [],
        |row| row.get(0),
    )?;
    if has_unique == 0 {
        return Ok(());
    }
    tracing::info!(target: TARGET, "migrate: rebuilding logs without the legacy UNIQUE constraint (this can take a while)");
    conn.execute_batch(
        "CREATE TABLE logs_new (
            id          BIGINT PRIMARY KEY,
            tenant      TEXT NOT NULL,
            log_type    TEXT NOT NULL,
            filename    TEXT NOT NULL,
            timestamp   TEXT NOT NULL,
            level       TEXT,
            logger      TEXT,
            iflow       TEXT,
            message     TEXT,
            ip          TEXT,
            node        TEXT,
            imported_at TEXT DEFAULT CURRENT_TIMESTAMP
        );
        INSERT INTO logs_new (id, tenant, log_type, filename, timestamp, level, logger, iflow, message, ip, node, imported_at)
        SELECT id, tenant, log_type, filename, timestamp, level, logger, iflow, message, ip, node, imported_at
        FROM logs;
        DROP TABLE logs;
        ALTER TABLE logs_new RENAME TO logs;",
    )?;
    // Old files have ids that did not come from logs_id_seq (the SQLite import assigned them). DuckDB cannot
    // restart a sequence, so it is recreated past the highest id; nothing depends on it after the rebuild.
    restart_logs_sequence_past_max(conn, "current_database()")?;
    conn.execute_batch("ALTER TABLE logs ALTER COLUMN id SET DEFAULT nextval('logs_id_seq')")
}

/// Recreates `logs_id_seq` so that it starts after the highest id in `logs` and after its own last value.
pub fn restart_logs_sequence_past_max(conn: &Connection, database_expr: &str) -> duckdb::Result<()> {
    let max_id: i64 = conn.query_row("SELECT coalesce(max(id), 0) FROM logs", [], |row| row.get(0))?;
    let last: i64 = conn.query_row(
        &format!(
            "SELECT coalesce(max(last_value), 0) FROM duckdb_sequences() \
             WHERE database_name = {database_expr} AND sequence_name = 'logs_id_seq'"
        ),
        [],
        |row| row.get(0),
    )?;
    conn.execute_batch(&format!(
        "DROP SEQUENCE IF EXISTS logs_id_seq; CREATE SEQUENCE logs_id_seq START WITH {}",
        max_id.max(last) + 1
    ))
}

/// Old files store logs.timestamp as TEXT; native TIMESTAMP enables zone-map pruning on time filters. All values
/// were written by the parser in the strict `YYYY-MM-DD HH:MM:SS` format.
fn timestamp_to_native(conn: &Connection) -> duckdb::Result<()> {
    let column_type: Option<String> = conn
        .query_row(
            "SELECT data_type FROM duckdb_columns() \
             WHERE database_name = current_database() AND table_name = 'logs' AND column_name = 'timestamp'",
            [],
            |row| row.get(0),
        )
        .map(Some)
        .or_else(|e| if matches!(e, duckdb::Error::QueryReturnedNoRows) { Ok(None) } else { Err(e) })?;
    if column_type.is_none_or(|t| t.eq_ignore_ascii_case("TIMESTAMP")) {
        return Ok(());
    }
    tracing::info!(target: TARGET, "migrate: converting logs.timestamp from TEXT to TIMESTAMP");
    conn.execute_batch("ALTER TABLE logs ALTER COLUMN timestamp TYPE TIMESTAMP USING CAST(timestamp AS TIMESTAMP)")
}

/// Old files have no logs.raw_line; existing rows keep NULL.
fn add_raw_line_column(conn: &Connection) -> duckdb::Result<()> {
    let has_column: i64 = conn.query_row(
        "SELECT count(*) FROM duckdb_columns() \
         WHERE database_name = current_database() AND table_name = 'logs' AND column_name = 'raw_line'",
        [],
        |row| row.get(0),
    )?;
    if has_column > 0 {
        return Ok(());
    }
    tracing::info!(target: TARGET, "migrate: adding logs.raw_line");
    conn.execute_batch("ALTER TABLE logs ADD COLUMN raw_line TEXT")
}

// ── 0003: declare ZSTD compression for the log texts where the file supports it ──

/// New database files are created in storage version v1.5.0, so their (still empty) logs table is recreated with
/// the compressed columns. Files in an older storage version cannot use ZSTD (a declared ZSTD column would silently
/// stay uncompressed); they keep their layout until the storage upgrade (`DB_STORAGE_UPGRADE`) copies them.
fn compressed_log_texts(conn: &Connection) -> duckdb::Result<()> {
    if !storage::supports_zstd(conn, None)? {
        tracing::info!(
            target: TARGET,
            "migrate: the database file uses storage format {} without ZSTD support; set DB_STORAGE_UPGRADE=true to convert it and make the log texts smaller",
            storage::storage_version(conn, None)?
        );
        return Ok(());
    }
    let rows: i64 = conn.query_row("SELECT count(*) FROM logs", [], |row| row.get(0))?;
    if storage::texts_compressed(conn, "logs")? && rows > 0 {
        return Ok(()); // already compressed (e.g. by the storage upgrade)
    }
    let create_sql: String = conn.query_row(
        "SELECT sql FROM duckdb_tables() WHERE database_name = current_database() AND table_name = 'logs'",
        [],
        |row| row.get(0),
    )?;
    let compressed =
        storage::with_compressed_texts(&create_sql).map_err(|e| duckdb::Error::ToSqlConversionFailure(Box::new(e)))?;
    tracing::info!(target: TARGET, "migrate: rewriting logs with ZSTD-compressed text columns");
    conn.execute_batch("ALTER TABLE logs RENAME TO logs_uncompressed")?;
    conn.execute_batch(&compressed)?;
    conn.execute_batch("INSERT INTO logs SELECT * FROM logs_uncompressed ORDER BY timestamp, id")?;
    conn.execute_batch("DROP TABLE logs_uncompressed")
}

// ── 0004: key the import bookkeeping by log type as well: (tenant, log_type, filename) ──

/// Before, a trace and an HTTP log file with the same name shared one offset, so the second one was skipped.
/// Existing rows get the log type of their imported rows; rows whose log entries are gone (deleted by retention)
/// get it from the file name (CPI names files after their type, e.g. `trace_<time>.log`), otherwise "trace".
fn file_imports_log_type(conn: &Connection) -> duckdb::Result<()> {
    conn.execute_batch(
        "CREATE TABLE file_imports_new (
            tenant   TEXT NOT NULL,
            log_type TEXT NOT NULL,
            filename TEXT NOT NULL,
            lines    INTEGER NOT NULL DEFAULT 0,
            size     INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (tenant, log_type, filename)
        );
        INSERT INTO file_imports_new (tenant, log_type, filename, lines, size)
        SELECT f.tenant,
               coalesce(l.log_type, CASE WHEN lower(f.filename) LIKE 'http%' THEN 'http' ELSE 'trace' END),
               f.filename, f.lines, f.size
        FROM file_imports f
        LEFT JOIN (
            -- Before this change a file name had at most one offset; if its rows span two log types
            -- (impossible unless written by hand), take one.
            SELECT tenant, filename, min(log_type) AS log_type FROM logs GROUP BY tenant, filename
        ) l USING (tenant, filename);",
    )?;
    let moved: i64 = conn.query_row("SELECT count(*) FROM file_imports_new", [], |row| row.get(0))?;
    conn.execute_batch("DROP TABLE file_imports; ALTER TABLE file_imports_new RENAME TO file_imports")?;
    tracing::info!(target: TARGET, "migrate: file_imports keyed by log type ({moved} rows)");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use duckdb::Config;
    use regex::Regex;
    use std::collections::BTreeSet;

    fn versions(conn: &Connection) -> Vec<i32> {
        let mut statement = conn.prepare("SELECT version FROM schema_version ORDER BY version").unwrap();
        statement.query_map([], |r| r.get(0)).unwrap().collect::<duckdb::Result<_>>().unwrap()
    }

    fn tables(conn: &Connection) -> BTreeSet<String> {
        let mut statement = conn.prepare("SELECT table_name FROM duckdb_tables()").unwrap();
        statement.query_map([], |r| r.get(0)).unwrap().collect::<duckdb::Result<_>>().unwrap()
    }

    fn column_type(conn: &Connection, column: &str) -> String {
        conn.query_row(
            "SELECT data_type FROM duckdb_columns() WHERE table_name = 'logs' AND column_name = ?",
            [column],
            |r| r.get(0),
        )
        .unwrap()
    }

    fn count(conn: &Connection, sql: &str) -> i64 {
        conn.query_row(sql, [], |r| r.get(0)).unwrap()
    }

    /// A database as written by the first DuckDB versions of the app (after the import from SQLite): UNIQUE
    /// constraint and indexes on logs, TEXT timestamps, no raw_line, ids assigned by the import.
    fn create_legacy_db(conn: &Connection) {
        conn.execute_batch(
            "CREATE TABLE tenants (
                id TEXT PRIMARY KEY, name TEXT NOT NULL, api_url TEXT NOT NULL, oauth_url TEXT NOT NULL,
                client_id TEXT NOT NULL, client_secret TEXT NOT NULL, created_at TEXT DEFAULT CURRENT_TIMESTAMP
            );
            CREATE TABLE logs (
                id BIGINT PRIMARY KEY, tenant TEXT NOT NULL, log_type TEXT NOT NULL, filename TEXT NOT NULL,
                timestamp TEXT NOT NULL, level TEXT, logger TEXT, iflow TEXT, message TEXT, ip TEXT, node TEXT,
                imported_at TEXT DEFAULT CURRENT_TIMESTAMP,
                UNIQUE (tenant, log_type, filename, timestamp, level, logger, message)
            );
            CREATE INDEX idx_logs_tenant ON logs(tenant);
            CREATE INDEX idx_logs_level ON logs(level);
            CREATE TABLE file_imports (
                tenant TEXT NOT NULL, filename TEXT NOT NULL, lines INTEGER NOT NULL DEFAULT 0,
                size INTEGER NOT NULL DEFAULT 0, PRIMARY KEY (tenant, filename)
            );
            INSERT INTO logs (id, tenant, log_type, filename, timestamp, level, logger, message) VALUES
                (7, 'dev', 'trace', 'trace_1.log', '2026-01-15 10:00:00', 'INFO', 'a', 'first'),
                (900, 'dev', 'http', 'http_1.log', '2026-01-15 10:00:01', 'ERROR', 'b', 'second');
            INSERT INTO file_imports VALUES
                ('dev', 'trace_1.log', 5, 100), ('dev', 'http_1.log', 6, 200),
                ('dev', 'HTTP_gone.log', 7, 300), ('dev', 'trace_gone.log', 8, 400);",
        )
        .unwrap();
    }

    #[test]
    fn a_new_database_gets_every_migration_once() {
        let mut conn = Connection::open_in_memory().unwrap();
        assert_eq!(migrate(&mut conn, "1.2.3").unwrap(), [1, 2, 3, 4, 5]);
        assert_eq!(migrate(&mut conn, "1.2.3").unwrap(), Vec::<i32>::new());
        assert_eq!(versions(&conn), [1, 2, 3, 4, 5]);
        assert_eq!(current_version(&conn).unwrap(), 5);
        let names: Vec<String> = conn
            .prepare("SELECT name FROM schema_version ORDER BY version")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<duckdb::Result<_>>()
            .unwrap();
        assert_eq!(
            names,
            ["baseline", "legacy_fixups", "compressed_log_texts", "file_imports_log_type", "fetch_run_history"]
        );
        assert_eq!(count(&conn, "SELECT count(*) FROM schema_version WHERE app_version = '1.2.3'"), 5);
        let expected = [
            "tenants",
            "logs",
            "file_imports",
            "fetch_runs",
            "fetch_schedules",
            "settings",
            "unparsed_lines",
            "schema_version",
        ];
        assert_eq!(tables(&conn), expected.iter().map(|t| (*t).to_owned()).collect());
        assert_eq!(column_type(&conn, "timestamp"), "TIMESTAMP");
    }

    #[test]
    fn every_sql_migration_file_is_registered_and_the_versions_are_consecutive() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("migrations");
        let re = Regex::new(r"^v(\d{4})_(\w+)\.sql$").unwrap();
        let files: Vec<(i32, String)> = std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|entry| {
                let name = entry.unwrap().file_name().into_string().unwrap();
                // Only .sql files are migrations; other entries (an editor's or the OS's files) are ignored.
                if !name.ends_with(".sql") {
                    return None;
                }
                let c = re.captures(&name).unwrap_or_else(|| panic!("{name} is not named vNNNN_name.sql"));
                Some((c[1].parse().unwrap(), c[2].to_owned()))
            })
            .collect();
        assert!(!files.is_empty());
        let ours: Vec<(i32, String)> = ALL.iter().map(|m| (m.version, m.name.to_owned())).collect();
        for file in &files {
            assert!(ours.contains(file), "add migrations/v{:04}_{}.sql to ALL in the same change", file.0, file.1);
        }
        let versions: Vec<i32> = ALL.iter().map(|m| m.version).collect();
        assert_eq!(versions, (1..=i32::try_from(ALL.len()).unwrap()).collect::<Vec<_>>());
    }

    #[test]
    fn a_legacy_database_is_brought_to_the_baseline() {
        let mut conn = Connection::open_in_memory().unwrap();
        create_legacy_db(&conn);
        assert_eq!(migrate(&mut conn, "dev").unwrap(), [1, 2, 3, 4, 5]);

        assert_eq!(column_type(&conn, "timestamp"), "TIMESTAMP");
        assert_eq!(column_type(&conn, "raw_line"), "VARCHAR");
        assert_eq!(
            count(
                &conn,
                "SELECT count(*) FROM duckdb_constraints() WHERE table_name = 'logs' AND constraint_type = 'UNIQUE'"
            ),
            0
        );
        assert_eq!(count(&conn, "SELECT count(*) FROM duckdb_indexes()"), 0);
        // rows and ids are kept, in a native timestamp
        let rows: Vec<(i64, String)> = conn
            .prepare("SELECT id, CAST(timestamp AS VARCHAR) FROM logs ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<duckdb::Result<_>>()
            .unwrap();
        assert_eq!(rows, [(7, "2026-01-15 10:00:00".to_owned()), (900, "2026-01-15 10:00:01".to_owned())]);
        // new rows continue after the highest id
        conn.execute(
            "INSERT INTO logs (tenant, log_type, filename, timestamp) VALUES ('dev', 'trace', 'x', now())",
            [],
        )
        .unwrap();
        assert_eq!(count(&conn, "SELECT max(id) FROM logs"), 901);
        // the import offsets are keyed by log type: from the rows, or from the name when the rows are gone
        let keys: Vec<(String, String)> = conn
            .prepare("SELECT filename, log_type FROM file_imports ORDER BY filename")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<duckdb::Result<_>>()
            .unwrap();
        let expect =
            [("HTTP_gone.log", "http"), ("http_1.log", "http"), ("trace_1.log", "trace"), ("trace_gone.log", "trace")];
        assert_eq!(keys, expect.iter().map(|(f, t)| ((*f).to_owned(), (*t).to_owned())).collect::<Vec<_>>());
        assert_eq!(count(&conn, "SELECT sum(lines) FROM file_imports"), 26);
    }

    #[test]
    fn the_legacy_steps_do_nothing_on_a_current_database() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn, "dev").unwrap();
        conn.execute("INSERT INTO logs (tenant, log_type, filename, timestamp) VALUES ('t', 'trace', 'f', now())", [])
            .unwrap();
        legacy_fixups(&conn).unwrap();
        assert_eq!(count(&conn, "SELECT count(*) FROM logs"), 1);
    }

    #[test]
    fn a_newer_database_is_refused_and_left_alone() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn, "dev").unwrap();
        conn.execute("INSERT INTO schema_version (version, name) VALUES (6, 'later')", []).unwrap();
        let error = migrate(&mut conn, "dev").unwrap_err();
        assert!(matches!(error, MigrateError::SchemaTooNew { current: 6, head: 5 }), "{error:?}");
        assert!(
            error
                .to_string()
                .starts_with("The database schema is at version 6, but this app only knows versions up to 5")
        );
    }

    fn failing(c: &Connection) -> duckdb::Result<()> {
        c.execute_batch("CREATE TABLE half_done (n INTEGER)")?;
        c.execute_batch("SELECT * FROM does_not_exist")
    }

    #[test]
    fn a_failed_migration_leaves_no_trace_and_runs_again() {
        let mut conn = Connection::open_in_memory().unwrap();
        let ok = Migration { version: 1, name: "one", apply: |c| c.execute_batch("CREATE TABLE one (n INTEGER)") };
        let broken = Migration { version: 2, name: "two", apply: failing };
        let error = migrate_with(&mut conn, "dev", &[ok, broken]).unwrap_err();
        assert!(matches!(error, MigrateError::Failed { version: 2, name: "two", .. }), "{error:?}");
        assert!(error.to_string().starts_with("migration 0002 two failed: "));
        assert_eq!(versions(&conn), [1]);
        assert!(!tables(&conn).contains("half_done"), "the half-applied migration was rolled back");
        let fixed = Migration { version: 2, name: "two", apply: |c| c.execute_batch("CREATE TABLE two (n INTEGER)") };
        let ok = Migration { version: 1, name: "one", apply: |c| c.execute_batch("CREATE TABLE one (n INTEGER)") };
        assert_eq!(migrate_with(&mut conn, "dev", &[ok, fixed]).unwrap(), [2]);
        assert_eq!(versions(&conn), [1, 2]);
    }

    #[test]
    fn an_empty_migration_list_changes_nothing() {
        let mut conn = Connection::open_in_memory().unwrap();
        assert_eq!(migrate_with(&mut conn, "dev", &[]).unwrap(), Vec::<i32>::new());
        assert_eq!(format!("{:?}", ALL[0]), "0001_baseline");
    }

    #[test]
    fn an_old_storage_format_keeps_its_layout() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.duckdb");
        // no storage_compatibility_version: the engine's oldest default format
        let mut conn = Connection::open(&path).unwrap();
        assert_eq!(storage::storage_version(&conn, None).unwrap(), "v1.0.0+");
        migrate(&mut conn, "dev").unwrap();
        assert_eq!(versions(&conn), [1, 2, 3, 4, 5]);
        conn.execute_batch(MANY_ROWS).unwrap();
        conn.execute_batch("CHECKPOINT").unwrap();
        assert!(!text_compression(&conn).contains("ZSTD"), "{:?}", text_compression(&conn));
    }

    fn text_compression(conn: &Connection) -> BTreeSet<String> {
        let mut statement = conn
            .prepare(
                "SELECT DISTINCT compression FROM pragma_storage_info('logs') \
                 WHERE column_name IN ('message', 'raw_line') AND segment_type = 'VARCHAR'",
            )
            .unwrap();
        statement.query_map([], |r| r.get(0)).unwrap().collect::<duckdb::Result<_>>().unwrap()
    }

    const MANY_ROWS: &str = "INSERT INTO logs (tenant, log_type, filename, timestamp, message, raw_line) \
        SELECT 't', 'trace', 'f', TIMESTAMP '2026-01-01 00:00:00' + to_seconds(i), \
               'message number ' || i || ' of a repeated log text', 'raw ' || i FROM range(3000) r(i)";

    fn new_format_file(dir: &std::path::Path) -> Connection {
        let config = Config::default().with("storage_compatibility_version", "v1.5.0").unwrap();
        Connection::open_with_flags(dir.join("new.duckdb"), config).unwrap()
    }

    #[test]
    fn a_new_file_stores_the_log_texts_compressed() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = new_format_file(dir.path());
        migrate(&mut conn, "dev").unwrap();
        conn.execute_batch(MANY_ROWS).unwrap();
        conn.execute_batch("CHECKPOINT").unwrap();
        assert!(text_compression(&conn).contains("ZSTD"), "{:?}", text_compression(&conn));
        assert!(storage::texts_compressed(&conn, "logs").unwrap());
    }

    #[test]
    fn rows_in_an_uncompressed_new_file_are_rewritten_compressed() {
        let dir = tempfile::tempdir().unwrap();
        let mut conn = new_format_file(dir.path());
        // a v1.5.0 file whose logs table was created without compression, holding rows already
        conn.execute_batch(include_str!("../../migrations/v0001_baseline.sql")).unwrap();
        conn.execute_batch(MANY_ROWS).unwrap();
        conn.execute_batch("CHECKPOINT").unwrap();
        assert!(!text_compression(&conn).contains("ZSTD"));
        migrate(&mut conn, "dev").unwrap();
        conn.execute_batch("CHECKPOINT").unwrap();
        assert_eq!(count(&conn, "SELECT count(*) FROM logs"), 3000);
        assert!(text_compression(&conn).contains("ZSTD"), "{:?}", text_compression(&conn));
        assert!(!tables(&conn).contains("logs_uncompressed"));
    }
}
