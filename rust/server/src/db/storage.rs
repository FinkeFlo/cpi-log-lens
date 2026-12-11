//! Database file storage: format checks, the compressed-storage upgrade and backups (`backend/app/storage.py`).
//!
//! DuckDB compresses long text columns with FSST by default. ZSTD makes the log texts (message, raw_line) several
//! times smaller, but only in files with storage version v1.2.0 or newer; in older files a column declared ZSTD
//! silently stays uncompressed. The storage version of a file is fixed when it is created, so an existing file is
//! upgraded by copying everything into a new file and swapping the files.
//!
//! A file in storage version v1.5.0 can only be opened by DuckDB 1.5 or newer.

use duckdb::{Config, Connection, params};
use regex::Regex;
use std::path::{Path, PathBuf};
use std::time::Instant;

const TARGET: &str = "cpi.db";
/// Storage version of upgraded files (new files get it from the connection settings).
pub const TARGET_STORAGE_VERSION: &str = "v1.5.0";
/// Oldest storage version in which ZSTD is used for a column declared with it.
const ZSTD_MIN_VERSION: [u32; 3] = [1, 2, 0];
const COMPRESSED_COLUMNS: [&str; 2] = ["message", "raw_line"];

/// The storage upgrade could not be done; the database file is unchanged.
#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct StorageUpgradeError(pub String);

impl From<duckdb::Error> for StorageUpgradeError {
    fn from(e: duckdb::Error) -> Self {
        StorageUpgradeError(format!("copy failed: {e}"))
    }
}

fn quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

/// `v1.0.0+` gives `[1, 0, 0]`.
pub fn parse_version(tag: &str) -> [u32; 3] {
    let mut version = [0; 3];
    let numbers = tag.split(|c: char| !c.is_ascii_digit()).filter(|s| !s.is_empty()).filter_map(|s| s.parse().ok());
    for (slot, n) in version.iter_mut().zip(numbers) {
        *slot = n;
    }
    version
}

/// Storage version tag of an attached database, e.g. `v1.0.0+` (default: the current one).
pub fn storage_version(conn: &Connection, database: Option<&str>) -> duckdb::Result<String> {
    let tag: Option<Option<String>> = conn
        .query_row(
            "SELECT tags['storage_version'] FROM duckdb_databases() WHERE database_name = coalesce(?, current_database())",
            params![database],
            |row| row.get(0),
        )
        .map(Some)
        .or_else(|e| if matches!(e, duckdb::Error::QueryReturnedNoRows) { Ok(None) } else { Err(e) })?;
    Ok(tag.flatten().unwrap_or_else(|| "v0.0.0".to_owned()))
}

pub fn supports_zstd(conn: &Connection, database: Option<&str>) -> duckdb::Result<bool> {
    Ok(parse_version(&storage_version(conn, database)?) >= ZSTD_MIN_VERSION)
}

/// The CREATE TABLE statement of logs with ZSTD declared for the text columns.
pub fn with_compressed_texts(create_sql: &str) -> Result<String, StorageUpgradeError> {
    let mut sql = create_sql.to_owned();
    for column in COMPRESSED_COLUMNS {
        let pattern = Regex::new(&format!(r"\b{column} VARCHAR\b")).map_err(|e| StorageUpgradeError(e.to_string()))?;
        // Columns that already declare a compression are left alone (Python: a negative lookahead).
        let found: Vec<_> =
            pattern.find_iter(&sql).filter(|m| !sql[m.end()..].starts_with(" USING COMPRESSION")).collect();
        let [only] = found.as_slice() else {
            return Err(StorageUpgradeError(format!("unexpected definition of logs.{column}: {create_sql}")));
        };
        let end = only.end();
        sql.insert_str(end, " USING COMPRESSION zstd");
    }
    Ok(sql)
}

/// True when every stored segment of the log text columns is ZSTD (or constant: a segment with one repeated value,
/// e.g. all NULL).
pub fn texts_compressed(conn: &Connection, table: &str) -> duckdb::Result<bool> {
    let mut statement = conn.prepare(
        "SELECT DISTINCT compression FROM pragma_storage_info(?) \
         WHERE column_name IN ('message', 'raw_line') AND segment_type = 'VARCHAR'",
    )?;
    let kinds: Vec<String> = statement.query_map([table], |row| row.get(0))?.collect::<duckdb::Result<_>>()?;
    Ok(kinds.iter().all(|k| k == "ZSTD" || k == "Constant"))
}

/// Whether the file would get smaller from the compressed-storage upgrade.
pub fn needs_upgrade(path: &Path) -> duckdb::Result<bool> {
    let conn = Connection::open_with_flags(path, Config::default().access_mode(duckdb::AccessMode::ReadOnly)?)?;
    if !supports_zstd(&conn, None)? {
        return Ok(true);
    }
    let has_logs: i64 = conn.query_row(
        "SELECT count(*) FROM duckdb_tables() WHERE database_name = current_database() AND table_name = 'logs'",
        [],
        |row| row.get(0),
    )?;
    Ok(has_logs > 0 && !texts_compressed(&conn, "logs")?)
}

fn tables(conn: &Connection, database: &str) -> duckdb::Result<Vec<String>> {
    let mut statement = conn.prepare(
        "SELECT table_name FROM duckdb_tables() WHERE database_name = ? AND schema_name = 'main' ORDER BY table_name",
    )?;
    statement.query_map([database], |row| row.get(0))?.collect()
}

fn count(conn: &Connection, table: &str) -> duckdb::Result<i64> {
    conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| row.get(0))
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    name.push(suffix);
    path.with_file_name(name)
}

fn remove_if_exists(path: &Path) {
    let _ = std::fs::remove_file(path);
}

/// Rewrites the database at `path` into storage version v1.5.0 with ZSTD for the log texts and the log rows sorted
/// by time, then swaps the files. Every table, sequence and row is copied and verified before the swap. The old
/// file is kept next to the new one as `<name>.bak-<UTC time>`; its path is returned.
///
/// Must run while no connection has the file open. Fails (with the file unchanged) when something is off, e.g. not
/// enough free disk space.
pub fn upgrade_file(
    path: &Path,
    memory_limit: &str,
    threads: u32,
    temp_dir: &str,
) -> Result<PathBuf, StorageUpgradeError> {
    let started = Instant::now();
    let wal = with_suffix(path, ".wal");
    let io = |e: std::io::Error| StorageUpgradeError(format!("copy failed: {e}"));
    let size = std::fs::metadata(path).map_err(io)?.len() + std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0);
    let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or_else(|| Path::new("."));
    let free = fs4::available_space(parent).map_err(io)?;
    if (free as f64) < size as f64 * 1.1 {
        return Err(StorageUpgradeError(format!(
            "not enough free disk space: the copy needs up to {size} bytes, {free} are free"
        )));
    }

    let temp = if temp_dir.is_empty() { with_suffix(path, ".tmp").display().to_string() } else { temp_dir.to_owned() };
    let config = || -> duckdb::Result<Config> {
        Config::default()
            .with("memory_limit", memory_limit)?
            .with("threads", threads.to_string())?
            .with("temp_directory", &temp)
    };
    // Fold a WAL left behind by a crash into the file, so the copy sees everything.
    Connection::open_with_flags(path, config()?)?.execute_batch("CHECKPOINT")?;

    let new = with_suffix(path, ".upgrade");
    remove_if_exists(&new);
    remove_if_exists(&with_suffix(&new, ".wal"));

    let copy = || -> Result<(), StorageUpgradeError> {
        let conn = Connection::open_in_memory_with_flags(config()?)?;
        conn.execute_batch(&format!("ATTACH {} AS old_db (READ_ONLY)", quote(&path.display().to_string())))?;
        conn.execute_batch(&format!(
            "ATTACH {} AS new_db (STORAGE_VERSION '{TARGET_STORAGE_VERSION}')",
            quote(&new.display().to_string())
        ))?;
        tracing::info!(
            target: TARGET,
            "storage upgrade: {} ({}, {:.1} MB) -> {TARGET_STORAGE_VERSION}",
            path.file_name().and_then(|n| n.to_str()).unwrap_or(""),
            storage_version(&conn, Some("old_db"))?,
            size as f64 / 1e6
        );
        let all = tables(&conn, "old_db")?;
        if !all.iter().any(|t| t == "logs") {
            return Err(StorageUpgradeError("the database has no logs table".into()));
        }
        // Tables (with constraints and defaults), sequences with their counters, …
        conn.execute_batch("COPY FROM DATABASE old_db TO new_db (SCHEMA)")?;
        let logs_sql: String = conn.query_row(
            "SELECT sql FROM duckdb_tables() WHERE database_name = 'new_db' AND table_name = 'logs'",
            [],
            |row| row.get(0),
        )?;
        conn.execute_batch("USE new_db")?;
        // … but logs is recreated with compressed text columns, and its sequence restarts past the highest id
        // (older files may have ids from elsewhere).
        conn.execute_batch("DROP TABLE logs")?;
        let max_id: i64 = conn.query_row("SELECT coalesce(max(id), 0) FROM old_db.logs", [], |row| row.get(0))?;
        let last: i64 = conn.query_row(
            "SELECT coalesce(max(last_value), 0) FROM duckdb_sequences() \
             WHERE database_name = 'old_db' AND sequence_name = 'logs_id_seq'",
            [],
            |row| row.get(0),
        )?;
        conn.execute_batch(&format!(
            "DROP SEQUENCE IF EXISTS logs_id_seq; CREATE SEQUENCE logs_id_seq START WITH {}",
            max_id.max(last) + 1
        ))?;
        conn.execute_batch(&with_compressed_texts(&logs_sql)?)?;

        for table in &all {
            let t0 = Instant::now();
            let order = if table == "logs" { " ORDER BY timestamp, id" } else { "" };
            conn.execute_batch(&format!("INSERT INTO new_db.{table} SELECT * FROM old_db.{table}{order}"))?;
            tracing::info!(target: TARGET, "storage upgrade: copied {table} in {:.1}s", t0.elapsed().as_secs_f64());
        }
        conn.execute_batch("CHECKPOINT new_db")?;

        for table in &all {
            let (before, after) =
                (count(&conn, &format!("old_db.{table}"))?, count(&conn, &format!("new_db.{table}"))?);
            if before != after {
                return Err(StorageUpgradeError(format!(
                    "row count of {table} differs after the copy: {before} vs {after}"
                )));
            }
        }
        if count(&conn, "new_db.logs")? > 0 && !texts_compressed(&conn, "new_db.logs")? {
            return Err(StorageUpgradeError("the log texts in the new file are not ZSTD-compressed".into()));
        }
        conn.execute_batch("USE memory; DETACH new_db; DETACH old_db")?;
        Ok(())
    };
    if let Err(e) = copy() {
        remove_if_exists(&new);
        remove_if_exists(&with_suffix(&new, ".wal"));
        return Err(e);
    }

    // Swap: keep the old file under a second name (a hard link, no copy), then atomically put the new file in
    // place. A crash in between leaves the old file.
    let stamp = time::OffsetDateTime::now_utc()
        .format(time::macros::format_description!("[year][month][day]-[hour][minute][second]"))
        .map_err(|e| StorageUpgradeError(e.to_string()))?;
    let backup = with_suffix(path, &format!(".bak-{stamp}"));
    std::fs::hard_link(path, &backup).map_err(io)?;
    std::fs::rename(&new, path).map_err(io)?;
    tracing::info!(
        target: TARGET,
        "storage upgrade: done in {:.0}s, {:.1} MB -> {:.1} MB; the old file is kept as {}",
        started.elapsed().as_secs_f64(),
        size as f64 / 1e6,
        std::fs::metadata(path).map(|m| m.len()).unwrap_or(0) as f64 / 1e6,
        backup.file_name().and_then(|n| n.to_str()).unwrap_or("")
    );
    Ok(backup)
}

/// Copies the whole open database (all tables, sequences, compression settings) into a new file `dest` with the
/// same storage version. Runs on the writer connection.
pub fn backup_to(conn: &Connection, dest: &Path) -> duckdb::Result<()> {
    let part = with_suffix(dest, ".partial");
    remove_if_exists(&part);
    let source: String = conn.query_row("SELECT current_database()", [], |row| row.get(0))?;
    let version = parse_version(&storage_version(conn, None)?);
    let version = format!("v{}.{}.{}", version[0], version[1], version[2]);
    conn.execute_batch(&format!(
        "ATTACH {} AS backup_db (STORAGE_VERSION '{version}')",
        quote(&part.display().to_string())
    ))?;
    if let Err(e) = conn.execute_batch(&format!("COPY FROM DATABASE \"{source}\" TO backup_db")) {
        let _ = conn.execute_batch("DETACH backup_db");
        remove_if_exists(&part);
        return Err(e);
    }
    conn.execute_batch("DETACH backup_db")?;
    std::fs::rename(&part, dest).map_err(|e| duckdb::Error::ToSqlConversionFailure(Box::new(e)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::migrations;
    use std::collections::BTreeMap;

    fn table_counts(conn: &Connection, database: Option<&str>) -> BTreeMap<String, i64> {
        let prefix = database.map(|d| format!("{d}.")).unwrap_or_default();
        let mut statement = conn
            .prepare("SELECT table_name FROM duckdb_tables() WHERE database_name = coalesce(?, current_database())")
            .unwrap();
        let names: Vec<String> =
            statement.query_map(params![database], |r| r.get(0)).unwrap().collect::<duckdb::Result<_>>().unwrap();
        names.into_iter().map(|t| (t.clone(), count(conn, &format!("{prefix}{t}")).unwrap())).collect()
    }

    fn compression(conn: &Connection) -> Vec<String> {
        let mut statement = conn
            .prepare(
                "SELECT DISTINCT compression FROM pragma_storage_info('logs') \
                 WHERE column_name IN ('message', 'raw_line') AND segment_type = 'VARCHAR' ORDER BY 1",
            )
            .unwrap();
        statement.query_map([], |r| r.get(0)).unwrap().collect::<duckdb::Result<_>>().unwrap()
    }

    /// A database as written before the compressed format: default (old) storage version, uncompressed log
    /// texts, rows not in time order, a sequence behind max(id).
    fn make_old_format_db(path: &Path, rows: i64) {
        let mut conn = Connection::open(path).unwrap(); // no storage_compatibility_version: old format
        migrations::migrate(&mut conn, "dev").unwrap();
        conn.execute_batch(&format!(
            "INSERT INTO tenants (id, name, api_url, oauth_url, client_id, client_secret) VALUES
                ('dev', 'DEV', 'https://x.example', 'https://x.example/t', 'c', 's');
             INSERT INTO logs (tenant, log_type, filename, timestamp, level, message, raw_line)
                SELECT 'dev', 'trace', 'f' || (i % 7) || '.log',
                       TIMESTAMP '2026-01-15 00:00:00' + to_seconds((i * 7919) % {rows}),
                       'INFO', 'message number ' || i || ' of a repeated log text', 'raw ' || i
                FROM range({rows}) r(i);
             INSERT INTO logs (id, tenant, log_type, filename, timestamp) VALUES (50000, 'dev', 'trace', 'x', now());
             INSERT INTO file_imports VALUES ('dev', 'trace', 'f1.log', 10, 1234);
             INSERT INTO unparsed_lines (tenant, log_type, filename, line_no, raw_text) VALUES ('dev', 'trace', 'f1.log', 1, 'x');
             INSERT INTO settings VALUES ('k', 'v');
             INSERT INTO fetch_schedules (id, name, tenants, log_types) VALUES ('s1', 'n', '[\"all\"]', '[\"trace\"]');
             CHECKPOINT"
        ))
        .unwrap();
    }

    fn open_read_only(path: &Path) -> Connection {
        Connection::open_with_flags(path, Config::default().access_mode(duckdb::AccessMode::ReadOnly).unwrap()).unwrap()
    }

    #[test]
    fn versions_are_parsed_from_their_tags() {
        assert_eq!(parse_version("v1.0.0+"), [1, 0, 0]);
        assert_eq!(parse_version("v1.5.0+"), [1, 5, 0]);
        assert_eq!(parse_version("v0.10.2"), [0, 10, 2]);
        assert_eq!(parse_version("v2"), [2, 0, 0]);
        assert_eq!(parse_version("garbage"), [0, 0, 0]);
        assert!(parse_version("v1.1.0") < ZSTD_MIN_VERSION && parse_version("v1.2.0+") >= ZSTD_MIN_VERSION);
    }

    #[test]
    fn the_create_statement_gets_zstd_for_the_text_columns() {
        let sql = "CREATE TABLE logs(id BIGINT, message VARCHAR, ip VARCHAR, raw_line VARCHAR, other_message VARCHAR)";
        assert_eq!(
            with_compressed_texts(sql).unwrap(),
            "CREATE TABLE logs(id BIGINT, message VARCHAR USING COMPRESSION zstd, ip VARCHAR, \
             raw_line VARCHAR USING COMPRESSION zstd, other_message VARCHAR)"
        );
        // not applicable twice, not applicable to something that has no such columns
        let done = with_compressed_texts(sql).unwrap();
        assert!(with_compressed_texts(&done).unwrap_err().0.starts_with("unexpected definition of logs.message"));
        assert!(with_compressed_texts("CREATE TABLE logs(id BIGINT)").is_err());
        assert!(
            with_compressed_texts("CREATE TABLE logs(message VARCHAR, message VARCHAR, raw_line VARCHAR)").is_err()
        );
    }

    #[test]
    fn storage_versions_are_read_from_the_database() {
        let dir = tempfile::tempdir().unwrap();
        make_old_format_db(&dir.path().join("old.duckdb"), 10);
        let conn = open_read_only(&dir.path().join("old.duckdb"));
        assert_eq!(storage_version(&conn, None).unwrap(), "v1.0.0+");
        assert!(!supports_zstd(&conn, None).unwrap());
        assert_eq!(storage_version(&conn, Some("no_such_database")).unwrap(), "v0.0.0");
        let memory = Connection::open_in_memory().unwrap();
        assert!(!supports_zstd(&memory, None).unwrap()); // an in-memory database has no version tag
    }

    #[test]
    fn the_upgrade_copies_everything_and_compresses() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.duckdb");
        make_old_format_db(&path, 3000);
        let (before, old_rows) = {
            let conn = open_read_only(&path);
            assert_eq!(storage_version(&conn, None).unwrap(), "v1.0.0+");
            let rows: Vec<String> = conn
                .prepare("SELECT CAST(l AS VARCHAR) FROM logs l ORDER BY id")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<duckdb::Result<_>>()
                .unwrap();
            (table_counts(&conn, None), rows)
        };
        assert!(needs_upgrade(&path).unwrap());

        let backup = upgrade_file(&path, "1GB", 2, "").unwrap();

        assert!(backup.file_name().unwrap().to_str().unwrap().starts_with("old.duckdb.bak-"));
        assert!(!dir.path().join("old.duckdb.upgrade").exists());
        let conn = Connection::open(&path).unwrap();
        assert_eq!(storage_version(&conn, None).unwrap(), "v1.5.0+");
        assert_eq!(table_counts(&conn, None), before);
        assert_eq!(before.len(), 8, "{before:?}");
        let rows: Vec<String> = conn
            .prepare("SELECT CAST(l AS VARCHAR) FROM logs l ORDER BY id")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<duckdb::Result<_>>()
            .unwrap();
        assert_eq!(rows, old_rows);
        assert_eq!(compression(&conn), ["ZSTD"]);
        // rows are stored in time order
        let stored: Vec<String> = conn
            .prepare("SELECT CAST(timestamp AS VARCHAR) FROM logs")
            .unwrap()
            .query_map([], |r| r.get(0))
            .unwrap()
            .collect::<duckdb::Result<_>>()
            .unwrap();
        assert!(stored.windows(2).all(|w| w[0] <= w[1]));
        // new rows continue after the highest id, even though the old sequence was behind
        conn.execute(
            "INSERT INTO logs (tenant, log_type, filename, timestamp) VALUES ('dev', 'trace', 'y', now())",
            [],
        )
        .unwrap();
        assert_eq!(conn.query_row("SELECT max(id) FROM logs", [], |r| r.get::<_, i64>(0)).unwrap(), 50001);
        drop(conn);
        // the kept file is the untouched old one
        assert_eq!(storage_version(&open_read_only(&backup), None).unwrap(), "v1.0.0+");
        assert!(!needs_upgrade(&path).unwrap());
    }

    #[test]
    fn an_upgraded_file_is_not_upgraded_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new.duckdb");
        {
            let config = Config::default().with("storage_compatibility_version", "v1.5.0").unwrap();
            let mut conn = Connection::open_with_flags(&path, config).unwrap();
            migrations::migrate(&mut conn, "dev").unwrap();
            conn.execute_batch(
                "INSERT INTO logs (tenant, log_type, filename, timestamp, message) \
                 SELECT 't', 'trace', 'f', TIMESTAMP '2026-01-01' + to_seconds(i), 'message ' || i FROM range(3000) r(i)",
            )
            .unwrap();
        }
        assert!(!needs_upgrade(&path).unwrap());
    }

    #[test]
    fn a_file_without_a_logs_table_is_not_upgraded() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("other.duckdb");
        Connection::open(&path).unwrap().execute_batch("CREATE TABLE t (n INTEGER); INSERT INTO t VALUES (1)").unwrap();
        let error = upgrade_file(&path, "1GB", 1, "").unwrap_err();
        assert_eq!(error.0, "the database has no logs table");
        assert!(!dir.path().join("other.duckdb.upgrade").exists());
        assert!(
            std::fs::read_dir(dir.path()).unwrap().all(|e| !e.unwrap().file_name().to_str().unwrap().contains(".bak-"))
        );
        assert_eq!(count(&open_read_only(&path), "t").unwrap(), 1, "the file is unchanged");
    }

    #[test]
    fn a_missing_file_cannot_be_upgraded() {
        let dir = tempfile::tempdir().unwrap();
        let error = upgrade_file(&dir.path().join("missing.duckdb"), "1GB", 1, "").unwrap_err();
        assert!(error.0.starts_with("copy failed: "), "{error}");
    }

    #[test]
    fn the_temp_directory_can_be_chosen() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("old.duckdb");
        make_old_format_db(&path, 50);
        let temp = dir.path().join("spill");
        upgrade_file(&path, "1GB", 1, &temp.display().to_string()).unwrap();
        assert_eq!(storage_version(&open_read_only(&path), None).unwrap(), "v1.5.0+");
    }

    #[test]
    fn a_backup_keeps_the_storage_version_and_all_rows() {
        for old in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("db.duckdb");
            if old {
                make_old_format_db(&path, 100);
            } else {
                let config = Config::default().with("storage_compatibility_version", "v1.5.0").unwrap();
                let mut conn = Connection::open_with_flags(&path, config).unwrap();
                migrations::migrate(&mut conn, "dev").unwrap();
                conn.execute("INSERT INTO settings VALUES ('k', 'v')", []).unwrap();
            }
            let conn = Connection::open(&path).unwrap();
            let target = dir.path().join("backup.duckdb");
            backup_to(&conn, &target).unwrap();
            assert!(!dir.path().join("backup.duckdb.partial").exists());
            let copy = open_read_only(&target);
            assert_eq!(storage_version(&copy, None).unwrap(), if old { "v1.0.0+" } else { "v1.5.0+" });
            assert_eq!(table_counts(&copy, None), table_counts(&conn, None));
            // the live database is still attached and usable afterwards
            conn.execute("INSERT INTO settings VALUES ('after', 'x')", []).unwrap();
        }
    }

    #[test]
    fn a_failed_backup_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("CREATE TABLE t (n INTEGER)").unwrap();
        // into a directory that does not exist
        let error = backup_to(&conn, &dir.path().join("missing/backup.duckdb"));
        assert!(error.is_err());
        assert!(!dir.path().join("backup.duckdb.partial").exists());
        // and the connection still works
        conn.execute("INSERT INTO t VALUES (1)", []).unwrap();
    }
}
