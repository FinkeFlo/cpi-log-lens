//! The fetch job: download log files from CPI and import them, one job at a time, with progress events for
//! subscribers (`backend/app/services/fetch.py`).
//!
//! At most one job runs at a time, whoever starts it (UI, API, scheduler). Every run is recorded in `fetch_runs`.

pub mod job;
mod run;
#[cfg(test)]
mod tests;

use crate::config::Settings;
use crate::cpi::CpiAccess;
use crate::cpi::client::ClientOptions;
use crate::db::{Database, DbError};
use crate::moment;
use crate::repo::fetch_runs;
use crate::schemas::DefaultFetchConfig;
use crate::services::stats::StatsCache;
use futures_util::future::BoxFuture;
use futures_util::stream::{self, BoxStream, StreamExt};
use job::{FINAL_EVENTS, Job, PartStatus, Status};
use serde_json::{Value, json};
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;
use tokio::task::{AbortHandle, JoinHandle};
use uuid::Uuid;

/// What a job fetches: tenant ids (or `all`), log types and how many hours back (0 = every file the API lists).
pub type FetchParams = DefaultFetchConfig;

/// How often the progress of a running job is written to its history entry.
pub const PROGRESS_SAVE_INTERVAL: Duration = Duration::from_secs(10);

/// What a running job works with.
#[derive(Debug)]
pub struct RunContext {
    pub db: Database,
    pub settings: Arc<Settings>,
    pub stats: Arc<StatsCache>,
    pub cpi: Arc<CpiAccess>,
    pub client_options: ClientOptions,
}

/// The function that does the fetching; the tests replace it.
pub type Runner = Arc<dyn Fn(Arc<RunContext>, Arc<Job>, FetchParams) -> BoxFuture<'static, ()> + Send + Sync>;

#[derive(Debug, thiserror::Error)]
pub enum StartError {
    /// Only one fetch job runs at a time; this is the one that does.
    #[error("a fetch is already running")]
    AlreadyRunning(Arc<Job>),
    #[error(transparent)]
    Db(#[from] DbError),
}

struct Config {
    client_options: ClientOptions,
    save_interval: Duration,
    runner: Runner,
}

/// Owns the fetch job.
pub struct FetchService {
    db: Database,
    settings: Arc<Settings>,
    stats: Arc<StatsCache>,
    cpi: Arc<CpiAccess>,
    config: Mutex<Config>,
    /// Two starts in the same moment cannot both pass the check.
    start_lock: tokio::sync::Mutex<()>,
    /// The latest job, running or ended: what the status and the stream show.
    current: Mutex<Option<Arc<Job>>>,
    /// Stops the task of the running job (shutdown).
    abort: Mutex<Option<AbortHandle>>,
}

impl fmt::Debug for FetchService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FetchService").field("running", &self.is_running()).finish_non_exhaustive()
    }
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl FetchService {
    pub fn new(db: Database, settings: Arc<Settings>, stats: Arc<StatsCache>, cpi: Arc<CpiAccess>) -> Self {
        let runner: Runner = Arc::new(|ctx, job, params| Box::pin(run::run_fetch(ctx, job, params)));
        Self {
            db,
            settings,
            stats,
            cpi,
            config: Mutex::new(Config {
                client_options: ClientOptions::default(),
                save_interval: PROGRESS_SAVE_INTERVAL,
                runner,
            }),
            start_lock: tokio::sync::Mutex::new(()),
            current: Mutex::new(None),
            abort: Mutex::new(None),
        }
    }

    /// Timeouts and retries of the clients the next jobs use (the tests do not wait for the backoff).
    pub fn set_client_options(&self, options: ClientOptions) {
        locked(&self.config).client_options = options;
    }

    /// How often the next jobs save their progress.
    pub fn set_save_interval(&self, interval: Duration) {
        locked(&self.config).save_interval = interval;
    }

    /// Replaces what the next jobs run (for the tests that need a job that goes wrong).
    pub fn set_runner(&self, runner: Runner) {
        locked(&self.config).runner = runner;
    }

    /// The latest job, running or ended.
    pub fn job(&self) -> Option<Arc<Job>> {
        locked(&self.current).clone()
    }

    pub fn is_running(&self) -> bool {
        self.job().is_some_and(|job| job.is_running())
    }

    /// The status of the latest job for the readiness probe: `idle` before the first one.
    pub fn status_name(&self) -> &'static str {
        self.job().map_or("idle", |job| job.status().as_str())
    }

    /// Starts a job in the background. `AlreadyRunning` when one runs.
    pub async fn start(&self, params: FetchParams, trigger: &str) -> Result<Arc<Job>, StartError> {
        let _one_at_a_time = self.start_lock.lock().await;
        if let Some(running) = self.job().filter(|job| job.is_running()) {
            return Err(StartError::AlreadyRunning(running));
        }
        let job = Arc::new(Job::new(Uuid::new_v4().to_string(), trigger));
        let (id, trigger, text) = (job.id.clone(), job.trigger.clone(), params.to_json());
        self.db.write(move |conn| fetch_runs::insert(conn, &id, &trigger, &text, moment::now())).await?;
        let (options, save_interval, runner) = {
            let config = locked(&self.config);
            (config.client_options.clone(), config.save_interval, Arc::clone(&config.runner))
        };
        let ctx = Arc::new(RunContext {
            db: self.db.clone(),
            settings: Arc::clone(&self.settings),
            stats: Arc::clone(&self.stats),
            cpi: Arc::clone(&self.cpi),
            client_options: options,
        });
        let run = tokio::spawn(runner(Arc::clone(&ctx), Arc::clone(&job), params));
        *locked(&self.abort) = Some(run.abort_handle());
        *locked(&self.current) = Some(Arc::clone(&job));
        tokio::spawn(supervise(ctx, Arc::clone(&job), run, save_interval));
        Ok(job)
    }

    /// Asks the running job to stop at the next file boundary (the files in flight are finished, so the database stays
    /// consistent). `None` when no job runs.
    pub fn request_cancel(&self) -> Option<Arc<Job>> {
        self.job().filter(|job| job.request_cancel())
    }

    /// Stops a running job (the app shuts down): its run is recorded as interrupted and its streams end.
    pub async fn shutdown(&self) {
        let Some(job) = self.job().filter(|job| job.is_running()) else { return };
        tracing::info!(target: "cpi", "shutdown: cancelling fetch job {}", &job.id[..8]);
        job.force_cancel();
        if let Some(run) = locked(&self.abort).take() {
            run.abort();
        }
        job.wait_ended().await;
    }

    /// The events of the latest job: a snapshot, then live events until it ends. `idle` when there was no job.
    pub fn events(&self) -> BoxStream<'static, Value> {
        let Some(job) = self.job() else { return stream::once(async { json!({"type": "idle"}) }).boxed() };
        // Subscribed before the snapshot is taken: what happens meanwhile waits in the queue.
        let (mut snapshot, live) = job.attach();
        if let Value::Object(fields) = &mut snapshot {
            fields.insert("type".into(), Value::from("snapshot"));
        }
        let first = stream::once(async { snapshot });
        let Some(events) = live else { return first.boxed() };
        let live = stream::unfold((job, events, false), |(job, mut events, ended)| async move {
            if ended {
                return None;
            }
            loop {
                match events.recv().await {
                    Ok(event) => {
                        let last = event.get("type").and_then(Value::as_str).is_some_and(|t| FINAL_EVENTS.contains(&t));
                        return Some((event, (job, events, last)));
                    }
                    // A subscriber that does not read loses its oldest events and goes on.
                    Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => return None,
                }
            }
        });
        first.chain(live).boxed()
    }
}

/// Watches the task of a job: saves its progress while it runs and records its end whatever happens to it.
async fn supervise(ctx: Arc<RunContext>, job: Arc<Job>, run: JoinHandle<()>, save_interval: Duration) {
    let saver = tokio::spawn(save_progress(ctx.db.clone(), Arc::clone(&job), save_interval));
    let outcome = run.await;
    saver.abort();
    let _ = saver.await;
    if !job.recorded() {
        match outcome {
            // Cut off by the shutdown.
            Err(e) if e.is_cancelled() => interrupt(&ctx.db, &job).await,
            Err(_) => fail(&ctx.db, &job, "The fetch job stopped unexpectedly.").await,
            Ok(()) => fail(&ctx.db, &job, "The fetch job ended without a result.").await,
        }
    }
    job.mark_ended();
}

async fn save_progress(db: Database, job: Arc<Job>, every: Duration) {
    loop {
        tokio::time::sleep(every).await;
        save(&db, &job, None).await;
    }
}

/// Writes the counters of a job (and, with `end`, how it ended) to its run. A failure is logged, not raised: the job
/// goes on.
async fn save(db: &Database, job: &Job, end: Option<&str>) {
    let (id, counters, end) = (job.id.clone(), job.counters(), end.map(str::to_owned));
    let saved = db
        .write(move |conn| {
            let end = end.as_deref().map(|status| (status, moment::now()));
            fetch_runs::update(conn, &id, &counters, end)
        })
        .await;
    if let Err(e) = saved {
        tracing::error!(target: "cpi", "fetch job {}: could not save the run history: {e}", &job.id[..8]);
    }
}

/// The end of a job: counts the final event, records the run, and only then shows the status and sends the event, so
/// whoever sees that the job ended also finds it in the run history.
async fn end_job(db: &Database, job: &Job, status: Status, event: Value, status_msg: &str, error: &str) {
    job.begin_finish(&event, error);
    save(db, job, Some(status.as_str())).await;
    job.mark_recorded();
    job.finish(status, status_msg, event);
}

/// A job that failed for a reason of its own (the database, the file system, a bug): no part may stay running.
async fn fail(db: &Database, job: &Job, message: &str) {
    job.end_parts(PartStatus::Failed, message);
    end_job(db, job, Status::Error, job.error_event(message), "", message).await;
}

/// A job cut off by the shutdown: recorded as interrupted, shown as cancelled.
async fn interrupt(db: &Database, job: &Job) {
    job.end_parts(PartStatus::Cancelled, "");
    let event = job.final_event("cancelled");
    job.begin_finish(&event, "");
    save(db, job, Some("interrupted")).await;
    job.mark_recorded();
    job.finish(Status::Cancelled, "Cancelled (shutdown)", event);
}
