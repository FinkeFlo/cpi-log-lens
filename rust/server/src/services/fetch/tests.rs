//! The fetch service against the fake CPI server: what the contract suite checks over HTTP, and what only the
//! service can show (stop, crash, concurrency).

use super::job::Status;
use super::*;
use crate::AppState;
use crate::cpi::fake::{FakeCpi, FakeFile};
use crate::repo::tenants::{self, Details};
use crate::test_support::{Env, frontend};
use futures_util::StreamExt;
use std::io::Write;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// A line of the CPI trace format `minute` minutes after midnight of a fixed day.
fn log_line(minute: usize, message: &str) -> String {
    format!(
        "2026-03-02 {:02}:{:02}:00#+0000#INFO#com.example.Logger#anonymous#Camel (Demo_Flow) thread 1 - timer://Demo_Flow#com.example.category#na#na#na#na#{message}#-#192.0.2.10#1",
        minute / 60,
        minute % 60
    )
}

fn lines(count: usize, start: usize) -> Vec<String> {
    (0..count).map(|n| log_line(start + n, &format!("message {n}"))).collect()
}

fn text_file(count: usize, start: usize) -> FakeFile {
    FakeFile::lines(&lines(count, start))
}

fn gzip(text: &str) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(text.as_bytes()).unwrap();
    encoder.finish().unwrap()
}

struct Setup {
    env: Env,
    state: AppState,
    fake: FakeCpi,
}

async fn setup() -> Setup {
    setup_with(&[]).await
}

async fn setup_with(extra: &[(&str, &str)]) -> Setup {
    let env = frontend();
    let state = env.state(extra).await;
    state.fetch.set_client_options(ClientOptions { retry_backoff: Duration::ZERO, ..ClientOptions::default() });
    let fake = FakeCpi::start().await.unwrap();
    Setup { env, state, fake }
}

impl Setup {
    async fn tenant(&self, id: &str, name: &str) {
        let details = Details {
            name: name.into(),
            api_url: self.fake.url().into(),
            oauth_url: self.fake.oauth_url(),
            client_id: "client".into(),
            client_secret: "secret".into(),
        };
        let id = id.to_owned();
        self.state.db.write(move |conn| tenants::upsert(conn, &id, &details)).await.unwrap();
    }

    async fn start(&self, tenants: &[&str], log_types: &[&str], hours: i64) -> Arc<Job> {
        let params = params(tenants, log_types, hours);
        self.state.fetch.start(params, "manual").await.unwrap()
    }

    /// Starts a job and waits for its end: the final snapshot.
    async fn fetch(&self, tenants: &[&str], log_types: &[&str], hours: i64) -> Value {
        let job = self.start(tenants, log_types, hours).await;
        job.wait_ended().await;
        job.snapshot()
    }

    async fn count_logs(&self) -> i64 {
        self.state.db.read(|c| c.query_row("SELECT count(*) FROM logs", [], |r| r.get(0))).await.unwrap()
    }

    async fn run(&self, id: &str) -> Value {
        let id = id.to_owned();
        self.state.db.read(move |conn| fetch_runs::get(conn, &id)).await.unwrap().unwrap()
    }

    fn stored(&self, tenant: &str, name: &str) -> std::path::PathBuf {
        self.env.dir.path().join("data/logs").join(tenant).join(name)
    }
}

fn params(tenants: &[&str], log_types: &[&str], hours: i64) -> FetchParams {
    let list = |items: &[&str]| items.iter().map(|s| (*s).to_owned()).collect();
    FetchParams { tenants: list(tenants), log_types: list(log_types), hours }
}

async fn until(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(20);
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// ── a fetch imports what the tenant has ──

#[tokio::test]
async fn a_fetch_imports_the_files_of_a_tenant() {
    let s = setup().await;
    s.fake.add("trace_a.log", text_file(4, 0));
    s.tenant("mock", "Mock").await;
    let status = s.fetch(&["mock"], &["trace"], 0).await;
    assert_eq!((status["status"].as_str(), status["status_msg"].as_str()), (Some("done"), Some("Completed")));
    assert_eq!(status["imported"], 4);
    assert_eq!(status["current_file"], "trace_a.log");
    assert_eq!((&status["current_tenant"], &status["current_log_type"]), (&json!("Mock"), &json!("trace")));
    assert_eq!((&status["done"], &status["total"], &status["error_msg"]), (&json!(1), &json!(1), &json!("")));
    assert_eq!(s.fake.requests(), ["token", "list", "download trace_a.log"]);
    assert_eq!(s.count_logs().await, 4);
    assert_eq!(status["parts"][0]["status"], "done");
}

#[tokio::test]
async fn the_run_is_recorded_with_its_counters_when_the_job_ends() {
    let s = setup().await;
    s.fake.add("trace_a.log", text_file(3, 0));
    s.tenant("mock", "Mock").await;
    let job = s.start(&["mock"], &["trace"], 0).await;
    job.wait_ended().await;
    let run = s.run(&job.id).await;
    assert_eq!((&run["status"], &run["trigger"]), (&json!("done"), &json!("manual")));
    assert_eq!(run["params"], json!({"tenants": ["mock"], "log_types": ["trace"], "hours": 0}));
    assert_eq!(
        (
            &run["files_total"],
            &run["files_done"],
            &run["rows_imported"],
            &run["warnings"],
            &run["errors"],
            &run["error"]
        ),
        (&json!(1), &json!(1), &json!(3), &json!(0), &json!(0), &Value::Null)
    );
    assert!(run["finished_at"].is_string());
}

#[tokio::test]
async fn the_run_is_in_the_history_before_anyone_hears_that_the_job_has_ended() {
    let s = setup().await;
    s.fake.add("trace_a.log", text_file(2, 0));
    s.fake.set_download_delay(Duration::from_millis(150));
    s.tenant("mock", "Mock").await;
    let job = s.start(&["mock"], &["trace"], 0).await;
    let (_, live) = job.attach();
    let mut events = live.expect("the job is still running");
    let last = loop {
        let event = events.recv().await.unwrap();
        if event["type"] == "done" {
            break event;
        }
    };
    assert_eq!(last["imported"], 2);
    assert_eq!(s.run(&job.id).await["status"], "done", "recorded before the final event was sent");
    assert_eq!(s.run(&job.id).await["rows_imported"], 2);
}

#[tokio::test]
async fn downloaded_files_are_kept_compressed_below_the_log_directory_of_the_tenant() {
    let s = setup().await;
    s.fake.add("trace_a.log", text_file(2, 0));
    s.tenant("mock", "Mock").await;
    s.fetch(&["mock"], &["trace"], 0).await;
    assert_eq!(std::fs::read(s.stored("mock", "trace_a.log")).unwrap()[..2], [0x1f, 0x8b]);
}

#[tokio::test]
async fn the_log_types_are_fetched_separately_in_order() {
    let s = setup().await;
    s.fake.add("trace_a.log", text_file(2, 0));
    s.fake.add("http_a.log", text_file(3, 60).log_type("http"));
    s.tenant("mock", "Mock").await;
    s.fetch(&["mock"], &["trace"], 0).await;
    assert_eq!(s.count_logs().await, 2);
    let status = s.fetch(&["mock"], &["trace", "http"], 0).await;
    assert_eq!(status["imported"], 3);
    let shown: Vec<_> =
        status["parts"].as_array().unwrap().iter().map(|p| (p["log_type"].clone(), p["imported"].clone())).collect();
    assert_eq!(shown, [(json!("trace"), json!(0)), (json!("http"), json!(3))]);
    assert_eq!(s.count_logs().await, 5);
}

#[tokio::test]
async fn all_tenants_come_in_id_order_and_named_ones_in_the_order_asked_with_any_case() {
    let s = setup().await;
    s.fake.add("trace_a.log", text_file(1, 0));
    for id in ["b", "a", "c"] {
        s.tenant(id, id).await;
    }
    let order = |status: &Value| -> Vec<String> {
        status["parts"].as_array().unwrap().iter().map(|p| p["tenant"].as_str().unwrap().to_owned()).collect()
    };
    assert_eq!(order(&s.fetch(&["all"], &["trace"], 0).await), ["a", "b", "c"]);
    assert_eq!(order(&s.fetch(&["c", "A"], &["trace"], 0).await), ["c", "a"]);
}

#[tokio::test]
async fn without_a_tenant_to_fetch_the_job_ends_with_an_error() {
    let s = setup().await;
    for asked in [&["all"][..], &["ghost"][..]] {
        let job = s.start(asked, &["trace"], 0).await;
        job.wait_ended().await;
        let status = job.snapshot();
        assert_eq!(
            (&status["status"], &status["error_msg"]),
            (&json!("error"), &json!("No tenants configured.")),
            "{asked:?}"
        );
        let run = s.run(&job.id).await;
        assert_eq!((&run["status"], &run["error"]), (&json!("error"), &json!("No tenants configured.")));
        assert_eq!(status["parts"], json!([]));
    }
}

#[tokio::test]
async fn only_files_changed_within_the_hours_are_fetched() {
    let s = setup().await;
    let now = i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_millis()).unwrap();
    let hour = 3_600_000;
    s.fake.add("recent.log", text_file(1, 0).last_modified_ms(now - 2 * hour));
    s.fake.add("old.log", text_file(2, 10).last_modified_ms(now - 48 * hour));
    s.fake.add("ancient.log", text_file(4, 20).last_modified_ms(1_000_000_000_000));
    s.tenant("mock", "Mock").await;
    assert_eq!(s.fetch(&["mock"], &["trace"], 24).await["imported"], 1);
    assert_eq!(s.fetch(&["mock"], &["trace"], 72).await["imported"], 2);
    assert_eq!(s.fetch(&["mock"], &["trace"], 0).await["imported"], 4, "0 hours: every file");
}

#[tokio::test]
async fn a_file_that_has_not_changed_is_not_downloaded_again_and_a_grown_one_adds_its_new_rows() {
    let s = setup().await;
    s.fake.add("trace_a.log", text_file(3, 0));
    s.tenant("mock", "Mock").await;
    s.fetch(&["mock"], &["trace"], 0).await;
    let again = s.fetch(&["mock"], &["trace"], 0).await;
    assert_eq!(again["imported"], 0);
    assert_eq!(s.fake.count("download trace_a.log"), 1, "same size: skipped");
    s.fake.add("trace_a.log", text_file(5, 0));
    assert_eq!(s.fetch(&["mock"], &["trace"], 0).await["imported"], 2);
    assert_eq!(s.count_logs().await, 5);
}

#[tokio::test]
async fn a_file_imported_before_sizes_were_recorded_takes_the_size_of_its_local_copy() {
    let s = setup().await;
    s.fake.add("trace_a.log", FakeFile::new(gzip(&(lines(3, 0).join("\n") + "\n"))));
    s.tenant("mock", "Mock").await;
    s.fetch(&["mock"], &["trace"], 0).await;
    s.state.db.write(|c| c.execute("UPDATE file_imports SET size = 0", [])).await.unwrap();
    // The local copy cannot be read to its end any more (the check sum at its end is wrong). It has the size of the
    // remote file, so it is not read at all.
    let local = s.stored("mock", "trace_a.log");
    let mut bytes = std::fs::read(&local).unwrap();
    *bytes.last_mut().unwrap() ^= 0xff;
    std::fs::write(&local, bytes).unwrap();
    let again = s.fetch(&["mock"], &["trace"], 0).await;
    assert_eq!((&again["imported"], &again["warnings"]), (&json!(0), &json!(0)));
    assert_eq!(s.fake.count("download trace_a.log"), 1, "the stored copy has the remote size: no new download");
    let size: i64 = s.state.db.read(|c| c.query_row("SELECT size FROM file_imports", [], |r| r.get(0))).await.unwrap();
    assert_eq!(size, i64::try_from(s.fake.content("trace_a.log").unwrap().len()).unwrap());
}

// ── one job at a time, cancel ──

#[tokio::test]
async fn a_second_job_is_refused_while_one_runs_and_may_start_after_it() {
    let s = setup().await;
    s.fake.add("trace_a.log", text_file(2, 0));
    s.fake.set_download_delay(Duration::from_millis(400));
    s.tenant("mock", "Mock").await;
    let first = s.start(&["mock"], &["trace"], 0).await;
    assert!(s.state.fetch.is_running());
    assert_eq!(s.state.fetch.status_name(), "running");
    match s.state.fetch.start(params(&["mock"], &["trace"], 0), "manual").await {
        Err(StartError::AlreadyRunning(running)) => assert_eq!(running.id, first.id),
        other => panic!("{other:?}"),
    }
    assert_eq!(s.state.db.read(|c| fetch_runs::list(c, 10)).await.unwrap().len(), 1, "the refused job left no run");
    first.wait_ended().await;
    assert_eq!(s.state.fetch.status_name(), "done");
    s.fake.set_download_delay(Duration::ZERO);
    s.start(&["mock"], &["trace"], 0).await.wait_ended().await;
}

#[tokio::test]
async fn two_starts_in_the_same_moment_start_one_job() {
    let s = setup().await;
    s.fake.add("trace_a.log", text_file(2, 0));
    s.fake.set_download_delay(Duration::from_millis(200));
    s.tenant("mock", "Mock").await;
    let (a, b) = tokio::join!(
        s.state.fetch.start(params(&["mock"], &["trace"], 0), "manual"),
        s.state.fetch.start(params(&["mock"], &["trace"], 0), "manual")
    );
    assert_eq!([a.is_ok(), b.is_ok()].iter().filter(|ok| **ok).count(), 1);
    s.state.fetch.job().unwrap().wait_ended().await;
}

#[tokio::test]
async fn cancelling_stops_at_the_next_file_and_the_job_ends_cancelled() {
    let s = setup_with(&[("FETCH_CONCURRENCY", "1")]).await;
    for n in 0..8 {
        s.fake.add(&format!("trace_{n}.log"), text_file(2, n * 10));
    }
    s.fake.set_download_delay(Duration::from_millis(150));
    s.tenant("mock", "Mock").await;
    let job = s.start(&["mock"], &["trace"], 0).await;
    until("the first download", || s.fake.count("download trace_0.log") > 0).await;
    let cancelled = s.state.fetch.request_cancel().expect("a running job");
    assert_eq!(cancelled.id, job.id);
    job.wait_ended().await;
    let status = job.snapshot();
    assert_eq!((&status["status"], &status["status_msg"]), (&json!("cancelled"), &json!("Cancelled")));
    let imported = status["imported"].as_i64().unwrap();
    assert!((1..16).contains(&imported), "the file in flight is finished, the rest is not started: {imported}");
    assert_eq!(status["parts"][0]["status"], "cancelled");
    assert_eq!(s.run(&job.id).await["status"], "cancelled");
    assert_eq!(s.count_logs().await, imported);
    assert!(s.state.fetch.request_cancel().is_none(), "nothing left to cancel");
    s.fake.set_download_delay(Duration::ZERO);
    s.fetch(&["mock"], &["trace"], 0).await;
    assert_eq!(s.count_logs().await, 16, "a new job continues where the cancelled one stopped");
}

#[tokio::test]
async fn nothing_is_cancelled_when_nothing_runs() {
    let s = setup().await;
    assert!(s.state.fetch.request_cancel().is_none());
    assert_eq!((s.state.fetch.status_name(), s.state.fetch.is_running()), ("idle", false));
}

#[tokio::test]
async fn files_are_fetched_a_few_at_a_time() {
    for (limit, expected) in [("1", 1), ("3", 3)] {
        let s = setup_with(&[("FETCH_CONCURRENCY", limit)]).await;
        for n in 0..6 {
            s.fake.add(&format!("trace_{n}.log"), text_file(1, n));
        }
        s.fake.set_download_delay(Duration::from_millis(100));
        s.tenant("mock", "Mock").await;
        let status = s.fetch(&["mock"], &["trace"], 0).await;
        assert_eq!(status["imported"], 6);
        assert_eq!(s.fake.most_parallel_downloads(), expected, "FETCH_CONCURRENCY={limit}");
    }
}

// ── errors are reported per tenant and per file ──

#[tokio::test]
async fn a_tenant_whose_token_is_refused_does_not_stop_the_others() {
    let s = setup().await;
    s.fake.set_credentials("client", "secret");
    s.fake.add("trace_a.log", text_file(2, 0));
    s.tenant("good", "Good").await;
    let bad = Details {
        name: "Bad Tenant".into(),
        api_url: s.fake.url().into(),
        oauth_url: s.fake.oauth_url(),
        client_id: "client".into(),
        client_secret: "wrong".into(),
    };
    s.state.db.write(move |c| tenants::upsert(c, "bad", &bad)).await.unwrap();
    let job = s.start(&["all"], &["trace"], 0).await;
    job.wait_ended().await;
    let status = job.snapshot();
    assert_eq!((&status["status"], &status["status_msg"]), (&json!("done"), &json!("Completed with errors")));
    assert_eq!((&status["errors"], &status["imported"]), (&json!(1), &json!(2)));
    let (bad, good) = (&status["parts"][0], &status["parts"][1]);
    assert_eq!(
        (&bad["tenant"], &bad["status"], &good["tenant"], &good["status"]),
        (&json!("bad"), &json!("failed"), &json!("good"), &json!("done"))
    );
    let error = bad["error"].as_str().unwrap();
    assert!(error.starts_with("Couldn't get an OAuth token for Bad Tenant. "), "{error}");
    assert!(!error.contains("wrong"), "the secret is not in the message: {error}");
    assert_eq!(
        status["problems"],
        json!([{"level": "error", "tenant": "bad", "tenant_name": "Bad Tenant", "log_type": "trace", "file": "", "msg": error}])
    );
    let run = s.run(&job.id).await;
    assert_eq!(
        (&run["status"], &run["errors"], &run["rows_imported"], &run["error"]),
        (&json!("done"), &json!(1), &json!(2), &json!(error))
    );
}

#[tokio::test]
async fn a_failing_file_list_is_an_error_of_that_part_only() {
    let s = setup().await;
    s.fake.set_list_status(403);
    s.tenant("mock", "Mock").await;
    let status = s.fetch(&["mock"], &["trace", "http"], 0).await;
    assert_eq!((&status["status_msg"], &status["errors"]), (&json!("Completed with errors"), &json!(2)));
    let parts = status["parts"].as_array().unwrap();
    assert!(parts.iter().all(|p| p["status"] == "failed"));
    assert!(parts[0]["error"].as_str().unwrap().starts_with("Couldn't list log files for Mock. "));
    assert_eq!(s.fake.count("token"), 2, "a token for each part");
}

#[tokio::test]
async fn a_file_that_cannot_be_downloaded_is_a_warning_and_the_next_fetch_tries_it_again() {
    let s = setup().await;
    s.fake.add("a_broken.log", text_file(2, 0));
    s.fake.add("b_fine.log", text_file(3, 30));
    s.fake.set_download_status("a_broken.log", &[404]);
    s.tenant("mock", "Mock").await;
    let status = s.fetch(&["mock"], &["trace"], 0).await;
    assert_eq!((&status["status"], &status["status_msg"]), (&json!("done"), &json!("Completed with warnings")));
    assert_eq!((&status["warnings"], &status["errors"], &status["imported"]), (&json!(1), &json!(0), &json!(3)));
    assert_eq!(status["parts"][0]["warnings"], 1);
    let problem = &status["problems"][0];
    assert_eq!((&problem["level"], &problem["file"]), (&json!("warn"), &json!("a_broken.log")));
    assert!(problem["msg"].as_str().unwrap().starts_with("Download failed for a_broken.log: "));
    let again = s.fetch(&["mock"], &["trace"], 0).await;
    assert_eq!((&again["warnings"], &again["imported"]), (&json!(0), &json!(2)));
}

#[tokio::test]
async fn a_failed_download_is_tried_three_times_in_all() {
    let s = setup().await;
    s.fake.add("trace_a.log", text_file(2, 0));
    s.tenant("mock", "Mock").await;
    s.fake.set_download_status("trace_a.log", &[503]);
    let status = s.fetch(&["mock"], &["trace"], 0).await;
    assert_eq!((&status["warnings"], &status["imported"]), (&json!(0), &json!(2)));
    assert_eq!(s.fake.count("download trace_a.log"), 2);
    s.fake.add("trace_b.log", text_file(2, 10));
    s.fake.set_download_status("trace_b.log", &[500, 500, 500]);
    let status = s.fetch(&["mock"], &["trace"], 0).await;
    assert_eq!((&status["warnings"], &status["imported"]), (&json!(1), &json!(0)));
    assert_eq!(s.fake.count("download trace_b.log"), 3);
}

#[tokio::test]
async fn file_names_that_point_elsewhere_are_skipped_with_a_warning() {
    let s = setup().await;
    for name in ["../escape.log", "..\\escape.log", "sub/dir.log", ".."] {
        s.fake.add(name, text_file(1, 0));
    }
    s.fake.add("trace_a.log", text_file(2, 10));
    s.tenant("mock", "Mock").await;
    let status = s.fetch(&["mock"], &["trace"], 0).await;
    assert_eq!((&status["warnings"], &status["imported"]), (&json!(4), &json!(2)));
    for problem in status["problems"].as_array().unwrap() {
        assert!(problem["msg"].as_str().unwrap().starts_with("Skipped file with unsafe name"), "{problem}");
    }
    assert_eq!(s.fake.requests().iter().filter(|r| r.starts_with("download ")).count(), 1);
    assert_eq!(status["files_done"], 5, "every listed file counts as done");
    assert!(
        !s.env.dir.path().join("data/escape.log").exists() && !s.env.dir.path().join("data/logs/escape.log").exists()
    );
}

#[tokio::test]
async fn a_tenant_id_that_is_no_plain_name_is_not_fetched() {
    let s = setup().await;
    s.fake.add("trace_a.log", text_file(1, 0));
    s.tenant("../outside", "Outside").await;
    let status = s.fetch(&["all"], &["trace"], 0).await;
    assert_eq!((&status["errors"], &status["imported"]), (&json!(1), &json!(0)));
    assert!(status["parts"][0]["error"].as_str().unwrap().starts_with("This tenant cannot be fetched. "));
    assert!(!s.env.dir.path().join("data/outside").exists());
    assert_eq!(s.fake.count("download trace_a.log"), 0);
}

#[tokio::test]
async fn a_file_that_cannot_be_imported_is_a_warning_and_is_tried_again_later() {
    let s = setup().await;
    let mut cut_off = gzip(&(lines(200, 0).join("\n") + "\n"));
    cut_off.truncate(cut_off.len() / 2);
    s.fake.add("trace_a.log", FakeFile::new(cut_off));
    s.fake.add("trace_b.log", text_file(2, 300));
    s.tenant("mock", "Mock").await;
    let status = s.fetch(&["mock"], &["trace"], 0).await;
    assert_eq!(status["warnings"], 1);
    assert!(status["problems"][0]["msg"].as_str().unwrap().starts_with("Import failed: trace_a.log: "));
    assert_eq!(status["imported"], 2);
    let size: i64 = s
        .state
        .db
        .read(|c| {
            c.query_row("SELECT count(*) FROM file_imports WHERE filename = 'trace_a.log' AND size > 0", [], |r| {
                r.get(0)
            })
        })
        .await
        .unwrap();
    assert_eq!(size, 0, "not marked as fully imported");
}

// ── events ──

#[tokio::test]
async fn subscribers_follow_a_job_to_its_end() {
    let s = setup().await;
    s.fake.add("trace_a.log", text_file(5, 0));
    s.fake.set_download_delay(Duration::from_millis(300));
    s.tenant("mock", "Mock").await;
    s.start(&["mock"], &["trace"], 0).await;
    let events: Vec<Value> = s.state.fetch.events().collect().await;
    let kinds: Vec<_> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
    assert_eq!(kinds[0], "snapshot");
    assert_eq!(events[0]["status"], "running");
    assert_eq!(kinds.last(), Some(&"done"));
    for expected in ["files_found", "progress", "part"] {
        assert!(kinds.contains(&expected), "{kinds:?}");
    }
    let progress = events.iter().find(|e| e["type"] == "progress").unwrap();
    assert_eq!(
        (&progress["file"], &progress["new_rows"], &progress["total"], &progress["done"]),
        (&json!("trace_a.log"), &json!(5), &json!(1), &json!(1))
    );
    assert_eq!(progress["imported"], 5);
    let last = events.last().unwrap();
    assert_eq!(
        (&last["imported"], &last["warnings"], &last["errors"], &last["parts"][0]["status"]),
        (&json!(5), &json!(0), &json!(0), &json!("done"))
    );
}

#[tokio::test]
async fn the_events_of_a_finished_job_are_its_snapshot_and_without_a_job_they_say_idle() {
    let s = setup().await;
    let idle: Vec<Value> = s.state.fetch.events().collect().await;
    assert_eq!(idle, [json!({"type": "idle"})]);
    s.fake.add("trace_a.log", text_file(2, 0));
    s.tenant("mock", "Mock").await;
    s.fetch(&["mock"], &["trace"], 0).await;
    let events: Vec<Value> = s.state.fetch.events().collect().await;
    assert_eq!(events.len(), 1);
    assert_eq!(
        (&events[0]["type"], &events[0]["status"], &events[0]["imported"]),
        (&json!("snapshot"), &json!("done"), &json!(2))
    );
}

#[tokio::test]
async fn a_subscriber_never_misses_the_end_whenever_it_attaches() {
    let s = setup().await;
    s.fake.add("trace_a.log", text_file(2, 0));
    s.tenant("mock", "Mock").await;
    for _ in 0..10 {
        let job = s.start(&["mock"], &["trace"], 0).await;
        // Attaching at any moment of the job: it ends with the final event or starts with a finished snapshot.
        let events: Vec<Value> =
            tokio::time::timeout(Duration::from_secs(20), s.state.fetch.events().collect()).await.unwrap();
        let last = events.last().unwrap();
        assert!(last["type"] == "done" || (events.len() == 1 && last["status"] == "done"), "{last}");
        job.wait_ended().await;
    }
}

// ── the end of the app, crashes, progress ──

#[tokio::test]
async fn the_shutdown_stops_a_running_job_records_it_interrupted_and_ends_its_stream() {
    let s = setup().await;
    s.fake.add("trace_a.log", text_file(2, 0));
    s.fake.set_download_delay(Duration::from_secs(30));
    s.tenant("mock", "Mock").await;
    let job = s.start(&["mock"], &["trace"], 0).await;
    until("the download", || s.fake.count("download trace_a.log") > 0).await;
    let stream = tokio::spawn(s.state.fetch.events().collect::<Vec<Value>>());
    let started = Instant::now();
    s.state.fetch.shutdown().await;
    assert!(started.elapsed() < Duration::from_secs(10), "the download is not waited for");
    assert!(!job.is_running());
    let status = job.snapshot();
    assert_eq!((&status["status"], &status["status_msg"]), (&json!("cancelled"), &json!("Cancelled (shutdown)")));
    assert_eq!(status["parts"][0]["status"], "cancelled");
    assert_eq!(s.run(&job.id).await["status"], "interrupted");
    let events = tokio::time::timeout(Duration::from_secs(5), stream).await.unwrap().unwrap();
    assert_eq!(events.last().unwrap()["type"], "cancelled");
    assert!(!s.state.fetch.is_running());
    s.state.fetch.shutdown().await; // nothing left to stop
}

#[tokio::test]
async fn a_job_that_crashes_ends_with_an_error_and_does_not_block_the_next() {
    let s = setup().await;
    s.fake.add("trace_a.log", text_file(2, 0));
    s.tenant("mock", "Mock").await;
    let real = {
        let runner: Runner = Arc::new(|ctx, job, params| Box::pin(super::run::run_fetch(ctx, job, params)));
        runner
    };
    s.state.fetch.set_runner(Arc::new(|_, job, _| {
        Box::pin(async move {
            job.set_parts(&[("mock".into(), "Mock".into(), "trace".into())]);
            panic!("kaputt")
        })
    }));
    let job = s.start(&["mock"], &["trace"], 0).await;
    job.wait_ended().await;
    let status = job.snapshot();
    assert_eq!(
        (&status["status"], &status["error_msg"]),
        (&json!("error"), &json!("The fetch job stopped unexpectedly."))
    );
    assert_eq!(status["parts"][0]["status"], "failed");
    assert_eq!(s.run(&job.id).await["status"], "error");
    s.state.fetch.set_runner(real);
    s.fetch(&["mock"], &["trace"], 0).await;
    assert_eq!(s.count_logs().await, 2);
}

#[tokio::test]
async fn a_job_that_returns_without_a_result_is_an_error_too() {
    let s = setup().await;
    s.tenant("mock", "Mock").await;
    s.state.fetch.set_runner(Arc::new(|_, _, _| Box::pin(async {})));
    let job = s.start(&["mock"], &["trace"], 0).await;
    job.wait_ended().await;
    assert_eq!(
        (job.status(), job.snapshot()["error_msg"].as_str()),
        (Status::Error, Some("The fetch job ended without a result."))
    );
    assert_eq!(s.run(&job.id).await["status"], "error");
}

#[tokio::test]
async fn progress_is_saved_to_the_run_while_the_job_runs() {
    let s = setup().await;
    s.fake.add("trace_a.log", text_file(2, 0));
    s.fake.set_download_delay(Duration::from_millis(800));
    s.state.fetch.set_save_interval(Duration::from_millis(50));
    s.tenant("mock", "Mock").await;
    let job = s.start(&["mock"], &["trace"], 0).await;
    let mut saved_while_running = false;
    while job.is_running() && !saved_while_running {
        let run = s.run(&job.id).await;
        saved_while_running = run["status"] == "running" && run["files_total"] == 1;
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(saved_while_running, "the file count reached the history before the job ended");
    job.wait_ended().await;
}

#[tokio::test]
async fn a_run_that_cannot_be_saved_does_not_stop_the_job() {
    let s = setup().await;
    s.fake.add("trace_a.log", text_file(2, 0));
    s.tenant("mock", "Mock").await;
    let job = s.start(&["mock"], &["trace"], 0).await;
    job.wait_ended().await;
    let db = s.state.db.clone();
    db.close(Duration::from_secs(2)).await;
    // Saving to a closed database is logged, not raised.
    save(&db, &job, None).await;
}

// ── the demo and MOCK ──

#[tokio::test]
async fn the_demo_tenant_imports_the_bundled_sample_log() {
    let s = setup().await;
    let demo = Details {
        name: "Demo".into(),
        api_url: "demo://sample".into(),
        oauth_url: "demo://sample".into(),
        client_id: "demo".into(),
        client_secret: "demo".into(),
    };
    s.state.db.write(move |c| tenants::upsert(c, "demo", &demo)).await.unwrap();
    let status = s.fetch(&["demo"], &["trace"], 0).await;
    assert_eq!(
        (&status["status_msg"], &status["imported"], &status["files_total"], &status["files_done"]),
        (&json!("Completed"), &json!(1803), &json!(1), &json!(1))
    );
    assert_eq!(
        status["parts"][0],
        json!({"index": 0, "tenant": "demo", "tenant_name": "Demo", "log_type": "trace", "status": "done",
               "files_total": 1, "files_done": 1, "imported": 1803, "warnings": 0, "error": ""})
    );
    assert_eq!(s.fetch(&["demo"], &["trace"], 0).await["imported"], 0, "the second run finds nothing new");
    assert_eq!(s.count_logs().await, 1803);
}

#[tokio::test]
async fn in_mock_mode_every_tenant_gets_the_sample() {
    let s = setup_with(&[("MOCK", "true")]).await;
    let unreachable = Details {
        name: "Real".into(),
        api_url: "https://cpi.invalid".into(),
        oauth_url: "https://cpi.invalid/oauth/token".into(),
        client_id: "client".into(),
        client_secret: "secret".into(),
    };
    s.state.db.write(move |c| tenants::upsert(c, "real", &unreachable)).await.unwrap();
    assert_eq!(s.fetch(&["real"], &["trace"], 0).await["imported"], 1803);
}
