//! The scheduler against a database and a fake CPI server, with a clock the tests set: what is due, what a due
//! schedule starts, the retries, the retention and the task that drives it all.

use super::*;
use crate::AppState;
use crate::cpi::client::ClientOptions;
use crate::cpi::fake::{FakeCpi, FakeFile};
use crate::moment::{self, to_datetime};
use crate::repo::schedules::Definition;
use crate::repo::{fetch_runs, schedules, tenants};
use crate::services::fetch::FetchParams;
use crate::test_support::{Env, frontend, owned, seed_logs};
use serde_json::Value;
use std::time::{Duration, Instant};
use time::Duration as Span;

/// A clock that stands still until a test moves it.
#[derive(Clone)]
struct Manual(Arc<Mutex<Stamp>>);

impl Manual {
    fn at(text: &str) -> Self {
        Self(Arc::new(Mutex::new(to_datetime(text, false).unwrap())))
    }

    fn clock(&self) -> Clock {
        let time = Arc::clone(&self.0);
        Clock::new(move || *locked(&time))
    }

    fn advance(&self, span: Span) {
        *locked(&self.0) += span;
    }

    fn now(&self) -> Stamp {
        *locked(&self.0)
    }
}

fn at(text: &str) -> Stamp {
    to_datetime(text, false).unwrap()
}

const START: &str = "2026-01-15 12:00:00";

struct Setup {
    state: AppState,
    fake: FakeCpi,
    time: Manual,
    service: Arc<ScheduleService>,
    _env: Env,
}

fn trace_file(count: usize) -> FakeFile {
    let lines: Vec<String> = (0..count)
        .map(|n| {
            format!(
                "2026-03-02 14:{n:02}:00#+0000#INFO#com.example.Logger#anonymous#Camel (Demo_Flow) thread 1 - timer://Demo_Flow#com.example.category#na#na#na#na#message {n}#-#192.0.2.10#1"
            )
        })
        .collect();
    FakeFile::lines(&lines)
}

async fn setup(extra: &[(&str, &str)]) -> Setup {
    let env = frontend();
    let state = env.state(extra).await;
    state.fetch.set_client_options(ClientOptions { retry_backoff: Duration::ZERO, ..ClientOptions::default() });
    let fake = FakeCpi::start().await.unwrap();
    fake.add("trace_a.log", trace_file(3));
    let time = Manual::at(START);
    let service = Arc::new(service(&state, time.clock()));
    Setup { state, fake, time, service, _env: env }
}

fn service(state: &AppState, clock: Clock) -> ScheduleService {
    ScheduleService::new(
        state.db.clone(),
        Arc::clone(&state.settings),
        Arc::clone(&state.stats),
        Arc::clone(&state.fetch),
        clock,
    )
}

fn definition(interval_minutes: i64, enabled: bool) -> Definition {
    Definition {
        name: "nightly".into(),
        tenants: vec!["mock".into()],
        log_types: vec!["trace".into()],
        hours: 0,
        interval_minutes,
        enabled,
    }
}

impl Setup {
    /// The tenant `mock`, which the fake server serves.
    async fn tenant(&self) {
        let details = tenants::Details {
            name: "Mock".into(),
            api_url: self.fake.url().into(),
            oauth_url: self.fake.oauth_url(),
            client_id: "c".into(),
            client_secret: "s".into(),
        };
        self.state.db.write(move |conn| tenants::upsert(conn, "mock", &details)).await.unwrap();
    }

    async fn add(&self, id: &str, definition: Definition, last_run: Option<&str>) {
        let (id, last_run) = (id.to_owned(), last_run.map(at));
        self.state
            .db
            .write(move |conn| {
                schedules::create(conn, &id, &definition)?;
                if let Some(at) = last_run {
                    schedules::touch_last_run(conn, &id, at)?;
                }
                Ok(())
            })
            .await
            .unwrap();
    }

    async fn stored(&self, id: &str) -> schedules::Schedule {
        let id = id.to_owned();
        self.state.db.read(move |conn| schedules::get(conn, &id)).await.unwrap().unwrap()
    }

    /// The runs the schedules started, newest first.
    async fn runs(&self) -> Vec<Value> {
        let all = self.state.db.read(|conn| fetch_runs::list(conn, 100)).await.unwrap();
        all.into_iter().filter(|run| run["trigger"].as_str().is_some_and(|t| t.starts_with("schedule:"))).collect()
    }

    /// One tick, and the end of the job it started and of what was recorded about it.
    async fn tick(&self) {
        self.service.tick().await;
        if let Some(job) = self.state.fetch.job() {
            job.wait_ended().await;
        }
        self.service.settle().await;
    }

    async fn logs(&self) -> i64 {
        self.state.db.read(|c| c.query_row("SELECT count(*) FROM logs", [], |r| r.get(0))).await.unwrap()
    }

    /// A manual fetch that takes a minute: the fetch lock is taken until `release`.
    async fn hold_the_fetch(&self) {
        self.fake.set_download_delay(Duration::from_secs(60));
        let params = FetchParams { tenants: vec!["mock".into()], log_types: vec!["trace".into()], hours: 0 };
        self.state.fetch.start(params, "manual").await.unwrap();
        assert!(self.state.fetch.is_running());
    }

    async fn release(&self) {
        self.state.fetch.shutdown().await;
        self.fake.set_download_delay(Duration::ZERO);
        assert!(!self.state.fetch.is_running());
    }

    fn next(&self, id: &str) -> Option<Stamp> {
        self.service.next_runs().get(id).copied()
    }
}

async fn until(what: &str, mut condition: impl AsyncFnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !condition().await {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn minutes(count: i64) -> Span {
    Span::minutes(count)
}

// ── what a due schedule does ──

#[tokio::test]
async fn a_schedule_that_never_ran_starts_at_once_and_a_success_is_its_last_run() {
    let s = setup(&[]).await;
    s.tenant().await;
    s.add("s1", definition(15, true), None).await;
    s.service.reload().await.unwrap();
    assert_eq!(s.next("s1"), Some(s.time.now()));

    s.tick().await;
    let runs = s.runs().await;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0]["trigger"], "schedule:s1");
    assert_eq!(runs[0]["params"], serde_json::json!({"tenants": ["mock"], "log_types": ["trace"], "hours": 0}));
    assert_eq!((runs[0]["status"].as_str(), runs[0]["rows_imported"].as_i64()), (Some("done"), Some(3)));
    assert_eq!(s.stored("s1").await.last_run_at.as_deref(), Some("2026-01-15 12:00:00+00"));
    assert_eq!(s.next("s1"), Some(at("2026-01-15 12:15:00")), "one interval on, not right away again");
}

#[tokio::test]
async fn a_schedule_waits_for_its_interval_and_then_runs_again() {
    let s = setup(&[]).await;
    s.tenant().await;
    s.add("s1", definition(15, true), Some("2026-01-15 11:55:00")).await; // due at 12:10
    s.service.reload().await.unwrap();
    s.time.advance(minutes(9));
    s.tick().await;
    assert!(s.runs().await.is_empty(), "12:09: not yet");
    s.time.advance(minutes(1));
    s.tick().await;
    assert_eq!(s.runs().await.len(), 1, "12:10");
    s.tick().await;
    assert_eq!(s.runs().await.len(), 1, "not twice in the same moment");
    s.time.advance(minutes(15));
    s.tick().await;
    assert_eq!(s.runs().await.len(), 2, "12:25");
    assert_eq!(s.next("s1"), Some(at("2026-01-15 12:40:00")));
}

#[tokio::test]
async fn a_failed_run_does_not_count_as_a_last_run() {
    let s = setup(&[]).await; // no tenant: every run fails
    s.add("s1", Definition { tenants: vec!["all".into()], ..definition(15, true) }, None).await;
    s.service.reload().await.unwrap();
    s.tick().await;
    let runs = s.runs().await;
    assert_eq!(
        (runs[0]["status"].as_str(), runs[0]["error"].as_str()),
        (Some("error"), Some("No tenants configured."))
    );
    assert_eq!(s.stored("s1").await.last_run_at, None);
    assert_eq!(s.next("s1"), Some(at("2026-01-15 12:15:00")), "it is not made up before the next interval");
}

#[tokio::test]
async fn a_disabled_schedule_never_runs_and_has_no_next_run() {
    let s = setup(&[]).await;
    s.tenant().await;
    s.add("off", definition(5, false), None).await;
    s.service.reload().await.unwrap();
    assert_eq!(s.next("off"), None);
    s.time.advance(minutes(60));
    s.tick().await;
    assert!(s.runs().await.is_empty());
}

#[tokio::test]
async fn several_due_schedules_run_one_after_another() {
    let s = setup(&[]).await;
    s.tenant().await;
    for id in ["s1", "s2", "s3"] {
        s.add(id, definition(15, true), None).await;
    }
    s.service.reload().await.unwrap();
    s.tick().await;
    // Only one fetch runs at a time: the first started, the others try again after a minute.
    assert_eq!(s.runs().await.len(), 1);
    s.time.advance(minutes(1));
    s.tick().await;
    s.time.advance(minutes(1));
    s.tick().await;
    let mut triggers: Vec<_> = s.runs().await.iter().map(|r| r["trigger"].as_str().unwrap().to_owned()).collect();
    triggers.sort();
    assert_eq!(triggers, ["schedule:s1", "schedule:s2", "schedule:s3"]);
    for id in ["s1", "s2", "s3"] {
        assert!(s.stored(id).await.last_run_at.is_some(), "{id}");
    }
}

// ── a due schedule that finds a fetch running ──

#[tokio::test]
async fn a_due_schedule_that_finds_a_fetch_running_tries_again_after_a_minute() {
    let s = setup(&[]).await;
    s.tenant().await;
    s.hold_the_fetch().await;
    s.add("s1", definition(15, true), None).await;
    s.service.reload().await.unwrap();

    s.service.tick().await;
    assert!(s.runs().await.is_empty());
    assert_eq!(s.next("s1"), Some(at("2026-01-15 12:01:00")), "not lost, and not after the whole interval");
    s.time.advance(Span::seconds(59));
    s.service.tick().await;
    assert_eq!(s.next("s1"), Some(at("2026-01-15 12:01:00")), "12:00:59: waits");

    s.time.advance(Span::seconds(1));
    s.service.tick().await;
    assert_eq!(s.next("s1"), Some(at("2026-01-15 12:02:00")), "the fetch still runs: a minute later again");

    s.release().await;
    s.time.advance(minutes(1));
    s.tick().await;
    let runs = s.runs().await;
    assert_eq!((runs.len(), runs[0]["status"].as_str()), (1, Some("done")));
    assert_eq!(s.next("s1"), Some(at("2026-01-15 12:17:00")), "the interval counts from the retry that ran");
}

#[tokio::test]
async fn a_schedule_removed_while_it_waited_for_a_fetch_is_not_started() {
    let s = setup(&[]).await;
    s.tenant().await;
    s.hold_the_fetch().await;
    s.add("s1", definition(15, true), None).await;
    s.service.reload().await.unwrap();
    s.service.tick().await; // busy: retry at 12:01
    s.release().await;
    s.state.db.write(|conn| schedules::delete(conn, "s1")).await.unwrap();
    s.time.advance(minutes(1));
    s.tick().await;
    assert!(s.runs().await.is_empty());
    assert_eq!(s.next("s1"), None, "the timetable follows the database again");
}

#[tokio::test]
async fn a_schedule_disabled_after_it_became_due_is_not_started() {
    let s = setup(&[]).await;
    s.tenant().await;
    s.add("s1", definition(15, true), None).await;
    s.service.reload().await.unwrap();
    // Disabled in the database, and the timetable has not been told yet.
    s.state.db.write(|conn| schedules::update(conn, "s1", &definition(15, false))).await.unwrap();
    s.tick().await;
    assert!(s.runs().await.is_empty());
    assert_eq!(s.next("s1"), None, "the timetable follows the database again");
}

// ── changes ──

#[tokio::test]
async fn the_timetable_follows_changes_to_the_schedules() {
    let s = setup(&[]).await;
    s.add("s1", definition(30, false), None).await;
    s.service.reload().await.unwrap();
    assert!(s.service.next_runs().is_empty());

    let enabled = definition(30, true);
    s.state
        .db
        .write({
            let enabled = enabled.clone();
            move |c| schedules::update(c, "s1", &enabled)
        })
        .await
        .unwrap();
    s.service.reload().await.unwrap();
    assert_eq!(s.next("s1"), Some(s.time.now()), "a schedule that never ran starts as soon as it is enabled");

    s.time.advance(minutes(5));
    let renamed = Definition { name: "renamed".into(), ..enabled.clone() };
    s.state.db.write(move |c| schedules::update(c, "s1", &renamed)).await.unwrap();
    s.service.reload().await.unwrap();
    assert_eq!(s.next("s1"), Some(at(START)), "a change that is not of the interval keeps the timing");

    let longer = Definition { interval_minutes: 60, ..enabled };
    s.state.db.write(move |c| schedules::update(c, "s1", &longer)).await.unwrap();
    s.service.reload().await.unwrap();
    assert_eq!(s.next("s1"), Some(at("2026-01-15 12:05:00")), "a new interval is counted afresh");

    s.state.db.write(|c| schedules::delete(c, "s1")).await.unwrap();
    s.service.reload().await.unwrap();
    assert!(s.service.next_runs().is_empty());
}

#[tokio::test]
async fn the_last_run_is_read_whatever_offset_the_database_wrote_it_with() {
    let s = setup(&[]).await;
    s.add("py", definition(15, true), None).await;
    s.add("odd", definition(15, true), None).await;
    let set = |id: &'static str, text: &'static str| {
        s.state.db.write(move |c| c.execute("UPDATE fetch_schedules SET last_run_at = ? WHERE id = ?", [text, id]))
    };
    set("py", "2026-01-15 13:50:00.5+02").await.unwrap(); // 11:50 UTC
    set("odd", "yesterday").await.unwrap();
    s.service.reload().await.unwrap();
    assert_eq!(s.next("py"), Some(at("2026-01-15 12:05:00.5")));
    assert_eq!(s.next("odd"), Some(at(START)), "a last run that is no time counts as none");
}

// ── run now ──

#[tokio::test]
async fn a_schedule_can_be_run_now_also_when_disabled_and_it_keeps_its_timing() {
    let s = setup(&[]).await;
    s.tenant().await;
    s.add("off", definition(15, false), None).await;
    s.add("on", definition(15, true), Some("2026-01-15 11:55:00")).await;
    s.service.reload().await.unwrap();

    assert!(s.service.run_now("ghost").await.unwrap().is_none());
    let job = s.service.run_now("off").await.unwrap().unwrap();
    job.wait_ended().await;
    s.service.settle().await;
    assert_eq!((job.trigger.as_str(), job.status().as_str()), ("schedule:off", "done"));
    assert!(s.stored("off").await.last_run_at.is_some(), "a success counts");
    assert_eq!(s.next("off"), None, "run now does not enable it");

    let before = s.next("on");
    let job = s.service.run_now("on").await.unwrap().unwrap();
    job.wait_ended().await;
    s.service.settle().await;
    assert_eq!(s.next("on"), before, "the timing of its next runs stays");
}

#[tokio::test]
async fn run_now_is_refused_while_a_fetch_runs() {
    let s = setup(&[]).await;
    s.tenant().await;
    s.add("s1", definition(15, false), None).await;
    s.hold_the_fetch().await;
    let running = s.state.fetch.job().unwrap();
    match s.service.run_now("s1").await {
        Err(StartError::AlreadyRunning(job)) => assert_eq!(job.id, running.id),
        other => panic!("{other:?}"),
    }
    s.release().await;
}

// ── retention ──

async fn two_entries(s: &Setup) {
    // The clock stands at 2026-01-15 12:00: one entry is 45 days old, one is a day old.
    seed_logs(
        &s.state.db,
        owned(&[
            ("t", "2025-12-01 10:00:00", "INFO", None, "l", "old"),
            ("t", "2026-01-14 10:00:00", "INFO", None, "l", "recent"),
        ]),
    )
    .await;
}

fn retention(days: &str, every_hours: &str) -> [(&'static str, String); 2] {
    [("RETENTION_DAYS", days.to_owned()), ("RETENTION_CHECK_HOURS", every_hours.to_owned())]
}

async fn with_retention(days: &str, every_hours: &str) -> Setup {
    let settings = retention(days, every_hours);
    let settings: Vec<(&str, &str)> = settings.iter().map(|(k, v)| (*k, v.as_str())).collect();
    setup(&settings).await
}

#[tokio::test]
async fn retention_deletes_old_entries_at_the_start_and_then_every_interval() {
    let s = with_retention("30", "1").await;
    two_entries(&s).await;
    let long = Duration::from_secs(600);
    assert_eq!(s.state.stats.get(&s.state.db, None, long).await.unwrap()["total"], 2);

    s.service.prepare().await.unwrap();
    s.tick().await;
    assert_eq!(s.logs().await, 1, "the old entry went at the start");
    assert_eq!(s.state.stats.get(&s.state.db, None, long).await.unwrap()["total"], 1, "the statistics follow");

    // A new old entry: the next run is an hour after the first.
    seed_logs(&s.state.db, owned(&[("t", "2025-12-02 10:00:00", "INFO", None, "l", "old again")])).await;
    s.time.advance(minutes(59));
    s.tick().await;
    assert_eq!(s.logs().await, 2, "12:59: not yet");
    s.time.advance(minutes(1));
    s.tick().await;
    assert_eq!(s.logs().await, 1, "13:00");
}

#[tokio::test]
async fn without_retention_days_nothing_is_deleted_on_its_own() {
    let s = setup(&[]).await;
    two_entries(&s).await;
    s.service.prepare().await.unwrap();
    s.tick().await;
    s.time.advance(Span::days(400));
    s.tick().await;
    assert_eq!(s.logs().await, 2);
    assert_eq!(s.service.wait(), Duration::from_secs(30), "and nothing to wake up for");
}

#[tokio::test]
async fn retention_waits_for_a_running_fetch_and_tries_again_after_five_minutes() {
    let s = with_retention("30", "1").await;
    s.tenant().await;
    two_entries(&s).await;
    s.service.set_timing(Timing { nap: Span::hours(2), ..Timing::default() });
    s.service.prepare().await.unwrap();
    s.hold_the_fetch().await;

    s.service.tick().await;
    s.service.settle().await;
    assert_eq!(s.logs().await, 2, "skipped while the fetch runs");
    s.time.advance(Span::seconds(5 * 60 - 1));
    s.service.tick().await;
    s.service.settle().await;
    assert_eq!(s.logs().await, 2, "12:04:59: not yet");

    s.time.advance(Span::seconds(1));
    s.service.tick().await;
    s.service.settle().await;
    assert_eq!(s.logs().await, 2, "12:05: the fetch still runs, so again in five minutes");
    assert_eq!(s.service.wait(), Duration::from_secs(5 * 60), "the next time is 12:10, not the hour");

    s.release().await;
    s.time.advance(minutes(5));
    s.service.tick().await;
    s.service.settle().await;
    assert_eq!(s.logs().await, 1, "12:10: done");
}

#[tokio::test]
async fn a_failing_database_is_logged_and_the_service_goes_on() {
    let s = with_retention("30", "1").await;
    s.add("s1", definition(15, true), None).await;
    s.service.prepare().await.unwrap();
    s.state.db.close(Duration::from_secs(1)).await;
    s.service.tick().await; // the schedule cannot be read, the retention cannot delete
    s.service.settle().await;
    assert!(s.service.reload().await.is_err());
    assert!(s.service.run_now("s1").await.is_err(), "a failure is raised to the one who asked");
    assert_eq!(s.next("s1"), Some(at("2026-01-15 12:15:00")), "the schedule is not run again right away");
}

// ── the task ──

#[tokio::test]
async fn how_long_the_task_sleeps_follows_what_is_due() {
    let s = setup(&[]).await;
    assert_eq!(s.service.wait(), Duration::from_secs(30), "nothing is due: a nap");
    s.add("s1", definition(15, true), Some("2026-01-15 11:50:10")).await; // due at 12:05:10
    s.service.reload().await.unwrap();
    assert_eq!(s.service.wait(), Duration::from_secs(30), "far away: a nap, to notice a clock that jumps");
    s.time.advance(Span::seconds(5 * 60 + 10 - 12));
    assert_eq!(s.service.wait(), Duration::from_secs(12));
    s.time.advance(Span::seconds(100));
    assert_eq!(s.service.wait(), Duration::ZERO, "overdue: at once");
    s.service.set_timing(Timing { nap: Span::seconds(2), ..Timing::default() });
    s.time.advance(Span::seconds(-100));
    assert_eq!(s.service.wait(), Duration::from_secs(2));
}

/// The state with a service that uses the real clock and a "minute" of 20 ms.
fn running(s: &Setup) -> Arc<ScheduleService> {
    let service = Arc::new(service(&s.state, Clock::system()));
    service.set_timing(Timing { minute: Span::milliseconds(20), ..Timing::default() });
    service
}

async fn run_count(s: &Setup) -> usize {
    s.runs().await.len()
}

#[tokio::test]
async fn the_task_runs_schedules_by_itself_until_it_is_stopped() {
    let s = setup(&[]).await; // no tenant: a run fails at once, which is all this test needs
    let service = running(&s);
    s.add("s1", Definition { tenants: vec!["all".into()], ..definition(5, true) }, None).await; // every 100 ms
    service.start().await.unwrap();
    until("three runs", async || run_count(&s).await >= 3).await;

    service.shutdown();
    tokio::time::sleep(Duration::from_millis(100)).await; // what was started before the stop may still be written
    let stopped_at = run_count(&s).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(run_count(&s).await, stopped_at, "nothing starts after the stop");
}

#[tokio::test]
async fn a_new_schedule_wakes_the_task_that_sleeps() {
    let s = setup(&[]).await;
    let service = running(&s);
    service.set_timing(Timing { minute: Span::milliseconds(20), nap: Span::hours(1) }); // nothing to wake it but us
    service.start().await.unwrap();
    s.add("s1", Definition { tenants: vec!["all".into()], ..definition(500, true) }, None).await;
    service.reload().await.unwrap();
    until("the first run", async || run_count(&s).await >= 1).await;
    service.shutdown();
}

#[tokio::test]
async fn the_task_ends_when_the_service_is_gone() {
    let s = setup(&[]).await;
    let weak = Arc::downgrade(&s.service);
    let task = tokio::spawn(drive(weak));
    // Let it do what is due and go to sleep (the next wake-up is half a minute away).
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!task.is_finished());
    drop(s);
    tokio::time::timeout(Duration::from_secs(5), task).await.expect("the task ends").unwrap();
}

#[tokio::test]
async fn starting_again_replaces_the_task() {
    let s = setup(&[]).await;
    let service = running(&s);
    service.start().await.unwrap();
    service.start().await.unwrap();
    service.shutdown();
    assert!(locked(&service.driver).is_none());
}

#[tokio::test]
async fn the_service_and_its_clock_can_be_shown_in_a_log() {
    let s = setup(&[]).await;
    assert_eq!(format!("{:?}", s.time.clock()), "Clock");
    assert!(format!("{:?}", s.service).starts_with("ScheduleService"));
    assert_eq!(Clock::system().now().year(), moment::now().year());
}

#[test]
fn the_log_line_of_a_started_schedule_names_what_it_fetches() {
    let schedule = schedules::Schedule {
        id: "s1".into(),
        definition: Definition { tenants: vec!["a".into(), "b".into()], ..definition(15, true) },
        last_run_at: None,
        created_at: None,
    };
    assert_eq!(
        start_message(&schedule),
        r#"schedule: started 'nightly' (tenants=["a", "b"], log_types=["trace"], hours=0)"#
    );
}
