//! `/api/schedules`: recurring fetches (`backend/app/api/schedules.py`).

use super::fetch::start_error;
use crate::AppState;
use crate::error::ApiError;
use crate::moment;
use crate::repo::schedules::{self, Definition};
use crate::repo::{fetch_runs, tenants};
use crate::validation::Body;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Map, Value, json};
use uuid::Uuid;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/schedules", get(list).post(create))
        .route("/api/schedules/{schedule_id}", axum::routing::put(update).delete(remove))
        .route("/api/schedules/{schedule_id}/run", post(run))
}

fn not_found() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "Schedule not found")
}

/// What the list shows of the newest run a schedule started.
const RUN_FIELDS: [&str; 9] =
    ["id", "status", "started_at", "finished_at", "files_total", "rows_imported", "warnings", "errors", "error"];

/// The tenant and log type combinations of a run. The history keeps the tenants that were asked for; for "all" the
/// tenants there are now are counted.
fn parts(params: &Value, tenant_count: usize) -> usize {
    let count = |key: &str| params.get(key).and_then(Value::as_array).map_or(0, Vec::len);
    let all = params["tenants"].as_array().is_some_and(|tenants| tenants.iter().any(|t| t == "all"));
    (if all { tenant_count } else { count("tenants") }) * count("log_types")
}

fn last_run(run: &Value, tenant_count: usize) -> Value {
    let mut shown: Map<String, Value> = RUN_FIELDS.iter().map(|key| ((*key).to_owned(), run[*key].clone())).collect();
    shown.insert("parts".into(), json!(parts(&run["params"], tenant_count)));
    Value::Object(shown)
}

/// The schedules with `next_run_at` (null while disabled) and `last_run`, the newest fetch they started (scheduled or
/// "run now", null if none is recorded): status (running, done, error, cancelled, interrupted), times, counters, the
/// last error and `parts`, its tenant and log type combinations (`errors` of them failed).
async fn list(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let (all, runs, tenant_count) = state
        .db
        .read(|conn| {
            let all = schedules::list(conn)?;
            let triggers: Vec<String> = all.iter().map(|s| format!("schedule:{}", s.id)).collect();
            let runs = fetch_runs::latest_by_trigger(conn, &triggers)?;
            let tenant_count = if runs.is_empty() { 0 } else { tenants::list(conn)?.len() };
            Ok((all, runs, tenant_count))
        })
        .await?;
    let next_runs = state.schedules.next_runs();
    let shown = all.iter().map(|schedule| {
        let mut shown = schedule.to_json();
        // Only an enabled schedule has a next run; the timetable may not know yet that it was disabled.
        let next = next_runs.get(&schedule.id).filter(|_| schedule.definition.enabled);
        shown["next_run_at"] = next.map_or(Value::Null, |at| Value::from(moment::iso_utc(*at)));
        shown["last_run"] =
            runs.get(&format!("schedule:{}", schedule.id)).map_or(Value::Null, |run| last_run(run, tenant_count));
        shown
    });
    Ok(Json(shown.collect()))
}

async fn create(
    State(state): State<AppState>,
    Body(definition): Body<Definition>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    let id = Uuid::new_v4().to_string();
    let stored = id.clone();
    state.db.write(move |conn| schedules::create(conn, &stored, &definition)).await?;
    state.schedules.reload().await?;
    Ok((StatusCode::CREATED, Json(json!({ "ok": true, "id": id }))))
}

async fn update(
    State(state): State<AppState>,
    Path(schedule_id): Path<String>,
    Body(definition): Body<Definition>,
) -> Result<Json<Value>, ApiError> {
    let found = state.db.write(move |conn| schedules::update(conn, &schedule_id, &definition)).await?;
    if !found {
        return Err(not_found());
    }
    state.schedules.reload().await?;
    Ok(Json(json!({ "ok": true })))
}

/// Starts a schedule's fetch now (also a disabled one), without changing when it runs next. 409 with the running
/// job's id if a fetch is already running.
async fn run(State(state): State<AppState>, Path(schedule_id): Path<String>) -> Result<Json<Value>, ApiError> {
    let job = state.schedules.run_now(&schedule_id).await.map_err(start_error)?.ok_or_else(not_found)?;
    Ok(Json(json!({ "ok": true, "job_id": job.id })))
}

async fn remove(State(state): State<AppState>, Path(schedule_id): Path<String>) -> Result<Json<Value>, ApiError> {
    let found = state.db.write(move |conn| schedules::delete(conn, &schedule_id)).await?;
    if !found {
        return Err(not_found());
    }
    state.schedules.reload().await?;
    Ok(Json(json!({ "ok": true })))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpi::fake::{FakeCpi, FakeFile};
    use crate::test_support::{Env, frontend, send};
    use axum::Router;
    use std::time::{Duration, Instant};

    /// The app, with the schedules loaded and running (what `serve` does).
    async fn running(env: &Env) -> (AppState, Router) {
        let state = env.state(&[]).await;
        state.schedules.start().await.unwrap();
        let app = crate::router(state.clone());
        (state, app)
    }

    fn body(overrides: Value) -> Value {
        let mut body = json!({"name": "nightly", "enabled": false});
        body.as_object_mut().unwrap().extend(overrides.as_object().unwrap().clone());
        body
    }

    async fn create_one(app: &Router, overrides: Value) -> String {
        let (status, answer) = send(app, "POST", "/api/schedules", Some(body(overrides))).await;
        assert_eq!((status, &answer["ok"]), (StatusCode::CREATED, &json!(true)), "{answer}");
        answer["id"].as_str().unwrap().to_owned()
    }

    async fn find(app: &Router, id: &str) -> Value {
        let listed = send(app, "GET", "/api/schedules", None).await.1;
        listed.as_array().unwrap().iter().find(|s| s["id"] == id).unwrap().clone()
    }

    /// A tenant `mock` that points to a fake CPI with one trace file.
    async fn with_tenant(app: &Router) -> FakeCpi {
        let fake = FakeCpi::start().await.unwrap();
        let line = "2026-03-02 14:00:00#+0000#INFO#com.example.Logger#anonymous#Camel (Demo_Flow) thread 1 - timer://Demo_Flow#com.example.category#na#na#na#na#message#-#192.0.2.10#1";
        fake.add("trace_a.log", FakeFile::lines(&[line.to_owned()]));
        let tenant = json!({
            "id": "mock", "name": "Mock", "api_url": fake.url(), "oauth_url": fake.oauth_url(),
            "client_id": "client", "client_secret": "secret",
        });
        assert_eq!(send(app, "POST", "/api/tenants", Some(tenant)).await.0, StatusCode::CREATED);
        fake
    }

    async fn latest_run(app: &Router, id: &str) -> Option<Value> {
        let runs = send(app, "GET", "/api/fetch/runs", None).await.1;
        runs.as_array().unwrap().iter().find(|r| r["trigger"] == format!("schedule:{id}")).cloned()
    }

    async fn wait_for_run(app: &Router, id: &str) -> Value {
        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(run) = latest_run(app, id).await.filter(|run| run["status"] != "running") {
                return run;
            }
            assert!(Instant::now() < deadline, "schedule {id} did not run");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    #[tokio::test]
    async fn a_schedule_is_created_with_defaults_and_listed_in_a_fixed_shape() {
        let env = frontend();
        let (_, app) = running(&env).await;
        let (status, created) =
            send(&app, "POST", "/api/schedules", Some(json!({"name": "d", "enabled": false}))).await;
        assert_eq!(status, StatusCode::CREATED);
        let id = created["id"].as_str().unwrap();
        assert_eq!(created, json!({"ok": true, "id": id}));
        assert_eq!(Uuid::parse_str(id).unwrap().get_version_num(), 4);

        let mut shown = find(&app, id).await;
        let created_at = shown.as_object_mut().unwrap().remove("created_at").unwrap();
        assert!(created_at.as_str().is_some_and(|t| !t.is_empty()));
        assert_eq!(
            shown,
            json!({
                "id": id, "name": "d", "tenants": ["all"], "log_types": ["trace", "http"], "hours": 1,
                "interval_minutes": 15, "enabled": false, "last_run_at": null, "next_run_at": null, "last_run": null,
            })
        );
    }

    #[tokio::test]
    async fn schedules_are_listed_in_the_order_they_were_created() {
        let env = frontend();
        let (_, app) = running(&env).await;
        let mut ids = Vec::new();
        for name in ["one", "two", "three"] {
            ids.push(create_one(&app, json!({"name": name})).await);
        }
        let listed = send(&app, "GET", "/api/schedules", None).await.1;
        let listed: Vec<_> = listed.as_array().unwrap().iter().map(|s| s["id"].as_str().unwrap().to_owned()).collect();
        assert_eq!(listed, ids);
    }

    #[tokio::test]
    async fn an_invalid_schedule_is_refused_with_the_field_that_is_wrong() {
        let env = frontend();
        let (_, app) = running(&env).await;
        for (overrides, field) in [
            (json!({"name": ""}), "name"),
            (json!({"tenants": []}), "tenants"),
            (json!({"log_types": ["debug"]}), "log_types"),
            (json!({"hours": -1}), "hours"),
            (json!({"interval_minutes": 4}), "interval_minutes"),
            (json!({"enabled": "maybe"}), "enabled"),
        ] {
            let (status, answer) = send(&app, "POST", "/api/schedules", Some(body(overrides.clone()))).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{overrides}");
            let loc = answer["detail"][0]["loc"].as_array().unwrap();
            assert_eq!(loc[..2], [json!("body"), json!(field)], "{answer}");
        }
        let (status, answer) = send(&app, "POST", "/api/schedules", Some(json!({}))).await;
        assert_eq!((status, &answer["detail"][0]["loc"]), (StatusCode::UNPROCESSABLE_ENTITY, &json!(["body", "name"])));
        assert_eq!(send(&app, "GET", "/api/schedules", None).await.1, json!([]));
    }

    #[tokio::test]
    async fn a_schedule_is_updated_validated_and_deleted() {
        let env = frontend();
        let (_, app) = running(&env).await;
        let id = create_one(&app, json!({})).await;
        let update = json!({
            "name": "hourly", "tenants": ["x"], "log_types": ["trace"], "hours": 3, "interval_minutes": 60,
            "enabled": false,
        });
        let (status, answer) = send(&app, "PUT", &format!("/api/schedules/{id}"), Some(update)).await;
        assert_eq!((status, answer), (StatusCode::OK, json!({"ok": true})));
        let shown = find(&app, &id).await;
        assert_eq!(
            (&shown["name"], &shown["tenants"], &shown["log_types"]),
            (&json!("hourly"), &json!(["x"]), &json!(["trace"]))
        );
        assert_eq!((&shown["hours"], &shown["interval_minutes"]), (&json!(3), &json!(60)));

        let (status, answer) =
            send(&app, "PUT", &format!("/api/schedules/{id}"), Some(body(json!({"interval_minutes": 1})))).await;
        assert_eq!(
            (status, &answer["detail"][0]["loc"]),
            (StatusCode::UNPROCESSABLE_ENTITY, &json!(["body", "interval_minutes"]))
        );
        let unknown = send(&app, "PUT", "/api/schedules/nope", Some(body(json!({})))).await;
        assert_eq!(unknown, (StatusCode::NOT_FOUND, json!({"detail": "Schedule not found"})));

        let (status, answer) = send(&app, "DELETE", &format!("/api/schedules/{id}"), None).await;
        assert_eq!((status, answer), (StatusCode::OK, json!({"ok": true})));
        let gone = send(&app, "DELETE", &format!("/api/schedules/{id}"), None).await;
        assert_eq!(gone, (StatusCode::NOT_FOUND, json!({"detail": "Schedule not found"})));
        assert_eq!(send(&app, "GET", "/api/schedules", None).await.1, json!([]));
    }

    #[tokio::test]
    async fn changes_reach_the_timetable_before_the_answer() {
        let env = frontend();
        let (state, app) = running(&env).await;
        let id = create_one(&app, json!({"tenants": ["all"], "interval_minutes": 500, "enabled": true})).await;
        assert!(state.schedules.next_runs().contains_key(&id));
        wait_for_run(&app, &id).await; // it ran at once (and failed: there is no tenant)
        let next = find(&app, &id).await["next_run_at"].as_str().unwrap().to_owned();
        assert!(next.ends_with("+00:00"), "{next}");

        let off = body(json!({"tenants": ["all"], "interval_minutes": 500, "enabled": false}));
        send(&app, "PUT", &format!("/api/schedules/{id}"), Some(off)).await;
        assert!(state.schedules.next_runs().is_empty());
        assert_eq!(find(&app, &id).await["next_run_at"], Value::Null);

        let on = body(json!({"tenants": ["all"], "interval_minutes": 500, "enabled": true}));
        send(&app, "PUT", &format!("/api/schedules/{id}"), Some(on)).await;
        assert!(state.schedules.next_runs().contains_key(&id));
        send(&app, "DELETE", &format!("/api/schedules/{id}"), None).await;
        assert!(state.schedules.next_runs().is_empty());
    }

    #[tokio::test]
    async fn a_schedule_that_is_disabled_has_no_next_run_even_before_the_timetable_knows() {
        let env = frontend();
        let (state, app) = running(&env).await;
        let id = create_one(&app, json!({"tenants": ["all"], "interval_minutes": 500, "enabled": true})).await;
        assert!(state.schedules.next_runs().contains_key(&id));
        state
            .db
            .write(move |conn| {
                let stored = schedules::get(conn, &id)?.unwrap().definition;
                schedules::update(conn, &id, &Definition { enabled: false, ..stored })
            })
            .await
            .unwrap();
        // The database says disabled, the timetable (not reloaded) still has the schedule.
        assert_eq!(state.schedules.next_runs().len(), 1);
        let listed = send(&app, "GET", "/api/schedules", None).await.1;
        assert_eq!(listed[0]["enabled"], json!(false));
        assert_eq!(listed[0]["next_run_at"], Value::Null);
    }

    #[tokio::test]
    async fn a_new_enabled_schedule_runs_at_once_and_shows_its_last_and_next_run() {
        let env = frontend();
        let (_, app) = running(&env).await;
        let _fake = with_tenant(&app).await;
        let id = create_one(
            &app,
            json!({"tenants": ["mock"], "log_types": ["trace", "http"], "hours": 0, "interval_minutes": 30, "enabled": true}),
        )
        .await;
        let run = wait_for_run(&app, &id).await;
        assert_eq!((&run["status"], &run["rows_imported"]), (&json!("done"), &json!(1)));
        let deadline = Instant::now() + Duration::from_secs(20);
        while find(&app, &id).await["last_run_at"].is_null() {
            assert!(Instant::now() < deadline, "the success is not recorded");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let shown = find(&app, &id).await;
        let last = &shown["last_run"];
        assert_eq!(last["id"], run["id"]);
        assert_eq!(
            (&last["status"], &last["rows_imported"], &last["files_total"], &last["parts"]),
            (&json!("done"), &json!(1), &json!(1), &json!(2))
        );
        assert_eq!((&last["warnings"], &last["errors"], &last["error"]), (&json!(0), &json!(0), &Value::Null));
        let mut keys: Vec<_> = last.as_object().unwrap().keys().cloned().collect();
        keys.sort();
        assert_eq!(
            keys,
            [
                "error",
                "errors",
                "files_total",
                "finished_at",
                "id",
                "parts",
                "rows_imported",
                "started_at",
                "status",
                "warnings"
            ]
        );
        let last_run_at = shown["last_run_at"].as_str().unwrap();
        assert!(last_run_at.ends_with("+00"), "{last_run_at}: written like the database wrote it");
        assert!(shown["next_run_at"].as_str().is_some_and(|t| t.ends_with("+00:00")), "{shown}");
    }

    #[tokio::test]
    async fn the_parts_of_a_run_of_all_tenants_are_counted_for_the_tenants_there_are() {
        let env = frontend();
        let (_, app) = running(&env).await;
        let fake = with_tenant(&app).await;
        for id in ["b", "c"] {
            let tenant = json!({
                "id": id, "name": id, "api_url": fake.url(), "oauth_url": fake.oauth_url(),
                "client_id": "client", "client_secret": "secret",
            });
            send(&app, "POST", "/api/tenants", Some(tenant)).await;
        }
        let id =
            create_one(&app, json!({"tenants": ["all"], "hours": 0, "interval_minutes": 500, "enabled": true})).await;
        wait_for_run(&app, &id).await;
        assert_eq!(find(&app, &id).await["last_run"]["parts"], 6);
    }

    #[tokio::test]
    async fn a_run_that_fails_is_shown_and_is_not_a_last_run() {
        let env = frontend();
        let (_, app) = running(&env).await;
        let id = create_one(&app, json!({"tenants": ["all"], "interval_minutes": 500, "enabled": true})).await;
        let run = wait_for_run(&app, &id).await;
        assert_eq!((&run["status"], &run["error"]), (&json!("error"), &json!("No tenants configured.")));
        tokio::time::sleep(Duration::from_millis(200)).await;
        let shown = find(&app, &id).await;
        assert_eq!(shown["last_run_at"], Value::Null);
        assert_eq!((&shown["last_run"]["status"], &shown["last_run"]["parts"]), (&json!("error"), &json!(0)));
    }

    #[tokio::test]
    async fn a_schedule_is_run_now_also_when_disabled_without_enabling_it() {
        let env = frontend();
        let (_, app) = running(&env).await;
        let _fake = with_tenant(&app).await;
        let id = create_one(&app, json!({"tenants": ["mock"], "log_types": ["trace"], "hours": 0})).await;
        let (status, answer) = send(&app, "POST", &format!("/api/schedules/{id}/run"), None).await;
        assert_eq!((status, &answer["ok"]), (StatusCode::OK, &json!(true)), "{answer}");
        let run = wait_for_run(&app, &id).await;
        assert_eq!(run["id"], answer["job_id"]);
        assert_eq!((&run["status"], &run["rows_imported"]), (&json!("done"), &json!(1)));
        assert_eq!(find(&app, &id).await["next_run_at"], Value::Null);
    }

    #[tokio::test]
    async fn run_now_of_an_unknown_schedule_is_404() {
        let env = frontend();
        let (_, app) = running(&env).await;
        let answer = send(&app, "POST", "/api/schedules/nope/run", None).await;
        assert_eq!(answer, (StatusCode::NOT_FOUND, json!({"detail": "Schedule not found"})));
    }

    #[tokio::test]
    async fn run_now_is_refused_with_the_running_job_while_a_fetch_runs() {
        let env = frontend();
        let (_, app) = running(&env).await;
        let fake = with_tenant(&app).await;
        fake.set_download_delay(Duration::from_secs(60));
        let id = create_one(&app, json!({"tenants": ["mock"], "log_types": ["trace"], "hours": 0})).await;
        let (_, started) =
            send(&app, "POST", "/api/fetch", Some(json!({"tenants": ["mock"], "log_types": ["trace"]}))).await;
        let (status, answer) = send(&app, "POST", &format!("/api/schedules/{id}/run"), None).await;
        assert_eq!(
            (status, answer),
            (StatusCode::CONFLICT, json!({"detail": "A fetch is already running.", "job_id": started["job_id"]}))
        );
        send(&app, "POST", "/api/fetch/cancel", None).await;
        fake.set_download_delay(Duration::ZERO);
    }

    #[tokio::test]
    async fn deleting_a_tenant_changes_the_schedules_and_their_timing() {
        let env = frontend();
        let (state, app) = running(&env).await;
        for id in ["one", "two"] {
            let tenant = json!({
                "id": id, "name": id, "api_url": "https://x.example/api/v1", "oauth_url": "https://x.example/t",
                "client_id": "c", "client_secret": "s",
            });
            send(&app, "POST", "/api/tenants", Some(tenant)).await;
        }
        let both = create_one(&app, json!({"tenants": ["one", "two"], "interval_minutes": 500, "enabled": true})).await;
        let only = create_one(&app, json!({"tenants": ["one"], "interval_minutes": 500, "enabled": true})).await;
        let (status, answer) = send(&app, "DELETE", "/api/tenants/one", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!((&answer["schedules_changed"], &answer["schedules_deleted"]), (&json!(1), &json!(1)));
        let next = state.schedules.next_runs();
        assert!(next.contains_key(&both) && !next.contains_key(&only), "{next:?}");
        assert_eq!(find(&app, &both).await["tenants"], json!(["two"]));
    }
}
