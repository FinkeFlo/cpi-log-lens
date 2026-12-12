//! The state of one fetch job and the events it sends (`FetchJob` in `backend/app/services/fetch.py`).
//!
//! Everything a job knows sits behind one lock, and events are sent while it is held. A subscriber that attaches (one
//! lock: status, snapshot, subscription) therefore never misses an event nor sees one twice, and the events of
//! concurrent file downloads reach it in the order the counters changed.

use crate::repo::fetch_runs::Counters;
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use tokio::sync::{broadcast, watch};

/// Events a subscriber may fall behind by; older ones are dropped. (A power of two: the channel rounds up to one.)
pub const SSE_QUEUE_SIZE: usize = 1024;
/// Warnings and per-tenant errors kept for the status and the UI; the counters include all.
pub const MAX_PROBLEMS: usize = 50;
/// Events after which a job has ended and its stream closes.
pub const FINAL_EVENTS: [&str; 3] = ["done", "error", "cancelled"];
/// Error of the parts a failed job did not reach.
pub const NOT_FETCHED: &str = "Not fetched: the job stopped with an error.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Running,
    Done,
    Error,
    Cancelled,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Done => "done",
            Self::Error => "error",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PartStatus {
    Pending,
    Running,
    Done,
    Failed,
    Cancelled,
}

impl PartStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::Done => "done",
            Self::Failed => "failed",
            Self::Cancelled => "cancelled",
        }
    }
}

/// One log type of one tenant: what the job fetches in one go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Part {
    pub index: usize,
    pub tenant: String,
    pub tenant_name: String,
    pub log_type: String,
    pub status: PartStatus,
    /// Known once the file list is read.
    pub files_total: Option<i64>,
    pub files_done: i64,
    pub imported: i64,
    pub warnings: i64,
    pub error: String,
}

impl Part {
    fn to_json(&self) -> Value {
        json!({
            "index": self.index,
            "tenant": self.tenant,
            "tenant_name": self.tenant_name,
            "log_type": self.log_type,
            "status": self.status.as_str(),
            "files_total": self.files_total,
            "files_done": self.files_done,
            "imported": self.imported,
            "warnings": self.warnings,
            "error": self.error,
        })
    }
}

#[derive(Debug)]
struct State {
    status: Status,
    status_msg: String,
    done: i64,
    total: i64,
    current_file: String,
    current_tenant: String,
    current_log_type: String,
    imported: i64,
    error_msg: String,
    files_total: i64,
    files_done: i64,
    warnings: i64,
    errors: i64,
    last_error: String,
    /// The final state is written to the run history.
    recorded: bool,
    parts: Vec<Part>,
    problems: Vec<Value>,
}

/// A job as the tasks that fetch see it: change what it knows, report events.
#[derive(Debug)]
pub struct Job {
    pub id: String,
    pub trigger: String,
    state: Mutex<State>,
    events: broadcast::Sender<Value>,
    cancel: AtomicBool,
    ended: watch::Sender<bool>,
}

fn text(event: &Value, key: &str) -> String {
    event.get(key).and_then(Value::as_str).unwrap_or("").to_owned()
}

impl Job {
    pub fn new(id: String, trigger: &str) -> Self {
        let state = State {
            status: Status::Running,
            status_msg: String::new(),
            done: 0,
            total: 0,
            current_file: String::new(),
            current_tenant: String::new(),
            current_log_type: String::new(),
            imported: 0,
            error_msg: String::new(),
            files_total: 0,
            files_done: 0,
            warnings: 0,
            errors: 0,
            last_error: String::new(),
            recorded: false,
            parts: Vec::new(),
            problems: Vec::new(),
        };
        Self {
            id,
            trigger: trigger.to_owned(),
            state: Mutex::new(state),
            events: broadcast::channel(SSE_QUEUE_SIZE).0,
            cancel: AtomicBool::new(false),
            ended: watch::channel(false).0,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        // A task that panicked while it held the lock leaves counters, not broken invariants.
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn status(&self) -> Status {
        self.lock().status
    }

    pub fn is_running(&self) -> bool {
        self.status() == Status::Running
    }

    pub fn recorded(&self) -> bool {
        self.lock().recorded
    }

    pub fn mark_recorded(&self) {
        self.lock().recorded = true;
    }

    // ── cancel and end ──

    pub fn cancel_requested(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// Asks the job to stop at the next file boundary. False when it is not running.
    pub fn request_cancel(&self) -> bool {
        let state = self.lock();
        if state.status != Status::Running {
            return false;
        }
        self.cancel.store(true, Ordering::SeqCst);
        self.send(json!({ "type": "status", "msg": "Cancelling…" }));
        true
    }

    /// Stops the job whatever it does (the app shuts down): no new file starts.
    pub fn force_cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }

    /// Set once the job has ended and its run is recorded.
    pub fn mark_ended(&self) {
        self.ended.send_replace(true);
    }

    pub async fn wait_ended(&self) {
        let mut ended = self.ended.subscribe();
        // The sender lives in `self`, so the channel cannot close while we wait.
        let _ = ended.wait_for(|ended| *ended).await;
    }

    // ── what the job is doing ──

    /// Changes the plain fields (what the job is working on right now).
    pub fn with<R>(&self, change: impl FnOnce(&mut Progress<'_>) -> R) -> R {
        let mut state = self.lock();
        change(&mut Progress(&mut state))
    }

    /// Announces what the job fetches: (tenant id, tenant name, log type) in order.
    pub fn set_parts(&self, parts: &[(String, String, String)]) {
        let mut state = self.lock();
        state.parts = parts
            .iter()
            .enumerate()
            .map(|(index, (tenant, name, log_type))| Part {
                index,
                tenant: tenant.clone(),
                tenant_name: name.clone(),
                log_type: log_type.clone(),
                status: PartStatus::Pending,
                files_total: None,
                files_done: 0,
                imported: 0,
                warnings: 0,
                error: String::new(),
            })
            .collect();
        let event = json!({ "type": "parts", "parts": state.parts.iter().map(Part::to_json).collect::<Vec<_>>() });
        self.report(&mut state, event);
    }

    /// Changes a part and reports it: `event` gets the part as JSON and the rows the whole job has imported so far, and
    /// returns the event to send. Change and event happen under one lock, so subscribers see the parts change in order.
    pub fn report_part(&self, index: usize, change: impl FnOnce(&mut Part), event: impl FnOnce(Value, i64) -> Value) {
        let mut state = self.lock();
        let imported = state.imported;
        let Some(part) = state.parts.get_mut(index) else { return };
        change(part);
        let part = part.to_json();
        self.report(&mut state, event(part, imported));
    }

    /// The job ends early (cancelled or failed): every part not finished gets `status`; on an error, the running part
    /// gets the error and the waiting ones a note.
    pub fn end_parts(&self, status: PartStatus, error: &str) {
        let mut state = self.lock();
        for index in 0..state.parts.len() {
            let part = &mut state.parts[index];
            if !matches!(part.status, PartStatus::Pending | PartStatus::Running) {
                continue;
            }
            if !error.is_empty() {
                part.error = if part.status == PartStatus::Running { error.to_owned() } else { NOT_FETCHED.to_owned() };
            }
            part.status = status;
            let event = json!({ "type": "part", "part": part.to_json() });
            self.report(&mut state, event);
        }
    }

    /// Sends an event that changes no field of its own.
    pub fn push(&self, event: Value) {
        let mut state = self.lock();
        self.report(&mut state, event);
    }

    // ── the end ──

    /// The first half of the end: counts the final event and keeps the error. The run is recorded before `finish`.
    pub fn begin_finish(&self, event: &Value, error: &str) {
        let mut state = self.lock();
        if !error.is_empty() {
            state.error_msg = error.to_owned();
        }
        count(&mut state, event);
    }

    /// The second half: shows the final status and sends the final event.
    pub fn finish(&self, status: Status, status_msg: &str, event: Value) {
        let mut state = self.lock();
        state.status = status;
        state.status_msg = status_msg.to_owned();
        self.send(event);
    }

    pub fn final_event(&self, kind: &str) -> Value {
        let state = self.lock();
        json!({
            "type": kind,
            "imported": state.imported,
            "warnings": state.warnings,
            "errors": state.errors,
            "parts": state.parts.iter().map(Part::to_json).collect::<Vec<_>>(),
        })
    }

    /// The last event of a job that failed, with its final parts.
    pub fn error_event(&self, msg: &str) -> Value {
        let mut event = self.final_event("error");
        if let Value::Object(fields) = &mut event {
            fields.remove("imported");
            fields.remove("warnings");
            fields.remove("errors");
            fields.insert("msg".into(), Value::from(msg));
        }
        event
    }

    /// "Completed", "Completed with warnings" or "Completed with errors".
    pub fn summary(&self) -> &'static str {
        let state = self.lock();
        if state.errors > 0 {
            "Completed with errors"
        } else if state.warnings > 0 {
            "Completed with warnings"
        } else {
            "Completed"
        }
    }

    // ── what others see ──

    pub fn snapshot(&self) -> Value {
        snapshot(&self.lock(), &self.id)
    }

    /// What the run history keeps.
    pub fn counters(&self) -> Counters {
        let state = self.lock();
        let error = [&state.error_msg, &state.last_error].into_iter().find(|e| !e.is_empty()).cloned();
        Counters {
            files_total: state.files_total,
            files_done: state.files_done,
            rows_imported: state.imported,
            warnings: state.warnings,
            errors: state.errors,
            error,
        }
    }

    /// The snapshot of a subscriber and, while the job runs, its events from there on: nothing in between is lost
    /// and nothing comes twice.
    pub fn attach(&self) -> (Value, Option<broadcast::Receiver<Value>>) {
        let state = self.lock();
        let live = (state.status == Status::Running).then(|| self.events.subscribe());
        (snapshot(&state, &self.id), live)
    }

    /// Counts the event and sends it (the caller holds the lock).
    fn report(&self, state: &mut State, event: Value) {
        count(state, &event);
        self.send(event);
    }

    /// Sends under the caller's lock, which is what keeps the order of the events.
    fn send(&self, event: Value) {
        let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
        if matches!(kind, "warn" | "tenant_error" | "error" | "done" | "cancelled") {
            let detail = event.get("msg").and_then(Value::as_str).map_or_else(
                || format!("imported={}", event.get("imported").map_or_else(|| "null".to_owned(), Value::to_string)),
                str::to_owned,
            );
            let id = &self.id[..self.id.len().min(8)];
            if matches!(kind, "done" | "cancelled") {
                tracing::info!(target: "cpi", job_id = %self.id, event = kind, "fetch job {id}: {kind} {detail}");
            } else {
                tracing::warn!(target: "cpi", job_id = %self.id, event = kind, "fetch job {id}: {kind} {detail}");
            }
        }
        // Without subscribers there is nobody to tell.
        let _ = self.events.send(event);
    }
}

/// What a task changes while it works: the plain fields.
#[derive(Debug)]
pub struct Progress<'a>(&'a mut State);

impl Progress<'_> {
    pub fn set_status_msg(&mut self, msg: String) {
        self.0.status_msg = msg;
    }

    pub fn status_msg(&self) -> &str {
        &self.0.status_msg
    }

    pub fn set_current(&mut self, tenant: &str, log_type: &str) {
        self.0.current_tenant = tenant.to_owned();
        self.0.current_log_type = log_type.to_owned();
    }

    pub fn set_current_file(&mut self, file: &str) {
        self.0.current_file = file.to_owned();
    }

    pub fn set_total(&mut self, total: i64) {
        self.0.total = total;
    }

    pub fn set_done(&mut self, done: i64) {
        self.0.done = done;
    }

    pub fn add_imported(&mut self, rows: i64) {
        self.0.imported += rows;
    }

    pub fn imported(&self) -> i64 {
        self.0.imported
    }
}

/// How an event changes the totals.
fn count(state: &mut State, event: &Value) {
    let kind = event.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "files_found" => state.files_total += event.get("count").and_then(Value::as_i64).unwrap_or(0),
        "progress" => state.files_done += 1,
        "warn" => state.warnings += 1,
        "error" | "tenant_error" => {
            state.errors += 1;
            state.last_error = text(event, "msg");
        }
        _ => {}
    }
    if matches!(kind, "warn" | "tenant_error") {
        let part = event.get("part").cloned().unwrap_or(Value::Null);
        state.problems.push(json!({
            "level": if kind == "tenant_error" { "error" } else { "warn" },
            "tenant": text(&part, "tenant"),
            "tenant_name": text(&part, "tenant_name"),
            "log_type": text(&part, "log_type"),
            "file": text(event, "file"),
            "msg": text(event, "msg"),
        }));
        if state.problems.len() > MAX_PROBLEMS {
            let surplus = state.problems.len() - MAX_PROBLEMS;
            state.problems.drain(..surplus);
        }
    }
}

fn snapshot(state: &State, id: &str) -> Value {
    json!({
        "job_id": id,
        "status": state.status.as_str(),
        "status_msg": state.status_msg,
        "done": state.done,
        "total": state.total,
        "current_file": state.current_file,
        "current_tenant": state.current_tenant,
        "current_log_type": state.current_log_type,
        "imported": state.imported,
        "error_msg": state.error_msg,
        "files_total": state.files_total,
        "files_done": state.files_done,
        "warnings": state.warnings,
        "errors": state.errors,
        "parts": state.parts.iter().map(Part::to_json).collect::<Vec<_>>(),
        "problems": state.problems,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn job() -> Job {
        Job::new("0123456789abcdef".into(), "manual")
    }

    fn parts(job: &Job) {
        job.set_parts(&[
            ("a".into(), "Alpha".into(), "trace".into()),
            ("a".into(), "Alpha".into(), "http".into()),
            ("b".into(), "Beta".into(), "trace".into()),
        ]);
    }

    fn warn(job: &Job, file: &str) {
        job.push(json!({"type": "warn", "msg": "careful", "file": file, "part": {"tenant": "a", "tenant_name": "Alpha", "log_type": "trace"}}));
    }

    #[test]
    fn a_new_job_is_running_and_shows_nothing_yet() {
        let job = job();
        assert!(job.is_running() && !job.recorded() && !job.cancel_requested());
        let snapshot = job.snapshot();
        assert_eq!(snapshot["job_id"], "0123456789abcdef");
        assert_eq!((&snapshot["status"], &snapshot["status_msg"]), (&json!("running"), &json!("")));
        for key in ["done", "total", "imported", "files_total", "files_done", "warnings", "errors"] {
            assert_eq!(snapshot[key], 0, "{key}");
        }
        for key in ["current_file", "current_tenant", "current_log_type", "error_msg"] {
            assert_eq!(snapshot[key], "", "{key}");
        }
        assert_eq!((&snapshot["parts"], &snapshot["problems"]), (&json!([]), &json!([])));
        assert_eq!(snapshot.as_object().unwrap().len(), 16);
    }

    #[test]
    fn events_change_the_totals() {
        let job = job();
        job.push(json!({"type": "files_found", "count": 3}));
        job.push(json!({"type": "files_found", "count": 2}));
        job.push(json!({"type": "progress"}));
        job.push(json!({"type": "progress"}));
        warn(&job, "x.log");
        job.push(json!({"type": "tenant_error", "msg": "token refused"}));
        job.push(json!({"type": "status", "msg": "nothing counted"}));
        let snapshot = job.snapshot();
        assert_eq!(
            (&snapshot["files_total"], &snapshot["files_done"], &snapshot["warnings"], &snapshot["errors"]),
            (&json!(5), &json!(2), &json!(1), &json!(1))
        );
        let counters = job.counters();
        assert_eq!((counters.files_total, counters.files_done, counters.warnings, counters.errors), (5, 2, 1, 1));
        assert_eq!(counters.error.as_deref(), Some("token refused"), "the last per-tenant error");
    }

    #[test]
    fn the_error_of_the_run_is_the_final_error_before_the_last_per_tenant_one() {
        let job = job();
        assert_eq!(job.counters().error, None);
        job.push(json!({"type": "tenant_error", "msg": "token refused"}));
        assert_eq!(job.counters().error.as_deref(), Some("token refused"));
        job.begin_finish(&json!({"type": "error", "msg": "boom"}), "boom");
        assert_eq!(job.counters().error.as_deref(), Some("boom"));
        assert_eq!(job.snapshot()["error_msg"], "boom");
        assert_eq!(job.snapshot()["errors"], 2, "the final event counts as an error as well");
    }

    #[test]
    fn warnings_and_errors_are_listed_as_problems_and_only_the_newest_are_kept() {
        let job = job();
        job.push(json!({"type": "tenant_error", "msg": "no token", "part": {"tenant": "b", "tenant_name": "Beta", "log_type": "http"}}));
        warn(&job, "x.log");
        let problems = job.snapshot()["problems"].clone();
        assert_eq!(
            problems,
            json!([
                {"level": "error", "tenant": "b", "tenant_name": "Beta", "log_type": "http", "file": "", "msg": "no token"},
                {"level": "warn", "tenant": "a", "tenant_name": "Alpha", "log_type": "trace", "file": "x.log", "msg": "careful"},
            ])
        );
        for n in 0..MAX_PROBLEMS + 10 {
            warn(&job, &format!("f{n}.log"));
        }
        let snapshot = job.snapshot();
        let kept = snapshot["problems"].as_array().unwrap();
        assert_eq!(kept.len(), MAX_PROBLEMS);
        assert_eq!(kept.last().unwrap()["file"], format!("f{}.log", MAX_PROBLEMS + 9));
        assert_eq!(kept[0]["file"], "f10.log");
        assert_eq!(snapshot["warnings"], MAX_PROBLEMS + 10 + 1, "the counter includes the dropped ones");
    }

    #[test]
    fn parts_start_pending_and_are_announced() {
        let job = job();
        let (_, live) = job.attach();
        let mut events = live.unwrap();
        parts(&job);
        let announced = events.try_recv().unwrap();
        assert_eq!(announced["type"], "parts");
        let first = &announced["parts"][0];
        assert_eq!(
            *first,
            json!({"index": 0, "tenant": "a", "tenant_name": "Alpha", "log_type": "trace", "status": "pending",
                   "files_total": null, "files_done": 0, "imported": 0, "warnings": 0, "error": ""})
        );
        assert_eq!(announced["parts"].as_array().unwrap().len(), 3);
        assert_eq!(job.snapshot()["parts"], announced["parts"]);
    }

    #[test]
    fn a_part_change_and_its_event_come_together() {
        let job = job();
        parts(&job);
        let (_, live) = job.attach();
        let mut events = live.unwrap();
        job.report_part(
            1,
            |part| {
                part.status = PartStatus::Running;
                part.files_total = Some(4);
            },
            |part, _| json!({"type": "files_found", "count": 4, "part": part}),
        );
        let event = events.try_recv().unwrap();
        assert_eq!(
            (event["part"]["status"].as_str(), event["part"]["files_total"].as_i64()),
            (Some("running"), Some(4))
        );
        assert_eq!(job.snapshot()["parts"][1], event["part"]);
        assert_eq!(job.snapshot()["files_total"], 4, "counted like every event");
        job.report_part(9, |_| panic!("no such part"), |part, _| part); // an unknown part is ignored
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn a_cancelled_job_marks_the_parts_it_did_not_finish() {
        let job = job();
        parts(&job);
        job.report_part(0, |p| p.status = PartStatus::Done, |part, _| json!({"type": "part", "part": part}));
        job.report_part(1, |p| p.status = PartStatus::Running, |part, _| json!({"type": "part", "part": part}));
        let (_, live) = job.attach();
        let mut events = live.unwrap();
        job.end_parts(PartStatus::Cancelled, "");
        let statuses: Vec<_> =
            job.snapshot()["parts"].as_array().unwrap().iter().map(|p| p["status"].clone()).collect();
        assert_eq!(statuses, [json!("done"), json!("cancelled"), json!("cancelled")]);
        assert_eq!(job.snapshot()["parts"][1]["error"], "");
        assert_eq!(events.try_recv().unwrap()["part"]["index"], 1);
        assert_eq!(events.try_recv().unwrap()["part"]["index"], 2);
        assert!(events.try_recv().is_err(), "the finished part is not announced again");
    }

    #[test]
    fn a_failed_job_gives_the_running_part_the_error_and_the_waiting_ones_a_note() {
        let job = job();
        parts(&job);
        job.report_part(0, |p| p.status = PartStatus::Done, |part, _| json!({"type": "part", "part": part}));
        job.report_part(1, |p| p.status = PartStatus::Running, |part, _| json!({"type": "part", "part": part}));
        job.end_parts(PartStatus::Failed, "disk full");
        let snapshot = job.snapshot();
        let parts = snapshot["parts"].as_array().unwrap();
        let shown: Vec<_> =
            parts.iter().map(|p| (p["status"].as_str().unwrap(), p["error"].as_str().unwrap())).collect();
        assert_eq!(shown, [("done", ""), ("failed", "disk full"), ("failed", NOT_FETCHED)]);
    }

    #[test]
    fn plain_fields_are_changed_through_progress() {
        let job = job();
        job.with(|p| {
            p.set_current("Alpha", "trace");
            p.set_current_file("a.log");
            p.set_total(7);
            p.set_done(3);
            p.add_imported(10);
            p.add_imported(5);
            p.set_status_msg("working".into());
            assert_eq!((p.imported(), p.status_msg()), (15, "working"));
        });
        let snapshot = job.snapshot();
        assert_eq!(
            (&snapshot["current_tenant"], &snapshot["current_log_type"], &snapshot["current_file"]),
            (&json!("Alpha"), &json!("trace"), &json!("a.log"))
        );
        assert_eq!((&snapshot["total"], &snapshot["done"], &snapshot["imported"]), (&json!(7), &json!(3), &json!(15)));
        assert_eq!(job.counters().rows_imported, 15);
    }

    #[test]
    fn cancelling_asks_a_running_job_to_stop_and_tells_the_subscribers() {
        let job = job();
        let (_, live) = job.attach();
        let mut events = live.unwrap();
        assert!(job.request_cancel());
        assert!(job.cancel_requested());
        assert_eq!(events.try_recv().unwrap(), json!({"type": "status", "msg": "Cancelling…"}));
        job.finish(Status::Cancelled, "Cancelled", json!({"type": "cancelled"}));
        assert!(!job.request_cancel(), "an ended job cannot be cancelled");
        assert!(events.try_recv().is_ok_and(|e| e["type"] == "cancelled"));
        assert!(events.try_recv().is_err(), "no second 'Cancelling…'");
    }

    #[test]
    fn the_end_is_counted_first_and_shown_second() {
        let job = job();
        let event = json!({"type": "error", "msg": "disk full"});
        job.begin_finish(&event, "disk full");
        assert_eq!(job.status(), Status::Running, "the run is recorded before the status changes");
        let (_, live) = job.attach();
        let mut events = live.unwrap();
        job.finish(Status::Error, "", event.clone());
        assert_eq!(job.status(), Status::Error);
        assert_eq!(events.try_recv().unwrap(), event);
        assert_eq!(job.snapshot()["errors"], 1, "counted once, not again when it is shown");
    }

    #[test]
    fn the_final_event_carries_the_totals_and_the_parts() {
        let job = job();
        parts(&job);
        job.with(|p| p.add_imported(42));
        warn(&job, "x.log");
        let event = job.final_event("done");
        assert_eq!(
            (&event["type"], &event["imported"], &event["warnings"], &event["errors"]),
            (&json!("done"), &json!(42), &json!(1), &json!(0))
        );
        assert_eq!(event["parts"].as_array().unwrap().len(), 3);
    }

    #[test]
    fn the_summary_says_how_the_job_went() {
        let job = job();
        assert_eq!(job.summary(), "Completed");
        warn(&job, "x.log");
        assert_eq!(job.summary(), "Completed with warnings");
        job.push(json!({"type": "tenant_error", "msg": "x"}));
        assert_eq!(job.summary(), "Completed with errors");
    }

    #[test]
    fn a_subscriber_starts_with_the_snapshot_and_follows_a_running_job() {
        let job = job();
        job.push(json!({"type": "files_found", "count": 2}));
        let (snapshot, live) = job.attach();
        assert_eq!(snapshot["files_total"], 2);
        let mut live = live.expect("a running job can be followed");
        job.push(json!({"type": "progress"}));
        assert_eq!(live.try_recv().unwrap()["type"], "progress");
        assert!(live.try_recv().is_err(), "nothing from before the snapshot");
    }

    #[test]
    fn nobody_follows_a_job_that_has_ended() {
        let job = job();
        job.finish(Status::Done, "Completed", json!({"type": "done"}));
        let (snapshot, live) = job.attach();
        assert_eq!((&snapshot["status"], &snapshot["status_msg"]), (&json!("done"), &json!("Completed")));
        assert!(live.is_none());
    }

    #[test]
    fn a_subscriber_that_does_not_read_loses_its_oldest_events() {
        let job = job();
        let (_, live) = job.attach();
        let mut live = live.unwrap();
        for n in 0..SSE_QUEUE_SIZE + 10 {
            job.push(json!({"type": "status", "msg": n.to_string()}));
        }
        assert!(matches!(live.try_recv(), Err(broadcast::error::TryRecvError::Lagged(10))));
        assert_eq!(live.try_recv().unwrap()["msg"], "10");
    }

    #[tokio::test]
    async fn waiting_for_the_end_returns_once_the_job_has_ended() {
        let job = std::sync::Arc::new(job());
        let waiter = tokio::spawn({
            let job = std::sync::Arc::clone(&job);
            async move { job.wait_ended().await }
        });
        tokio::time::sleep(Duration::from_millis(20)).await;
        assert!(!waiter.is_finished());
        job.mark_ended();
        tokio::time::timeout(Duration::from_secs(5), waiter).await.unwrap().unwrap();
        job.wait_ended().await; // also after the fact
    }

    #[test]
    fn a_job_that_forced_to_stop_starts_no_new_file() {
        let job = job();
        job.force_cancel();
        assert!(job.cancel_requested() && job.is_running());
    }

    #[test]
    fn the_run_is_recorded_once() {
        let job = job();
        assert!(!job.recorded());
        job.mark_recorded();
        assert!(job.recorded());
    }

    #[test]
    fn a_task_that_panicked_with_the_lock_does_not_block_the_job() {
        let job = std::sync::Arc::new(job());
        let broken = std::sync::Arc::clone(&job);
        let result = std::thread::spawn(move || broken.with(|_| panic!("boom"))).join();
        assert!(result.is_err());
        assert!(job.is_running(), "the lock is still usable");
        job.push(json!({"type": "progress"}));
        assert_eq!(job.snapshot()["files_done"], 1);
    }
}
