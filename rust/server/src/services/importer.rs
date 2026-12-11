//! Import of a downloaded log file: parse it and insert the rows past the stored offset
//! (`backend/app/services/importer.py`).

use crate::db::{Database, DbError};
use crate::parsing::{Batch, iter_log_batches};
use crate::repo::{file_imports, logs};
use crate::services::stats::StatsCache;
use duckdb::Connection;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

/// Rows per parsed and inserted batch. Batching keeps peak memory bounded for very large files.
pub const INSERT_BATCH_SIZE: usize = 20000;

#[derive(Debug, thiserror::Error)]
pub enum ImportError {
    #[error("{0}")]
    Db(#[from] DbError),
    /// The file could not be read to its end (missing, or a truncated archive).
    #[error("{0}")]
    Read(#[from] io::Error),
}

/// A downloaded log file and where it belongs.
#[derive(Debug, Clone)]
pub struct LogFile {
    pub tenant: String,
    pub log_type: String,
    /// The name the file has at CPI (and in `file_imports`), which can differ from the local path.
    pub filename: String,
    pub path: PathBuf,
}

pub async fn import_log_file(
    db: &Database,
    stats: &Arc<StatsCache>,
    file: LogFile,
    already: i64,
    size: i64,
) -> Result<i64, ImportError> {
    import_in_batches(db, stats, file, already, size, INSERT_BATCH_SIZE).await
}

/// Parses `file` and imports every row past the first `already` rows. Returns the number of newly inserted rows.
///
/// Parsing and inserting both run batch by batch in the single database writer thread: the event loop never runs
/// CPU-bound parsing, and memory is bounded by one batch instead of the whole file.
///
/// Duplicate protection: there is no UNIQUE constraint on `logs` (ADR 0002). Protection across fetch runs comes
/// entirely from `file_imports.lines`: only rows past the last imported row of a file are inserted. Legitimate
/// repeated log lines (heartbeats with identical timestamp, level, logger and message) are distinct entries and are
/// imported as such.
///
/// Each batch is inserted in one transaction together with the updated `file_imports.lines`, so the offset always
/// matches what is committed: if the import stops midway, the next fetch continues where it stopped instead of
/// duplicating rows. `file_imports.size` (which lets the next fetch skip an unchanged file) is only written once
/// the whole file was parsed, also when it has no parsable rows. Unparsable lines can only precede the first row;
/// they are stored when a file is read from its start and replace those stored before for the same file.
async fn import_in_batches(
    db: &Database,
    stats: &Arc<StatsCache>,
    file: LogFile,
    already: i64,
    size: i64,
    batch_size: usize,
) -> Result<i64, ImportError> {
    let stats = Arc::clone(stats);
    let outcome = db.write(move |conn| run(conn, &stats, &file, already, size, batch_size)).await?;
    Ok(outcome?)
}

/// The import inside the writer. The outer result is the database's, the inner one the file's: rows imported before
/// a read error stay committed.
fn run(
    conn: &mut Connection,
    stats: &StatsCache,
    file: &LogFile,
    already: i64,
    size: i64,
    batch_size: usize,
) -> duckdb::Result<io::Result<i64>> {
    let LogFile { tenant, log_type, filename, path } = file;
    let batches = match iter_log_batches(path, batch_size) {
        Ok(batches) => batches,
        Err(error) => return Ok(Err(error)),
    };
    let (mut total, mut inserted) = (0_i64, 0_i64);
    for batch in batches {
        let Batch { rows, unparsed } = match batch {
            Ok(batch) => batch,
            Err(error) => return Ok(Err(error)),
        };
        let skip = usize::try_from((already - total).max(0)).unwrap_or(usize::MAX).min(rows.len());
        let new = &rows[skip..];
        total += i64::try_from(rows.len()).unwrap_or(i64::MAX);
        let keep_unparsed = !unparsed.is_empty() && already == 0;
        if new.is_empty() && !keep_unparsed {
            continue;
        }
        let tx = conn.transaction()?;
        if !new.is_empty() {
            logs::insert_rows(&tx, tenant, log_type, filename, new)?;
            file_imports::save_lines(&tx, tenant, log_type, filename, total)?;
        }
        if keep_unparsed {
            logs::replace_unparsed(&tx, tenant, log_type, filename, &unparsed)?;
        }
        tx.commit()?;
        inserted += i64::try_from(new.len()).unwrap_or(i64::MAX);
        stats.invalidate();
    }
    file_imports::save_complete(conn, tenant, log_type, filename, total.max(already), size)?;
    Ok(Ok(inserted))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::repo::file_imports;
    use crate::test_support::{Env, frontend};
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write;

    fn log_line(ts: &str, message: &str) -> String {
        format!(
            "{ts}#+0000#INFO#com.example.Logger#anonymous#Camel (Demo_Flow) thread 1 - timer://Demo_Flow#com.example.category#na#na#na#na#{message}#-#192.0.2.10#1"
        )
    }

    fn numbered(n: usize) -> Vec<String> {
        (0..n).map(|i| log_line(&format!("2026-01-15 08:{:02}:00", i % 60), &format!("msg {i}"))).collect()
    }

    fn write(env: &Env, name: &str, lines: &[String]) -> LogFile {
        let path = env.dir.path().join(name);
        std::fs::write(&path, format!("{}\n", lines.join("\n"))).unwrap();
        file(path, name, "trace")
    }

    fn file(path: PathBuf, name: &str, log_type: &str) -> LogFile {
        LogFile { tenant: "t1".into(), log_type: log_type.into(), filename: name.into(), path }
    }

    struct Setup {
        env: Env,
        state: crate::AppState,
    }

    async fn setup() -> Setup {
        let env = frontend();
        let state = env.state(&[]).await;
        Setup { env, state }
    }

    impl Setup {
        async fn import(&self, file: &LogFile, already: i64, size: i64) -> Result<i64, ImportError> {
            import_log_file(&self.state.db, &self.state.stats, file.clone(), already, size).await
        }

        async fn count(&self, sql: &'static str) -> i64 {
            self.state.db.read(move |c| c.query_row(sql, [], |r| r.get(0))).await.unwrap()
        }

        async fn imported(&self, name: &str, log_type: &str) -> (i64, i64) {
            let (name, log_type) = (name.to_owned(), log_type.to_owned());
            self.state.db.write(move |c| file_imports::get(c, "t1", &log_type, &name)).await.unwrap()
        }
    }

    #[tokio::test]
    async fn a_new_file_imports_all_rows_and_records_lines_and_size() {
        let s = setup().await;
        let f = write(&s.env, "a.log", &numbered(5));
        assert_eq!(s.import(&f, 0, 1234).await.unwrap(), 5);
        assert_eq!(s.count("SELECT count(*) FROM logs").await, 5);
        assert_eq!(s.imported("a.log", "trace").await, (5, 1234));
    }

    #[tokio::test]
    async fn rows_are_stored_with_their_fields_and_the_file_context() {
        let s = setup().await;
        let f = write(&s.env, "a.log", &numbered(1));
        s.import(&f, 0, 10).await.unwrap();
        let row: Vec<String> = s
            .state
            .db
            .read(|c| {
                c.query_row(
                    "SELECT tenant, log_type, filename, CAST(timestamp AS VARCHAR), level, logger, iflow, message, ip, node, raw_line FROM logs",
                    [],
                    |r| (0..11).map(|i| r.get::<_, String>(i)).collect(),
                )
            })
            .await
            .unwrap();
        assert_eq!(
            row,
            [
                "t1",
                "trace",
                "a.log",
                "2026-01-15 08:00:00",
                "INFO",
                "com.example.Logger",
                "Demo_Flow",
                "msg 0",
                "192.0.2.10",
                "1"
            ]
            .map(String::from)
            .into_iter()
            .chain([log_line("2026-01-15 08:00:00", "msg 0")])
            .collect::<Vec<_>>()
        );
    }

    #[tokio::test]
    async fn a_grown_file_imports_only_the_new_rows() {
        let s = setup().await;
        let f = write(&s.env, "a.log", &numbered(3));
        s.import(&f, 0, 100).await.unwrap();
        write(&s.env, "a.log", &numbered(7));
        let (already, _) = s.imported("a.log", "trace").await;
        assert_eq!(s.import(&f, already, 200).await.unwrap(), 4);
        let messages: Vec<String> = s
            .state
            .db
            .read(|c| {
                let mut q = c.prepare("SELECT message FROM logs ORDER BY timestamp")?;
                q.query_map([], |r| r.get(0))?.collect()
            })
            .await
            .unwrap();
        assert_eq!(messages, (0..7).map(|i| format!("msg {i}")).collect::<Vec<_>>());
        // The offset is the number of rows of the file, not of this run.
        assert_eq!(s.imported("a.log", "trace").await, (7, 200));
    }

    #[tokio::test]
    async fn reimporting_an_unchanged_file_inserts_nothing() {
        let s = setup().await;
        let f = write(&s.env, "a.log", &numbered(3));
        s.import(&f, 0, 100).await.unwrap();
        assert_eq!(s.import(&f, 3, 100).await.unwrap(), 0);
        assert_eq!(s.count("SELECT count(*) FROM logs").await, 3);
    }

    #[tokio::test]
    async fn repeated_identical_lines_are_all_kept() {
        let s = setup().await;
        let line = log_line("2026-01-15 08:00:00", "heartbeat");
        let f = write(&s.env, "a.log", &[line.clone(), line.clone(), line]);
        assert_eq!(s.import(&f, 0, 0).await.unwrap(), 3);
    }

    #[tokio::test]
    async fn the_offset_is_committed_per_batch() {
        let s = setup().await;
        let f = write(&s.env, "a.log", &numbered(5));
        assert_eq!(import_in_batches(&s.state.db, &s.state.stats, f, 0, 50, 2).await.unwrap(), 5);
        assert_eq!(s.imported("a.log", "trace").await, (5, 50));
        assert_eq!(s.count("SELECT count(*) FROM logs").await, 5);
    }

    #[tokio::test]
    async fn an_offset_inside_a_batch_skips_exactly_the_rows_before_it() {
        let s = setup().await;
        let f = write(&s.env, "a.log", &numbered(7));
        assert_eq!(import_in_batches(&s.state.db, &s.state.stats, f, 3, 0, 2).await.unwrap(), 4);
        let first: String =
            s.state.db.read(|c| c.query_row("SELECT min(message) FROM logs", [], |r| r.get(0))).await.unwrap();
        assert_eq!(first, "msg 3");
    }

    #[tokio::test]
    async fn a_truncated_gzip_fails_and_keeps_the_file_retryable() {
        let s = setup().await;
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(format!("{}\n", numbered(3000).join("\n")).as_bytes()).unwrap();
        let data = encoder.finish().unwrap();
        let path = s.env.dir.path().join("a.log");
        std::fs::write(&path, &data[..data.len() / 2]).unwrap();
        let outcome = s.import(&file(path, "a.log", "trace"), 0, 999).await;
        assert!(matches!(outcome, Err(ImportError::Read(e)) if e.kind() == io::ErrorKind::UnexpectedEof));
        // The size stays 0, so the next fetch downloads and imports the file again.
        assert_eq!(s.imported("a.log", "trace").await.1, 0);
    }

    #[tokio::test]
    async fn a_missing_file_fails() {
        let s = setup().await;
        let outcome = s.import(&file(s.env.dir.path().join("none.log"), "none.log", "trace"), 0, 1).await;
        assert!(matches!(outcome, Err(ImportError::Read(e)) if e.kind() == io::ErrorKind::NotFound));
    }

    #[tokio::test]
    async fn unparsed_lines_are_stored_on_the_first_import_only() {
        let s = setup().await;
        let f = write(&s.env, "a.log", &[vec!["garbage".to_owned()], numbered(2)].concat());
        s.import(&f, 0, 0).await.unwrap();
        write(&s.env, "a.log", &[vec!["garbage".to_owned()], numbered(4)].concat());
        s.import(&f, 2, 0).await.unwrap();
        let rows: Vec<(String, String, String, i64, String)> = s
            .state
            .db
            .read(|c| {
                let mut q = c.prepare("SELECT tenant, log_type, filename, line_no, raw_text FROM unparsed_lines")?;
                q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)))?.collect()
            })
            .await
            .unwrap();
        assert_eq!(rows, [("t1".into(), "trace".into(), "a.log".into(), 1, "garbage".into())]);
    }

    #[tokio::test]
    async fn unparsed_lines_of_a_file_without_rows_are_not_duplicated() {
        let s = setup().await;
        let f = write(&s.env, "a.log", &["garbage 1".to_owned(), "garbage 2".to_owned()]);
        for _ in 0..2 {
            let (already, _) = s.imported("a.log", "trace").await;
            s.import(&f, already, 77).await.unwrap();
        }
        assert_eq!(s.count("SELECT count(*) FROM unparsed_lines").await, 2);
        // Read to the end: the size is recorded, so the next fetch skips the file.
        assert_eq!(s.imported("a.log", "trace").await, (0, 77));
    }

    #[tokio::test]
    async fn the_same_file_name_for_two_log_types_is_imported_for_both() {
        let s = setup().await;
        let f = write(&s.env, "a.log", &numbered(3));
        for log_type in ["trace", "http"] {
            let f = LogFile { log_type: log_type.into(), ..f.clone() };
            let (already, _) = s.imported("a.log", log_type).await;
            s.import(&f, already, 0).await.unwrap();
        }
        assert_eq!(s.count("SELECT count(*) FROM logs WHERE log_type = 'http'").await, 3);
        assert_eq!(s.count("SELECT count(*) FROM logs WHERE log_type = 'trace'").await, 3);
        assert_eq!(s.imported("a.log", "http").await, (3, 0));
    }

    #[tokio::test]
    async fn a_timestamp_the_database_cannot_read_fails_the_import_and_rolls_the_batch_back() {
        let s = setup().await;
        let f = write(&s.env, "a.log", &[log_line("2026-13-45 99:00:00", "bad")]);
        assert!(matches!(s.import(&f, 0, 5).await, Err(ImportError::Db(_))));
        assert_eq!(s.count("SELECT count(*) FROM logs").await, 0);
        assert_eq!(s.imported("a.log", "trace").await, (0, 0));
    }

    #[tokio::test]
    async fn imports_invalidate_the_stats_cache() {
        let s = setup().await;
        let total = |s: &Setup| {
            let (db, stats) = (s.state.db.clone(), Arc::clone(&s.state.stats));
            async move {
                stats.get(&db, None, std::time::Duration::from_secs(3600)).await.unwrap()["total"].as_i64().unwrap()
            }
        };
        assert_eq!(total(&s).await, 0);
        let f = write(&s.env, "a.log", &numbered(2));
        s.import(&f, 0, 0).await.unwrap();
        assert_eq!(total(&s).await, 2);
    }
}
