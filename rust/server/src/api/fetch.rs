//! Fetch jobs: start, cancel, progress (status and event stream), the run history, the demo and the saved form
//! default (`backend/app/api/fetch.py`).

use crate::AppState;
use crate::error::ApiError;
use crate::repo::{fetch_runs, settings};
use crate::schemas::{DefaultFetchConfig, RunsQuery};
use crate::services::fetch::{FetchParams, StartError};
use crate::services::tenants::{DEMO_TENANT_ID, ensure_demo_tenant};
use crate::validation::{Body, Params};
use axum::extract::{Path, State};
use axum::http::{HeaderValue, StatusCode};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::stream::{BoxStream, StreamExt};
use serde_json::{Map, Value, json};
use std::convert::Infallible;
use std::time::Duration;

const DEFAULT_CONFIG_KEY: &str = "default_fetch_config";
/// How often a stream says it is still there while nothing happens.
const KEEPALIVE: Duration = Duration::from_secs(25);

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/demo", post(start_demo))
        .route("/api/fetch", post(start))
        .route("/api/fetch/status", get(status))
        .route("/api/fetch/cancel", post(cancel))
        .route("/api/fetch/runs", get(runs))
        .route("/api/fetch/runs/{run_id}", get(run))
        .route("/api/fetch/stream", get(stream))
        .route("/api/fetch/default-config", get(get_default_config).put(set_default_config))
}

/// Why a job did not start: one that runs already is a 409 with the id of the running one.
pub(super) fn start_error(error: StartError) -> ApiError {
    match error {
        StartError::AlreadyRunning(running) => {
            let mut extra = Map::new();
            extra.insert("job_id".into(), Value::from(running.id.clone()));
            ApiError::conflict("A fetch is already running.", extra)
        }
        StartError::Db(e) => e.into(),
    }
}

/// Starts a job and answers with its id; a job that runs already answers 409 with the id of the running one.
async fn start_job(state: &AppState, params: FetchParams, trigger: &str) -> Result<Json<Value>, ApiError> {
    let job = state.fetch.start(params, trigger).await.map_err(start_error)?;
    Ok(Json(json!({ "ok": true, "job_id": job.id })))
}

/// Creates the demo tenant (if needed) and imports the bundled sample logs.
async fn start_demo(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    ensure_demo_tenant(&state.db).await?;
    let params = FetchParams { tenants: vec![DEMO_TENANT_ID.into()], log_types: vec!["trace".into()], hours: 0 };
    start_job(&state, params, "demo").await
}

/// Starts a background fetch job and answers with its id right away.
async fn start(State(state): State<AppState>, Body(params): Body<FetchParams>) -> Result<Json<Value>, ApiError> {
    start_job(&state, params, "manual").await
}

/// The active job's snapshot (for polling or the first state of a page): overall counters, the progress of each tenant
/// and log type (`parts`) and the latest warnings and per-tenant errors (`problems`).
async fn status(State(state): State<AppState>) -> Json<Value> {
    Json(state.fetch.job().map_or_else(|| json!({ "status": "idle" }), |job| job.snapshot()))
}

/// Asks the running job to stop: it finishes the files in flight (so the database stays consistent) and starts no new
/// one.
async fn cancel(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let job =
        state.fetch.request_cancel().ok_or_else(|| ApiError::new(StatusCode::CONFLICT, "No fetch is running."))?;
    Ok(Json(json!({ "ok": true, "job_id": job.id })))
}

/// The history of fetch jobs, newest first: trigger (manual, demo, schedule:<id>), parameters, status (running, done,
/// error, cancelled, interrupted), times and counters.
async fn runs(State(state): State<AppState>, Params(query): Params<RunsQuery>) -> Result<Json<Value>, ApiError> {
    let runs = state.db.read(move |conn| fetch_runs::list(conn, query.limit)).await?;
    Ok(Json(Value::Array(runs)))
}

async fn run(State(state): State<AppState>, Path(run_id): Path<String>) -> Result<Json<Value>, ApiError> {
    let found = state.db.read(move |conn| fetch_runs::get(conn, &run_id)).await?;
    found.map(Json).ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "Fetch run not found"))
}

/// The progress of the active job from any page or tab: a snapshot, then events until the job ends.
async fn stream(State(state): State<AppState>) -> Response {
    sse(state.fetch.events(), KEEPALIVE)
}

/// An event as Python's `json.dumps` writes it: `, ` and `: ` between the items, and only ASCII. Clients parse it, so
/// either way is JSON; the contract suite pins the text.
fn python_json(value: &Value) -> String {
    let mut out = String::new();
    write_json(value, &mut out);
    out
}

fn write_json(value: &Value, out: &mut String) {
    match value {
        Value::String(text) => write_string(text, out),
        Value::Array(items) => {
            out.push('[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                write_json(item, out);
            }
            out.push(']');
        }
        Value::Object(fields) => {
            out.push('{');
            for (index, (name, item)) in fields.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                write_string(name, out);
                out.push_str(": ");
                write_json(item, out);
            }
            out.push('}');
        }
        plain => out.push_str(&plain.to_string()),
    }
}

/// A string with everything but printable ASCII escaped (`ensure_ascii`), characters beyond U+FFFF as surrogate pairs.
fn write_string(text: &str, out: &mut String) {
    use std::fmt::Write;
    out.push('"');
    for ch in text.chars() {
        let code = u32::from(ch);
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            ' '..='~' => out.push(ch),
            _ if code > 0xFFFF => {
                let offset = code - 0x10000;
                let _ = write!(out, "\\u{:04x}\\u{:04x}", 0xD800 + (offset >> 10), 0xDC00 + (offset & 0x3FF));
            }
            _ => {
                let _ = write!(out, "\\u{code:04x}");
            }
        }
    }
    out.push('"');
}

fn sse(events: BoxStream<'static, Value>, keepalive: Duration) -> Response {
    let events = events.map(|event| Ok::<_, Infallible>(Event::default().data(python_json(&event))));
    let mut response =
        Sse::new(events).keep_alive(KeepAlive::new().interval(keepalive).text("keepalive")).into_response();
    // Proxies must not hold events back.
    response.headers_mut().insert("x-accel-buffering", HeaderValue::from_static("no"));
    response
}

/// The saved selection (tenants, log types, hours), or `null` when none was saved: the UI then starts from all
/// tenants and all log types.
async fn get_default_config(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let stored = state.db.read(|conn| settings::get(conn, DEFAULT_CONFIG_KEY)).await?;
    match stored {
        None => Ok(Json(Value::Null)),
        Some(text) => serde_json::from_str(&text).map(Json).map_err(|e| {
            tracing::error!(target: "cpi", "the saved fetch form default is not JSON: {e}");
            ApiError::internal()
        }),
    }
}

async fn set_default_config(
    State(state): State<AppState>,
    Body(config): Body<DefaultFetchConfig>,
) -> Result<Json<Value>, ApiError> {
    let text = config.to_json();
    state.db.write(move |conn| settings::set(conn, DEFAULT_CONFIG_KEY, &text)).await?;
    Ok(Json(json!({ "ok": true })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpi::fake::{FakeCpi, FakeFile};
    use crate::test_support::{Env, app, call, frontend, json_of, send};
    use axum::Router;
    use axum::http::header;
    use futures_util::stream;
    use serde_json::json;
    use std::time::Instant;

    fn lines(count: usize) -> Vec<String> {
        (0..count)
            .map(|n| {
                format!(
                    "2026-03-02 14:{n:02}:00#+0000#INFO#com.example.Logger#anonymous#Camel (Demo_Flow) thread 1 - timer://Demo_Flow#com.example.category#na#na#na#na#message {n}#-#192.0.2.10#1"
                )
            })
            .collect()
    }

    /// The app and a fake CPI with one trace file of `rows` rows and a tenant `mock` that points to it.
    async fn with_tenant(rows: usize) -> (Env, Router, FakeCpi) {
        let env = frontend();
        let app = app(&env, &[]).await;
        let fake = FakeCpi::start().await.unwrap();
        fake.add("trace_a.log", FakeFile::lines(&lines(rows)));
        let tenant = json!({
            "id": "mock", "name": "Mock", "api_url": fake.url(), "oauth_url": fake.oauth_url(),
            "client_id": "client", "client_secret": "secret",
        });
        assert_eq!(send(&app, "POST", "/api/tenants", Some(tenant)).await.0, StatusCode::CREATED);
        (env, app, fake)
    }

    /// Waits until the job has ended; its final status.
    async fn wait_job(app: &Router) -> Value {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let status = send(app, "GET", "/api/fetch/status", None).await.1;
            if status["status"] != "running" {
                return status;
            }
            assert!(Instant::now() < deadline, "still running: {status}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    async fn start_fetch(app: &Router, body: Value) -> String {
        let (status, answer) = send(app, "POST", "/api/fetch", Some(body)).await;
        assert_eq!((status, &answer["ok"]), (StatusCode::OK, &json!(true)), "{answer}");
        answer["job_id"].as_str().unwrap().to_owned()
    }

    async fn total_logs(app: &Router) -> i64 {
        send(app, "GET", "/api/logs", None).await.1["total"].as_i64().unwrap()
    }

    #[tokio::test]
    async fn the_demo_creates_its_tenant_and_imports_the_sample_logs() {
        let env = frontend();
        let app = app(&env, &[]).await;
        let (status, answer) = send(&app, "POST", "/api/demo", None).await;
        assert_eq!((status, &answer["ok"]), (StatusCode::OK, &json!(true)));
        let job_id = answer["job_id"].as_str().unwrap().to_owned();
        let status = wait_job(&app).await;
        assert_eq!(
            (&status["job_id"], &status["status"], &status["status_msg"]),
            (&json!(job_id), &json!("done"), &json!("Completed"))
        );
        assert_eq!(
            (&status["imported"], &status["files_total"], &status["files_done"]),
            (&json!(1803), &json!(1), &json!(1))
        );
        assert_eq!((&status["warnings"], &status["errors"], &status["problems"]), (&json!(0), &json!(0), &json!([])));
        assert_eq!(total_logs(&app).await, 1803);
        let tenants = send(&app, "GET", "/api/tenants", None).await.1;
        let demo = &tenants[0];
        assert_eq!(
            (&demo["id"], &demo["name"], &demo["client_id"], &demo["client_secret"]),
            (&json!("demo"), &json!("Demo"), &json!("demo"), &json!("••••••••"))
        );
        assert!(demo["api_url"].as_str().unwrap().starts_with("demo://"));
        let run = send(&app, "GET", &format!("/api/fetch/runs/{job_id}"), None).await.1;
        assert_eq!(run["trigger"], "demo");
        assert_eq!(run["params"], json!({"tenants": ["demo"], "log_types": ["trace"], "hours": 0}));
        // the second time there is nothing new
        send(&app, "POST", "/api/demo", None).await;
        assert_eq!(wait_job(&app).await["imported"], 0);
        assert_eq!(total_logs(&app).await, 1803);
    }

    #[tokio::test]
    async fn a_fetch_without_parameters_uses_the_defaults_of_the_form() {
        let (_env, app, _fake) = with_tenant(3).await;
        let job_id = start_fetch(&app, json!({})).await;
        wait_job(&app).await;
        let run = send(&app, "GET", &format!("/api/fetch/runs/{job_id}"), None).await.1;
        assert_eq!(run["params"], json!({"tenants": ["all"], "log_types": ["trace", "http"], "hours": 24}));
        assert_eq!(run["trigger"], "manual");
    }

    #[tokio::test]
    async fn an_invalid_fetch_request_is_refused_and_starts_nothing() {
        let (_env, app, fake) = with_tenant(3).await;
        for (body, field) in [
            (json!({"tenants": []}), "tenants"),
            (json!({"log_types": []}), "log_types"),
            (json!({"log_types": ["debug"]}), "log_types"),
            (json!({"hours": -1}), "hours"),
            (json!({"hours": 24 * 365 + 1}), "hours"),
            (json!({"hours": "many"}), "hours"),
        ] {
            let (status, error) = send(&app, "POST", "/api/fetch", Some(body.clone())).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
            assert_eq!(
                (&error["detail"][0]["loc"][0], &error["detail"][0]["loc"][1]),
                (&json!("body"), &json!(field)),
                "{body}"
            );
        }
        let (status, error) = crate::test_support::send_raw(&app, "POST", "/api/fetch", None).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{error}");
        assert_eq!(send(&app, "GET", "/api/fetch/runs", None).await.1, json!([]));
        assert_eq!(fake.requests(), Vec::<String>::new());
        start_fetch(&app, json!({"tenants": ["mock"], "hours": 24 * 365})).await; // a year is the limit
        wait_job(&app).await;
    }

    #[tokio::test]
    async fn while_a_fetch_runs_a_second_one_answers_409_with_the_id_of_the_first() {
        let (_env, app, fake) = with_tenant(3).await;
        fake.set_download_delay(Duration::from_millis(500));
        let first = start_fetch(&app, json!({"tenants": ["mock"], "log_types": ["trace"], "hours": 0})).await;
        let (status, error) =
            send(&app, "POST", "/api/fetch", Some(json!({"tenants": ["mock"], "log_types": ["trace"], "hours": 0})))
                .await;
        assert_eq!(
            (status, error),
            (StatusCode::CONFLICT, json!({"detail": "A fetch is already running.", "job_id": first}))
        );
        assert_eq!(send(&app, "POST", "/api/demo", None).await.0, StatusCode::CONFLICT);
        let (_, _, ready) = call(&app, "GET", "/readyz", &[]).await;
        assert_eq!(json_of(&ready), json!({"ok": true, "fetch_job": "running"}));
        assert_eq!(send(&app, "GET", "/api/fetch/status", None).await.1["status"], "running");
        assert_eq!(wait_job(&app).await["status"], "done");
        let (_, _, ready) = call(&app, "GET", "/readyz", &[]).await;
        assert_eq!(json_of(&ready), json!({"ok": true, "fetch_job": "done"}), "the status of the last job");
    }

    #[tokio::test]
    async fn the_status_is_idle_before_the_first_job() {
        let env = frontend();
        let app = app(&env, &[]).await;
        assert_eq!(send(&app, "GET", "/api/fetch/status", None).await, (StatusCode::OK, json!({"status": "idle"})));
    }

    #[tokio::test]
    async fn cancelling_needs_a_running_job() {
        let (_env, app, fake) = with_tenant(3).await;
        let (status, error) = send(&app, "POST", "/api/fetch/cancel", None).await;
        assert_eq!((status, error), (StatusCode::CONFLICT, json!({"detail": "No fetch is running."})));
        fake.set_download_delay(Duration::from_millis(400));
        let job_id = start_fetch(&app, json!({"tenants": ["mock"], "log_types": ["trace"], "hours": 0})).await;
        let (status, answer) = send(&app, "POST", "/api/fetch/cancel", None).await;
        assert_eq!((status, answer), (StatusCode::OK, json!({"ok": true, "job_id": job_id})));
        let status = wait_job(&app).await;
        assert!(["cancelled", "done"].contains(&status["status"].as_str().unwrap()), "{status}");
    }

    #[tokio::test]
    async fn the_run_history_lists_the_newest_run_first() {
        let (_env, app, _fake) = with_tenant(3).await;
        let first = start_fetch(&app, json!({"tenants": ["mock"], "log_types": ["trace"], "hours": 0})).await;
        wait_job(&app).await;
        let second = start_fetch(&app, json!({"tenants": ["mock"], "log_types": ["trace", "http"], "hours": 12})).await;
        wait_job(&app).await;
        let runs = send(&app, "GET", "/api/fetch/runs", None).await.1;
        let ids: Vec<_> = runs.as_array().unwrap().iter().map(|r| r["id"].clone()).collect();
        assert_eq!(ids, [json!(second), json!(first)]);
        let newest = &runs[0];
        let mut keys: Vec<_> = newest.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "error",
                "errors",
                "files_done",
                "files_total",
                "finished_at",
                "id",
                "params",
                "rows_imported",
                "started_at",
                "status",
                "trigger",
                "warnings"
            ]
        );
        assert_eq!(newest["params"], json!({"tenants": ["mock"], "log_types": ["trace", "http"], "hours": 12}));
        assert!(newest["finished_at"].as_str().unwrap() >= newest["started_at"].as_str().unwrap());
        assert!(newest["started_at"].as_str().unwrap().ends_with("+00:00"));
        assert_eq!(
            (&newest["files_total"], &newest["files_done"], &newest["rows_imported"]),
            (&json!(1), &json!(1), &json!(0))
        );
        assert_eq!(runs[1]["rows_imported"], 3);
        assert_eq!(send(&app, "GET", "/api/fetch/runs?limit=1", None).await.1.as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn the_run_history_limit_is_between_1_and_200() {
        let env = frontend();
        let app = app(&env, &[]).await;
        for bad in ["0", "201", "many", "-1"] {
            let (status, error) = send(&app, "GET", &format!("/api/fetch/runs?limit={bad}"), None).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
            assert_eq!(error["detail"][0]["loc"], json!(["query", "limit"]));
        }
        assert_eq!(send(&app, "GET", "/api/fetch/runs?limit=200", None).await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn an_unknown_run_answers_404() {
        let env = frontend();
        let app = app(&env, &[]).await;
        let (status, error) = send(&app, "GET", "/api/fetch/runs/nope", None).await;
        assert_eq!((status, error), (StatusCode::NOT_FOUND, json!({"detail": "Fetch run not found"})));
    }

    /// The `data:` lines of an event stream as JSON.
    fn events_of(body: &str) -> Vec<Value> {
        body.lines().filter_map(|line| line.strip_prefix("data: ")).map(json_of).collect()
    }

    #[tokio::test]
    async fn the_event_stream_follows_a_running_job_to_its_end() {
        let (_env, app, fake) = with_tenant(5).await;
        fake.set_download_delay(Duration::from_millis(400));
        start_fetch(&app, json!({"tenants": ["mock"], "log_types": ["trace"], "hours": 0})).await;
        let (status, headers, body) = call(&app, "GET", "/api/fetch/stream", &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert!(headers[header::CONTENT_TYPE].to_str().unwrap().starts_with("text/event-stream"));
        assert_eq!(headers[header::CACHE_CONTROL], "no-cache");
        assert_eq!(headers["x-accel-buffering"], "no");
        let events = events_of(&body);
        assert_eq!((&events[0]["type"], &events[0]["status"]), (&json!("snapshot"), &json!("running")));
        let kinds: Vec<_> = events.iter().map(|e| e["type"].as_str().unwrap()).collect();
        assert!(kinds.contains(&"files_found") && kinds.contains(&"progress"), "{kinds:?}");
        let last = events.last().unwrap();
        assert_eq!(
            (&last["type"], &last["imported"], &last["warnings"], &last["errors"]),
            (&json!("done"), &json!(5), &json!(0), &json!(0))
        );
        assert_eq!(last["parts"][0]["status"], "done");
        let progress = events.iter().find(|e| e["type"] == "progress").unwrap();
        assert_eq!(
            (&progress["file"], &progress["new_rows"], &progress["total"]),
            (&json!("trace_a.log"), &json!(5), &json!(1))
        );
    }

    #[tokio::test]
    async fn the_event_stream_of_a_finished_job_is_its_snapshot_and_without_a_job_it_is_idle() {
        let (_env, app, _fake) = with_tenant(2).await;
        let (_, _, body) = call(&app, "GET", "/api/fetch/stream", &[]).await;
        assert_eq!(events_of(&body), [json!({"type": "idle"})]);
        start_fetch(&app, json!({"tenants": ["mock"], "log_types": ["trace"], "hours": 0})).await;
        wait_job(&app).await;
        let (_, _, body) = call(&app, "GET", "/api/fetch/stream", &[]).await;
        let events = events_of(&body);
        assert_eq!(events.len(), 1);
        assert_eq!(
            (&events[0]["type"], &events[0]["status"], &events[0]["imported"]),
            (&json!("snapshot"), &json!("done"), &json!(2))
        );
    }

    #[tokio::test]
    async fn a_stream_that_has_nothing_to_say_sends_a_comment_to_stay_open() {
        let quiet = stream::once(async {
            tokio::time::sleep(Duration::from_millis(300)).await;
            json!({"type": "done"})
        })
        .boxed();
        let response = sse(quiet, Duration::from_millis(50));
        let bytes = http_body_util::BodyExt::collect(response.into_body()).await.unwrap().to_bytes();
        let text = String::from_utf8(bytes.to_vec()).unwrap();
        assert!(text.contains(": keepalive\n\n"), "{text:?}");
        assert!(text.ends_with("data: {\"type\": \"done\"}\n\n"), "{text:?}");
    }

    #[test]
    fn events_are_written_the_way_pythons_json_dumps_writes_them() {
        assert_eq!(python_json(&json!({"type": "idle"})), r#"{"type": "idle"}"#);
        assert_eq!(
            python_json(&json!({"a": [1, 2.5, true, null], "b": {"c": "d"}, "e": [], "f": {}})),
            r#"{"a": [1, 2.5, true, null], "b": {"c": "d"}, "e": [], "f": {}}"#
        );
        assert_eq!(
            python_json(&json!("quote \" backslash \\ \n \r \t \u{8} \u{c} \u{1} \u{7f}")),
            r#""quote \" backslash \\ \n \r \t \b \f \u0001 \u007f""#
        );
        assert_eq!(python_json(&json!("é ü 日本 😀")), r#""\u00e9 \u00fc \u65e5\u672c \ud83d\ude00""#);
        assert_eq!(python_json(&json!({"é": 1})), r#"{"\u00e9": 1}"#);
        let value = json!({"msg": "Couldn't list: é", "n": [1, {"x": [2]}]});
        assert_eq!(serde_json::from_str::<Value>(&python_json(&value)).unwrap(), value, "it stays JSON");
    }

    #[tokio::test]
    async fn the_default_of_the_fetch_form_is_saved_and_read() {
        let env = frontend();
        let app = app(&env, &[]).await;
        assert_eq!(send(&app, "GET", "/api/fetch/default-config", None).await, (StatusCode::OK, json!(null)));
        let saved = json!({"tenants": ["a", "b"], "log_types": ["http"], "hours": 6});
        assert_eq!(
            send(&app, "PUT", "/api/fetch/default-config", Some(saved.clone())).await,
            (StatusCode::OK, json!({"ok": true}))
        );
        assert_eq!(send(&app, "GET", "/api/fetch/default-config", None).await.1, saved);
        let again = json!({"tenants": ["all"], "log_types": ["trace", "http"], "hours": 0});
        send(&app, "PUT", "/api/fetch/default-config", Some(again.clone())).await;
        assert_eq!(send(&app, "GET", "/api/fetch/default-config", None).await.1, again);
    }

    #[tokio::test]
    async fn the_default_has_defaults_of_its_own_and_invalid_ones_are_refused() {
        let env = frontend();
        let app = app(&env, &[]).await;
        assert_eq!(send(&app, "PUT", "/api/fetch/default-config", Some(json!({}))).await.0, StatusCode::OK);
        let expected = json!({"tenants": ["all"], "log_types": ["trace", "http"], "hours": 24});
        assert_eq!(send(&app, "GET", "/api/fetch/default-config", None).await.1, expected);
        let (status, error) =
            send(&app, "PUT", "/api/fetch/default-config", Some(json!({"hours": -1, "tenants": []}))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(error["detail"].as_array().unwrap().len(), 2);
        assert_eq!(
            send(&app, "GET", "/api/fetch/default-config", None).await.1,
            expected,
            "the saved one is unchanged"
        );
    }

    #[tokio::test]
    async fn a_stored_default_that_is_not_json_answers_500() {
        let env = frontend();
        let state = env.state(&[]).await;
        state.db.write(|c| crate::repo::settings::set(c, "default_fetch_config", "{broken")).await.unwrap();
        let app = crate::router(state);
        let (status, error) = send(&app, "GET", "/api/fetch/default-config", None).await;
        assert_eq!((status, error), (StatusCode::INTERNAL_SERVER_ERROR, json!({"detail": "Internal server error"})));
    }
}
