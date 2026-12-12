//! Recurring fetch schedules and the automatic retention (`backend/app/services/scheduler.py`, which used APScheduler).
//!
//! The schedules stay in the `fetch_schedules` table. Every enabled one is an entry of the in-memory [`Timetable`],
//! rebuilt after every change. One task wakes up when something is due, starts the fetches through the
//! [`FetchService`] (so they share its lock with manual starts: a due schedule that finds a fetch running tries again
//! shortly after, it is not lost) and runs the retention. `last_run_at` is set only when a run succeeded.
//!
//! Time comes from a [`Clock`] and the length of a "minute" and of the naps from [`Timing`], so the tests drive the
//! service with a clock they set and without waiting.

#[cfg(test)]
mod tests;
pub mod timetable;

use crate::config::Settings;
use crate::db::{Database, DbError};
use crate::moment::{self, Stamp};
use crate::repo::logs;
use crate::repo::schedules::{self, Schedule};
use crate::services::fetch::job::{Job, Status};
use crate::services::fetch::{FetchParams, FetchService, StartError};
use crate::services::stats::StatsCache;
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use time::Duration as Span;
use timetable::{Timetable, Wanted};
use tokio::sync::Notify;
use tokio::task::JoinHandle;

/// What time it is for the scheduler.
#[derive(Clone)]
pub struct Clock(Arc<dyn Fn() -> Stamp + Send + Sync>);

impl fmt::Debug for Clock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Clock")
    }
}

impl Clock {
    pub fn new(now: impl Fn() -> Stamp + Send + Sync + 'static) -> Self {
        Self(Arc::new(now))
    }

    /// The real time (UTC).
    pub fn system() -> Self {
        Self::new(moment::now)
    }

    pub fn now(&self) -> Stamp {
        (self.0)()
    }
}

/// How long things take. The tests make them short.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// A "minute" of the interval of a schedule and of the retries.
    pub minute: Span,
    /// The longest sleep of the task: a clock that jumps (a laptop that slept) is noticed within this time.
    pub nap: Span,
}

impl Default for Timing {
    fn default() -> Self {
        Self { minute: Span::MINUTE, nap: Span::seconds(30) }
    }
}

/// A due schedule that finds a fetch running tries again after this many minutes.
pub const BUSY_RETRY_MINUTES: i32 = 1;
/// Retention that finds a fetch running tries again after this many minutes.
pub const RETENTION_RETRY_MINUTES: i32 = 5;

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub struct ScheduleService {
    db: Database,
    settings: Arc<Settings>,
    stats: Arc<StatsCache>,
    fetch: Arc<FetchService>,
    clock: Clock,
    timing: Mutex<Timing>,
    table: Mutex<Timetable>,
    /// Tells the task that the timetable changed.
    /// Shared with the task, which must not keep the service alive while it sleeps.
    wake: Arc<Notify>,
    /// One reload at a time: an older reading of the schedules must not overwrite a newer one.
    reloading: tokio::sync::Mutex<()>,
    driver: Mutex<Option<JoinHandle<()>>>,
    /// What the task started: the retention and the notes of successful runs.
    background: Mutex<Vec<JoinHandle<()>>>,
}

impl fmt::Debug for ScheduleService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScheduleService").finish_non_exhaustive()
    }
}

impl ScheduleService {
    pub fn new(
        db: Database,
        settings: Arc<Settings>,
        stats: Arc<StatsCache>,
        fetch: Arc<FetchService>,
        clock: Clock,
    ) -> Self {
        Self {
            db,
            settings,
            stats,
            fetch,
            clock,
            timing: Mutex::new(Timing::default()),
            table: Mutex::new(Timetable::default()),
            wake: Arc::new(Notify::new()),
            reloading: tokio::sync::Mutex::new(()),
            driver: Mutex::new(None),
            background: Mutex::new(Vec::new()),
        }
    }

    pub fn set_timing(&self, timing: Timing) {
        *locked(&self.timing) = timing;
    }

    /// Loads the schedules, turns the retention on and starts the task that runs them.
    pub async fn start(self: &Arc<Self>) -> Result<(), DbError> {
        self.prepare().await?;
        if let Some(old) = locked(&self.driver).replace(tokio::spawn(drive(Arc::downgrade(self)))) {
            old.abort();
        }
        Ok(())
    }

    /// Whether the task that runs the schedules is there.
    pub fn is_running(&self) -> bool {
        locked(&self.driver).is_some()
    }

    /// Loads the schedules and turns the retention on, without starting the task.
    async fn prepare(&self) -> Result<(), DbError> {
        self.reload().await?;
        if self.settings.retention_days > 0 {
            let every = Span::seconds_f64(self.settings.retention_check_hours * 3600.0);
            locked(&self.table).set_retention(Some(every), self.clock.now());
        }
        Ok(())
    }

    /// Stops the task and what it started: nothing starts a fetch afterwards.
    pub fn shutdown(&self) {
        if let Some(driver) = locked(&self.driver).take() {
            driver.abort();
        }
        for task in locked(&self.background).drain(..) {
            task.abort();
        }
    }

    /// When each enabled schedule runs next, by schedule id.
    pub fn next_runs(&self) -> HashMap<String, Stamp> {
        locked(&self.table).next_runs()
    }

    /// Rebuilds the timetable from the database (after any change of the schedules).
    pub async fn reload(&self) -> Result<(), DbError> {
        let _one_at_a_time = self.reloading.lock().await;
        let all = self.db.read(schedules::list).await?;
        let minute = locked(&self.timing).minute;
        let wanted: Vec<Wanted> = all
            .iter()
            .filter(|schedule| schedule.definition.enabled)
            .map(|schedule| Wanted {
                id: schedule.id.clone(),
                every: minute * i32::try_from(schedule.definition.interval_minutes).unwrap_or(i32::MAX),
                last_run: last_run_of(schedule),
            })
            .collect();
        locked(&self.table).reload(&wanted, self.clock.now());
        self.wake.notify_one();
        Ok(())
    }

    /// Starts the fetch of a schedule right away, also when it is disabled; `None` if there is no such schedule.
    /// The timing of its next runs stays as it is; a success counts as its last run.
    pub async fn run_now(&self, id: &str) -> Result<Option<Arc<Job>>, StartError> {
        let id = id.to_owned();
        let Some(schedule) = self.db.read(move |conn| schedules::get(conn, &id)).await? else { return Ok(None) };
        self.start_fetch(&schedule).await.map(Some)
    }

    /// Does what is due at the clock's time: starts the schedules and the retention that are due.
    async fn tick(self: &Arc<Self>) {
        let now = self.clock.now();
        let (due, retention) = {
            let mut table = locked(&self.table);
            (table.take_due_schedules(now), table.take_retention_due(now))
        };
        for id in due {
            self.run_schedule(&id).await;
        }
        if retention {
            let this = Arc::clone(self);
            self.track(tokio::spawn(async move { this.retain().await }));
        }
    }

    /// A schedule is due: its fetch starts, or tries again after a minute if one runs.
    async fn run_schedule(&self, id: &str) {
        let owned = id.to_owned();
        let schedule = match self.db.read(move |conn| schedules::get(conn, &owned)).await {
            Ok(Some(schedule)) if schedule.definition.enabled => schedule,
            Ok(_) => {
                // Changed or removed since the timetable was made.
                if let Err(e) = self.reload().await {
                    tracing::error!(target: "cpi", "schedules: could not be loaded: {e}");
                }
                return;
            }
            Err(e) => {
                tracing::error!(target: "cpi", "schedule {id}: could not start: {e}");
                return;
            }
        };
        match self.start_fetch(&schedule).await {
            Ok(_) => {}
            Err(StartError::AlreadyRunning(_)) => {
                let again = self.clock.now() + locked(&self.timing).minute * BUSY_RETRY_MINUTES;
                locked(&self.table).retry_schedule(id, again);
            }
            Err(e) => tracing::error!(target: "cpi", "schedule {id}: could not start: {e}"),
        }
    }

    /// Starts the fetch of a schedule and notes its success when it ends.
    async fn start_fetch(&self, schedule: &Schedule) -> Result<Arc<Job>, StartError> {
        let d = &schedule.definition;
        let params = FetchParams { tenants: d.tenants.clone(), log_types: d.log_types.clone(), hours: d.hours };
        let job = self.fetch.start(params, &format!("schedule:{}", schedule.id)).await?;
        tracing::info!(target: "cpi", "{}", start_message(schedule));
        let ended = record_success(self.db.clone(), self.clock.clone(), schedule.id.clone(), Arc::clone(&job));
        self.track(tokio::spawn(ended));
        Ok(job)
    }

    /// Deletes the entries older than `RETENTION_DAYS`. DuckDB has one writer, so this waits for a running fetch (it
    /// would only slow the import down) and tries again a few minutes later instead of skipping a whole interval. A
    /// failure is logged: the next interval tries again.
    async fn retain(&self) {
        if self.fetch.is_running() {
            let again = self.clock.now() + locked(&self.timing).minute * RETENTION_RETRY_MINUTES;
            locked(&self.table).retry_retention(again);
            self.wake.notify_one();
            return;
        }
        let days = i64::from(self.settings.retention_days);
        match logs::cleanup_old_logs(&self.db, days, None, self.clock.now()).await {
            Ok(result) => {
                self.stats.invalidate();
                let deleted = result["deleted"].as_i64().unwrap_or(0);
                if deleted > 0 {
                    let remaining = result["remaining"].as_i64().unwrap_or(0);
                    tracing::info!(
                        target: "cpi",
                        "retention: deleted {deleted} log entries older than {days} days ({remaining} remaining)."
                    );
                }
            }
            Err(e) => tracing::error!(target: "cpi", "retention: cleanup failed: {e}"),
        }
    }

    /// Keeps a task to stop it with the service.
    fn track(&self, task: JoinHandle<()>) {
        let mut background = locked(&self.background);
        background.retain(|task| !task.is_finished());
        background.push(task);
    }

    /// How long the task sleeps before it looks again: until the next time something is due, at most a nap.
    fn wait(&self) -> std::time::Duration {
        let nap = locked(&self.timing).nap;
        let due = locked(&self.table).next_due();
        let wait = due.map_or(nap, |next| (next - self.clock.now()).clamp(Span::ZERO, nap));
        std::time::Duration::try_from(wait).unwrap_or(std::time::Duration::ZERO)
    }

    /// Waits for what `tick` started in the background (the tests).
    #[cfg(test)]
    async fn settle(&self) {
        let tasks: Vec<_> = locked(&self.background).drain(..).collect();
        for task in tasks {
            let _ = task.await;
        }
    }
}

impl Drop for ScheduleService {
    fn drop(&mut self) {
        self.wake.notify_one();
    }
}

/// The task that does what is due, sleeps until something is, and does it again until the service is gone.
async fn drive(service: Weak<ScheduleService>) {
    loop {
        let Some(this) = service.upgrade() else { return };
        this.tick().await;
        let wait = this.wait();
        // Not held while it sleeps: the service can go (and wakes the task when it does).
        let wake = Arc::clone(&this.wake);
        drop(this);
        tokio::select! {
            () = tokio::time::sleep(wait) => {}
            () = wake.notified() => {}
        }
    }
}

/// The log line of a schedule that was started.
fn start_message(schedule: &Schedule) -> String {
    let d = &schedule.definition;
    format!("schedule: started '{}' (tenants={:?}, log_types={:?}, hours={})", d.name, d.tenants, d.log_types, d.hours)
}

/// When the last successful run of a schedule ended. A text that is no time counts as none: the schedule runs.
fn last_run_of(schedule: &Schedule) -> Option<Stamp> {
    let text = schedule.last_run_at.as_deref()?;
    let read = moment::from_stored(text);
    if read.is_none() {
        tracing::warn!(target: "cpi", "schedule {}: last_run_at '{text}' is not a time; running it", schedule.id);
    }
    read
}

/// Waits for a job to end and, if it succeeded, makes that the schedule's last run.
async fn record_success(db: Database, clock: Clock, schedule_id: String, job: Arc<Job>) {
    job.wait_ended().await;
    if job.status() != Status::Done {
        let short: String = job.id.chars().take(8).collect();
        let status = job.status().as_str();
        tracing::info!(target: "cpi", "schedule {schedule_id}: run {short} ended {status}; last_run_at unchanged");
        return;
    }
    let (id, at) = (schedule_id.clone(), clock.now());
    if let Err(e) = db.write(move |conn| schedules::touch_last_run(conn, &id, at)).await {
        tracing::error!(target: "cpi", "schedule {schedule_id}: could not record the run: {e}");
    }
}
