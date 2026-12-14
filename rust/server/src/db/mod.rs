//! The DuckDB database: one serialized writer thread and a bounded pool of read connections, both off the async
//! runtime, with timeouts and a clean shutdown (ADR 1, `backend/app/repositories/database.py`).
//!
//! Writes go through the single main connection on a thread of their own; DuckDB allows one writer at a time.
//! Reads use connections cloned from it (MVCC snapshots), so browsing stays responsive while a large import
//! writes in the background.

mod migrations;
mod storage;

pub use migrations::{MigrateError, Migration};
pub use storage::{StorageUpgradeError, backup_to, needs_upgrade, storage_version, supports_zstd, upgrade_file};

use crate::config::Settings;
use duckdb::{Config, Connection, InterruptHandle};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};

/// Number of read connections.
pub const READ_POOL_SIZE: usize = 4;
/// On shutdown a running write (an import batch) gets this long to finish before it is interrupted. That is safe:
/// rows and file offset are committed together, so an interrupted batch is simply imported again.
pub const SHUTDOWN_WRITE_WAIT: Duration = Duration::from_secs(5);

const TARGET_STORAGE_VERSION: &str = "v1.5.0";

#[derive(Debug, thiserror::Error)]
pub enum DbError {
    /// The database could not serve the request in time (HTTP 503).
    #[error("{0}")]
    Busy(String),
    /// The database has been shut down.
    #[error("the database is closed")]
    Closed,
    #[error(transparent)]
    Duckdb(#[from] duckdb::Error),
}

impl DbError {
    /// A short name for the readiness probe: `database not ready (<kind>)`.
    pub fn kind(&self) -> &'static str {
        match self {
            DbError::Busy(_) => "Busy",
            DbError::Closed => "Closed",
            DbError::Duckdb(_) => "DuckDB",
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error("cannot open the database: {0}")]
    Duckdb(#[from] duckdb::Error),
    #[error(transparent)]
    Migrate(#[from] MigrateError),
}

/// The engine settings: DuckDB defaults to 80 % of the RAM it can see (inside Docker that is the whole VM, not the
/// container limit) and to one thread per CPU. Keep it inside an explicit budget instead.
fn duckdb_config(settings: &Settings) -> duckdb::Result<Config> {
    let mut config = Config::default()
        .with("memory_limit", &settings.duckdb_memory_limit)?
        .with("threads", settings.duckdb_threads.to_string())?
        .with("checkpoint_threshold", &settings.duckdb_checkpoint_threshold)?
        // Applies to newly created files only; existing files keep their version.
        .with("storage_compatibility_version", TARGET_STORAGE_VERSION)?;
    if !settings.duckdb_temp_dir.is_empty() {
        config = config.with("temp_directory", &settings.duckdb_temp_dir)?;
    }
    Ok(config)
}

type WriteJob = Box<dyn FnOnce(&mut Connection) + Send>;

struct ReadConn {
    conn: Connection,
    interrupt: Arc<InterruptHandle>,
}

struct Shared {
    writer: Mutex<Option<mpsc::Sender<WriteJob>>>,
    writer_thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    write_lock: Arc<tokio::sync::Mutex<()>>,
    write_interrupt: Arc<InterruptHandle>,
    readers: Mutex<Vec<ReadConn>>,
    read_interrupts: Vec<Arc<InterruptHandle>>,
    permits: Arc<Semaphore>,
    closed: AtomicBool,
    write_lock_timeout: Duration,
    pool_acquire_timeout: Duration,
    query_timeout: Duration,
    query_timeout_s: f64,
    write_lock_timeout_s: f64,
}

impl std::fmt::Debug for Shared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Database").field("closed", &self.closed.load(Ordering::Relaxed)).finish_non_exhaustive()
    }
}

/// A handle to the database; clones share it.
#[derive(Debug, Clone)]
pub struct Database {
    shared: Arc<Shared>,
}

/// Formats seconds the way Python's `:g` does: `30` and `2.5`.
fn seconds(s: f64) -> String {
    if s.fract() == 0.0 { format!("{s:.0}") } else { s.to_string() }
}

/// Stops the query of a read connection when the caller goes away before the answer arrives.
struct InterruptOnDrop {
    handle: Arc<InterruptHandle>,
    armed: bool,
}

impl Drop for InterruptOnDrop {
    fn drop(&mut self) {
        if self.armed {
            self.handle.interrupt();
        }
    }
}

impl Database {
    /// Connects with the configured memory budget and applies pending schema migrations. Blocking; call it from
    /// `spawn_blocking` in async code.
    pub fn open(path: &Path, settings: &Settings) -> Result<Database, OpenError> {
        let conn = Connection::open_with_flags(path, duckdb_config(settings)?)?;
        let (memory_limit, threads): (String, String) = conn.query_row(
            "SELECT CAST(current_setting('memory_limit') AS VARCHAR), CAST(current_setting('threads') AS VARCHAR)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        let version: String = conn.query_row("SELECT version()", [], |row| row.get(0))?;
        tracing::info!(target: "cpi.db", "duckdb {version}: memory_limit={memory_limit}, threads={threads}");
        let mut conn = conn;
        migrations::migrate(&mut conn, &settings.app_version)?;
        Ok(Self::from_connection(conn, settings)?)
    }

    fn from_connection(conn: Connection, settings: &Settings) -> duckdb::Result<Database> {
        let mut readers = Vec::with_capacity(READ_POOL_SIZE);
        for _ in 0..READ_POOL_SIZE {
            let cursor = conn.try_clone()?;
            readers.push(ReadConn { interrupt: cursor.interrupt_handle(), conn: cursor });
        }
        let read_interrupts = readers.iter().map(|r| Arc::clone(&r.interrupt)).collect();
        let write_interrupt = conn.interrupt_handle();

        let (tx, rx) = mpsc::channel::<WriteJob>();
        let thread = std::thread::Builder::new().name("duckdb-write".into()).spawn(move || {
            let mut conn = conn;
            while let Ok(job) = rx.recv() {
                job(&mut conn);
            }
            // The channel is closed: the connection is dropped here, after the readers.
        });
        let thread = thread.map_err(|e| duckdb::Error::ToSqlConversionFailure(Box::new(e)))?;

        Ok(Database {
            shared: Arc::new(Shared {
                writer: Mutex::new(Some(tx)),
                writer_thread: Mutex::new(Some(thread)),
                write_lock: Arc::new(tokio::sync::Mutex::new(())),
                write_interrupt,
                readers: Mutex::new(readers),
                read_interrupts,
                permits: Arc::new(Semaphore::new(READ_POOL_SIZE)),
                closed: AtomicBool::new(false),
                write_lock_timeout: Duration::from_secs_f64(settings.write_lock_timeout_s),
                pool_acquire_timeout: Duration::from_secs_f64(settings.pool_acquire_timeout_s),
                query_timeout: Duration::from_secs_f64(settings.query_timeout_s),
                query_timeout_s: settings.query_timeout_s,
                write_lock_timeout_s: settings.write_lock_timeout_s,
            }),
        })
    }

    pub fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::Relaxed)
    }

    /// Write path: runs `f` on the writer thread, serialized with all other writes. A long write never blocks other
    /// requests from being scheduled. The write lock is released only when the call has finished, even if the
    /// caller gave up earlier, so a new write never starts against a connection that is still busy.
    pub async fn write<T, F>(&self, f: F) -> Result<T, DbError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> duckdb::Result<T> + Send + 'static,
    {
        if self.is_closed() {
            return Err(DbError::Closed);
        }
        let shared = &self.shared;
        // How long a write waits for the single writer before giving up (HTTP 503).
        let guard = tokio::time::timeout(shared.write_lock_timeout, Arc::clone(&shared.write_lock).lock_owned())
            .await
            .map_err(|_| {
                tracing::warn!(target: "cpi.db", "gave up waiting {}s for the write lock", seconds(shared.write_lock_timeout_s));
                DbError::Busy("database busy: another write is still running".into())
            })?;
        self.submit(guard, f).await
    }

    async fn submit<T, F>(&self, guard: tokio::sync::OwnedMutexGuard<()>, f: F) -> Result<T, DbError>
    where
        T: Send + 'static,
        F: FnOnce(&mut Connection) -> duckdb::Result<T> + Send + 'static,
    {
        let (answer, response) = oneshot::channel();
        let job: WriteJob = Box::new(move |conn| {
            let result = f(conn);
            drop(guard);
            let _ = answer.send(result);
        });
        {
            let writer = self.shared.writer.lock().map_err(|_| DbError::Closed)?;
            writer.as_ref().ok_or(DbError::Closed)?.send(job).map_err(|_| DbError::Closed)?;
        }
        response.await.map_err(|_| DbError::Closed)?.map_err(DbError::from)
    }

    /// Read path: borrows a connection from the pool and runs `f` on a blocking thread. Runs concurrently with
    /// writes and other reads (at most `READ_POOL_SIZE`).
    ///
    /// Backpressure and timeouts, so slow or abandoned queries cannot lock up the API for minutes: waiting for a
    /// free connection is bounded (`POOL_ACQUIRE_TIMEOUT_S`, then 503); a query that runs longer than
    /// `QUERY_TIMEOUT_S`, or whose caller went away, is interrupted. The connection goes back to the pool only
    /// when its query has actually finished.
    pub async fn read<T, F>(&self, f: F) -> Result<T, DbError>
    where
        T: Send + 'static,
        F: FnOnce(&Connection) -> duckdb::Result<T> + Send + 'static,
    {
        if self.is_closed() {
            return Err(DbError::Closed);
        }
        let shared = Arc::clone(&self.shared);
        let permit = tokio::time::timeout(shared.pool_acquire_timeout, Arc::clone(&shared.permits).acquire_owned())
            .await
            .map_err(|_| DbError::Busy("database busy: no free read connection".into()))?
            .map_err(|_| DbError::Closed)?;
        let reader = shared.readers.lock().map_err(|_| DbError::Closed)?.pop().ok_or(DbError::Closed)?;
        let mut guard = InterruptOnDrop { handle: Arc::clone(&reader.interrupt), armed: true };
        let started = Instant::now();
        let pool = Arc::clone(&shared);
        let task = tokio::task::spawn_blocking(move || {
            let result = f(&reader.conn);
            give_back(&pool, reader, permit);
            result
        });
        match tokio::time::timeout(shared.query_timeout, task).await {
            Ok(joined) => {
                guard.armed = false;
                joined.map_err(|_| DbError::Closed)?.map_err(DbError::from)
            }
            Err(_) => {
                // The guard interrupts the query as it goes out of scope.
                tracing::warn!(target: "cpi.db", "query interrupted after {:.1}s (timeout)", started.elapsed().as_secs_f64());
                Err(DbError::Busy(format!(
                    "query took longer than {}s and was cancelled",
                    seconds(shared.query_timeout_s)
                )))
            }
        }
    }

    /// Shuts down cleanly: lets the running write finish (interrupts it after `write_wait`), stops running reads,
    /// runs CHECKPOINT so the write-ahead log is folded into the database file, and closes. The handle is unusable
    /// afterwards.
    pub async fn close(&self, write_wait: Duration) {
        if self.shared.closed.swap(true, Ordering::SeqCst) {
            return;
        }
        let started = Instant::now();
        let shared = &self.shared;
        let guard = match tokio::time::timeout(write_wait, Arc::clone(&shared.write_lock).lock_owned()).await {
            Ok(guard) => guard,
            Err(_) => {
                tracing::warn!(target: "cpi.db", "shutdown: interrupting the running write after {:.0}s", write_wait.as_secs_f64());
                shared.write_interrupt.interrupt();
                Arc::clone(&shared.write_lock).lock_owned().await
            }
        };
        if shared.permits.available_permits() < READ_POOL_SIZE {
            for handle in &shared.read_interrupts {
                handle.interrupt();
            }
        }
        // All read connections are back in the pool when every permit can be taken.
        let _all =
            Arc::clone(&shared.permits).acquire_many_owned(u32::try_from(READ_POOL_SIZE).unwrap_or(u32::MAX)).await;

        let checkpoint = self.submit(guard, |conn| {
            if let Err(e) = conn.execute_batch("CHECKPOINT") {
                tracing::warn!(target: "cpi.db", "shutdown: checkpoint failed ({e}); the write-ahead log is replayed on the next start");
            }
            Ok(())
        });
        let _ = checkpoint.await;
        // Readers first, then the writer's connection (it goes when the channel closes).
        if let Ok(mut readers) = shared.readers.lock() {
            readers.clear();
        }
        let sender = shared.writer.lock().ok().and_then(|mut w| w.take());
        drop(sender);
        let thread = shared.writer_thread.lock().ok().and_then(|mut t| t.take());
        if let Some(thread) = thread {
            let _ = tokio::task::spawn_blocking(move || thread.join()).await;
        }
        tracing::info!(target: "cpi.db", "database checkpointed and closed in {:.1}s", started.elapsed().as_secs_f64());
    }
}

fn give_back(shared: &Shared, reader: ReadConn, permit: OwnedSemaphorePermit) {
    if let Ok(mut readers) = shared.readers.lock() {
        readers.push(reader);
    }
    drop(permit);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::settings_for_tests;

    fn open(dir: &Path, extra: &[(&str, &str)]) -> Database {
        let settings = settings_for_tests(extra);
        Database::open(&dir.join("cpi.duckdb"), &settings).unwrap()
    }

    fn count_sql(sql: &'static str) -> impl FnOnce(&Connection) -> duckdb::Result<i64> + Send + 'static {
        move |conn| conn.query_row(sql, [], |row| row.get(0))
    }

    /// A query that runs for minutes unless it is interrupted.
    const FOREVER: &str = "SELECT sum(a.range * b.range) FROM range(1000000) a, range(1000000) b";

    #[tokio::test]
    async fn a_new_database_has_the_current_schema_and_storage_format() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path(), &[("APP_VERSION", "9.9.9")]);
        let versions: Vec<i32> = db
            .read(|c| {
                c.prepare("SELECT version FROM schema_version ORDER BY version")?.query_map([], |r| r.get(0))?.collect()
            })
            .await
            .unwrap();
        assert_eq!(versions, [1, 2, 3, 4, 5]);
        let (storage, app): (String, String) = db
            .read(|c| {
                Ok((
                    storage_version(c, None)?,
                    c.query_row("SELECT app_version FROM schema_version WHERE version = 1", [], |r| r.get(0))?,
                ))
            })
            .await
            .unwrap();
        assert_eq!((storage.as_str(), app.as_str()), ("v1.5.0+", "9.9.9"));
        db.close(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn what_is_written_can_be_read_and_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path(), &[]);
        db.write(|c| c.execute("INSERT INTO settings VALUES ('k', 'v')", [])).await.unwrap();
        let value: String =
            db.read(|c| c.query_row("SELECT value FROM settings WHERE key = 'k'", [], |r| r.get(0))).await.unwrap();
        assert_eq!(value, "v");
        db.close(Duration::from_secs(1)).await;
        assert!(!dir.path().join("cpi.duckdb.wal").exists(), "the write-ahead log was not merged into the file");
        let db = open(dir.path(), &[]);
        assert_eq!(db.read(count_sql("SELECT count(*) FROM settings")).await.unwrap(), 1);
        db.close(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn writes_run_one_after_the_other() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path(), &[]);
        db.write(|c| c.execute_batch("CREATE TABLE t (n INTEGER)")).await.unwrap();
        let writes = (0..20).map(|_| {
            let db = db.clone();
            tokio::spawn(async move {
                db.write(move |c| {
                    let before: i64 = c.query_row("SELECT count(*) FROM t", [], |r| r.get(0))?;
                    std::thread::sleep(Duration::from_millis(2));
                    c.execute("INSERT INTO t VALUES (?)", [before])?;
                    Ok(before)
                })
                .await
            })
        });
        let mut seen = Vec::new();
        for w in writes.collect::<Vec<_>>() {
            seen.push(w.await.unwrap().unwrap());
        }
        seen.sort_unstable();
        assert_eq!(seen, (0..20).collect::<Vec<_>>(), "every write saw the result of the one before");
        db.close(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn reads_continue_while_a_write_is_running() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path(), &[]);
        let (started, running) = oneshot::channel();
        let writer = {
            let db = db.clone();
            tokio::spawn(async move {
                db.write(move |_| {
                    let _ = started.send(());
                    std::thread::sleep(Duration::from_millis(700));
                    Ok(())
                })
                .await
            })
        };
        running.await.unwrap();
        let t0 = Instant::now();
        assert_eq!(db.read(count_sql("SELECT count(*) FROM tenants")).await.unwrap(), 0);
        assert!(t0.elapsed() < Duration::from_millis(500), "the read waited for the write");
        writer.await.unwrap().unwrap();
        db.close(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn a_write_that_waits_too_long_for_the_writer_gives_up() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path(), &[("WRITE_LOCK_TIMEOUT_S", "0.2")]);
        let (started, running) = oneshot::channel();
        let slow = {
            let db = db.clone();
            tokio::spawn(async move {
                db.write(move |_| {
                    let _ = started.send(());
                    std::thread::sleep(Duration::from_millis(800));
                    Ok(())
                })
                .await
            })
        };
        running.await.unwrap();
        let busy = db.write(|_| Ok(())).await.unwrap_err();
        assert!(matches!(&busy, DbError::Busy(m) if m == "database busy: another write is still running"), "{busy:?}");
        assert_eq!(busy.kind(), "Busy");
        slow.await.unwrap().unwrap();
        db.write(|_| Ok(())).await.unwrap(); // the lock was released
        db.close(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn a_read_that_finds_no_free_connection_gives_up() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path(), &[("POOL_ACQUIRE_TIMEOUT_S", "0.2")]);
        let (ready_tx, mut ready_rx) = tokio::sync::mpsc::unbounded_channel();
        let slow: Vec<_> = (0..READ_POOL_SIZE)
            .map(|_| {
                let (db, ready) = (db.clone(), ready_tx.clone());
                tokio::spawn(async move {
                    db.read(move |_| {
                        let _ = ready.send(());
                        std::thread::sleep(Duration::from_millis(800));
                        Ok(())
                    })
                    .await
                })
            })
            .collect();
        for _ in 0..READ_POOL_SIZE {
            ready_rx.recv().await.unwrap();
        }
        let busy = db.read(|_| Ok(())).await.unwrap_err();
        assert!(matches!(&busy, DbError::Busy(m) if m == "database busy: no free read connection"), "{busy:?}");
        for task in slow {
            task.await.unwrap().unwrap();
        }
        db.read(|_| Ok(())).await.unwrap(); // the connections are back
        db.close(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn a_query_over_the_time_limit_is_interrupted_and_the_connection_is_reusable() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path(), &[("QUERY_TIMEOUT_S", "0.3")]);
        let t0 = Instant::now();
        let busy = db.read(count_sql(FOREVER)).await.unwrap_err();
        assert!(matches!(&busy, DbError::Busy(m) if m == "query took longer than 0.3s and was cancelled"), "{busy:?}");
        assert!(t0.elapsed() < Duration::from_secs(5), "{:?}", t0.elapsed());
        // all connections work again, including the one that was interrupted
        for _ in 0..(READ_POOL_SIZE * 2) {
            assert_eq!(db.read(count_sql("SELECT 1")).await.unwrap(), 1);
        }
        db.close(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn the_limit_is_shown_like_python_shows_it() {
        assert_eq!(seconds(30.0), "30");
        assert_eq!(seconds(2.5), "2.5");
    }

    #[tokio::test]
    async fn a_read_whose_caller_goes_away_is_interrupted() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path(), &[("POOL_ACQUIRE_TIMEOUT_S", "3")]);
        let tasks: Vec<_> = (0..READ_POOL_SIZE)
            .map(|_| {
                let db = db.clone();
                tokio::spawn(async move { db.read(count_sql(FOREVER)).await })
            })
            .collect();
        tokio::time::sleep(Duration::from_millis(200)).await;
        for task in &tasks {
            task.abort();
        }
        // without the interrupt these would wait for the 3 s limit and fail
        let t0 = Instant::now();
        for _ in 0..READ_POOL_SIZE {
            assert_eq!(db.read(count_sql("SELECT 1")).await.unwrap(), 1);
        }
        assert!(t0.elapsed() < Duration::from_secs(3), "{:?}", t0.elapsed());
        db.close(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn a_database_error_is_passed_on() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path(), &[]);
        let error = db.read(count_sql("SELECT * FROM nothing")).await.unwrap_err();
        assert!(matches!(error, DbError::Duckdb(_)), "{error:?}");
        assert_eq!(error.kind(), "DuckDB");
        let error = db.write(|c| c.execute_batch("NOT SQL")).await.unwrap_err();
        assert_eq!(error.kind(), "DuckDB");
        db.close(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn after_close_nothing_runs_and_closing_again_is_fine() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path(), &[]);
        assert!(!db.is_closed());
        db.close(Duration::from_secs(1)).await;
        db.close(Duration::from_secs(1)).await;
        assert!(db.is_closed());
        assert!(matches!(db.read(|_| Ok(())).await, Err(DbError::Closed)));
        assert!(matches!(db.write(|_| Ok(())).await, Err(DbError::Closed)));
        assert_eq!(DbError::Closed.kind(), "Closed");
        assert_eq!(DbError::Closed.to_string(), "the database is closed");
    }

    #[tokio::test]
    async fn closing_interrupts_a_write_that_does_not_finish() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path(), &[]);
        let (started, running) = oneshot::channel();
        let long = {
            let db = db.clone();
            tokio::spawn(async move {
                db.write(move |c| {
                    let _ = started.send(());
                    c.query_row(FOREVER, [], |r| r.get::<_, i64>(0))
                })
                .await
            })
        };
        running.await.unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        let t0 = Instant::now();
        db.close(Duration::from_millis(200)).await;
        assert!(t0.elapsed() < Duration::from_secs(10), "{:?}", t0.elapsed());
        assert!(long.await.unwrap().is_err(), "the long write was interrupted");
        assert!(!dir.path().join("cpi.duckdb.wal").exists());
    }

    #[tokio::test]
    async fn closing_stops_running_reads() {
        let dir = tempfile::tempdir().unwrap();
        let db = open(dir.path(), &[]);
        let read = {
            let db = db.clone();
            tokio::spawn(async move { db.read(count_sql(FOREVER)).await })
        };
        tokio::time::sleep(Duration::from_millis(200)).await;
        let t0 = Instant::now();
        db.close(Duration::from_secs(1)).await;
        assert!(t0.elapsed() < Duration::from_secs(10), "{:?}", t0.elapsed());
        assert!(read.await.unwrap().is_err());
    }

    #[tokio::test]
    async fn the_engine_runs_inside_the_configured_budget() {
        let dir = tempfile::tempdir().unwrap();
        let temp = dir.path().join("spill");
        let temp_arg = temp.display().to_string();
        let db = open(
            dir.path(),
            &[("DUCKDB_MEMORY_LIMIT", "300MB"), ("DUCKDB_THREADS", "2"), ("DUCKDB_TEMP_DIR", &temp_arg)],
        );
        let (limit, threads, tmp): (String, i64, String) = db
            .read(|c| {
                c.query_row(
                    "SELECT CAST(current_setting('memory_limit') AS VARCHAR), CAST(current_setting('threads') AS BIGINT), \
                     CAST(current_setting('temp_directory') AS VARCHAR)",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
            })
            .await
            .unwrap();
        assert!(limit.contains("286") || limit.contains("300"), "{limit}"); // 300 MB, shown in MiB
        assert_eq!(threads, 2);
        assert_eq!(tmp, temp_arg);
        db.close(Duration::from_secs(1)).await;
    }

    #[test]
    fn an_unknown_engine_setting_value_is_an_error_at_open() {
        let dir = tempfile::tempdir().unwrap();
        let settings = settings_for_tests(&[("DUCKDB_MEMORY_LIMIT", "lots")]);
        let error = Database::open(&dir.path().join("x.duckdb"), &settings).unwrap_err();
        assert!(matches!(error, OpenError::Duckdb(_)), "{error:?}");
        assert!(error.to_string().starts_with("cannot open the database"));
    }

    #[test]
    fn a_file_that_is_not_a_database_is_an_error_at_open() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("x.duckdb");
        std::fs::write(&path, "this is not a database file, but long enough to be looked at by the engine").unwrap();
        assert!(Database::open(&path, &settings_for_tests(&[])).is_err());
    }

    #[test]
    fn a_database_from_a_newer_app_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new.duckdb");
        {
            let db = Connection::open(&path).unwrap();
            db.execute_batch(
                "CREATE TABLE schema_version (version INTEGER PRIMARY KEY, name TEXT NOT NULL, \
                 applied_at TIMESTAMP NOT NULL DEFAULT current_timestamp, app_version TEXT);
                 INSERT INTO schema_version (version, name) VALUES (99, 'from_the_future');",
            )
            .unwrap();
        }
        let error = Database::open(&path, &settings_for_tests(&[])).unwrap_err();
        assert!(matches!(error, OpenError::Migrate(MigrateError::SchemaTooNew { current: 99, head: 5 })), "{error:?}");
        assert!(error.to_string().contains("written by a newer app version"), "{error}");
    }

    /// A file as an earlier release left it: the current storage format, the migrations up to `upto` applied and
    /// recorded with that release's version, a few rows with non-ASCII texts, fractions of a second and a NULL.
    fn earlier_release_file(path: &Path, upto: usize) {
        let config = Config::default().with("storage_compatibility_version", TARGET_STORAGE_VERSION).unwrap();
        let mut conn = Connection::open_with_flags(path, config).unwrap();
        migrations::migrate_with(&mut conn, "1.4.2", &migrations::ALL[..upto]).unwrap();
        conn.execute_batch(
            "INSERT INTO settings VALUES ('written_by', 'earlier release');
             INSERT INTO logs (tenant, log_type, filename, timestamp, level, message, raw_line) VALUES
                ('dev', 'trace', 'a.log', '2026-01-15 10:00:00.123', 'INFO', 'grüße ✓ from before', 'raw one'),
                ('dev', 'trace', 'a.log', '2026-01-15 10:00:01', 'ERROR', 'second', NULL);
             CHECKPOINT",
        )
        .unwrap();
    }

    fn log_rows(c: &Connection) -> duckdb::Result<Vec<(String, Option<String>, String)>> {
        c.prepare("SELECT message, raw_line, CAST(timestamp AS VARCHAR) FROM logs ORDER BY id")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
            .collect()
    }

    fn applied_by(c: &Connection) -> duckdb::Result<Vec<(i32, String)>> {
        c.prepare("SELECT version, app_version FROM schema_version ORDER BY version")?
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect()
    }

    #[tokio::test]
    async fn a_file_of_an_earlier_release_opens_in_place_with_nothing_to_migrate() {
        let dir = tempfile::tempdir().unwrap();
        earlier_release_file(&dir.path().join("cpi.duckdb"), migrations::ALL.len());
        let db = open(dir.path(), &[("APP_VERSION", "9.9.9")]);
        let applied = db.read(applied_by).await.unwrap();
        assert_eq!(applied, (1..=5).map(|v| (v, "1.4.2".to_owned())).collect::<Vec<_>>(), "nothing ran again");
        let expected = [
            ("grüße ✓ from before".to_owned(), Some("raw one".to_owned()), "2026-01-15 10:00:00.123".to_owned()),
            ("second".to_owned(), None, "2026-01-15 10:00:01".to_owned()),
        ];
        assert_eq!(db.read(log_rows).await.unwrap(), expected);
        // new rows continue after the old ids, and everything survives a restart
        db.write(|c| {
            c.execute(
                "INSERT INTO logs (tenant, log_type, filename, timestamp) VALUES ('dev', 'trace', 'b', now())",
                [],
            )
        })
        .await
        .unwrap();
        db.close(Duration::from_secs(1)).await;
        let db = open(dir.path(), &[("APP_VERSION", "9.9.9")]);
        assert_eq!(db.read(count_sql("SELECT count(DISTINCT id) FROM logs")).await.unwrap(), 3);
        let written_by: String = db
            .read(|c| c.query_row("SELECT value FROM settings WHERE key = 'written_by'", [], |r| r.get(0)))
            .await
            .unwrap();
        assert_eq!(written_by, "earlier release");
        db.close(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn a_file_at_an_older_schema_version_is_migrated_on_open_and_keeps_its_rows() {
        for upto in 1..migrations::ALL.len() {
            let dir = tempfile::tempdir().unwrap();
            earlier_release_file(&dir.path().join("cpi.duckdb"), upto);
            let db = open(dir.path(), &[("APP_VERSION", "9.9.9")]);
            let applied = db.read(applied_by).await.unwrap();
            let expected: Vec<(i32, String)> = migrations::ALL
                .iter()
                .enumerate()
                .map(|(i, m)| (m.version, if i < upto { "1.4.2" } else { "9.9.9" }.to_owned()))
                .collect();
            assert_eq!(applied, expected, "stopped after {upto}");
            let rows = db.read(log_rows).await.unwrap();
            assert_eq!(rows.len(), 2, "stopped after {upto}");
            assert_eq!(rows[0].0, "grüße ✓ from before");
            assert_eq!(rows[0].2, "2026-01-15 10:00:00.123");
            assert!(db.read(|c| storage::texts_compressed(c, "logs")).await.unwrap(), "stopped after {upto}");
            db.close(Duration::from_secs(1)).await;
        }
    }
}
