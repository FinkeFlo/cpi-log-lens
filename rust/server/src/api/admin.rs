//! Database administration: size and entry count, clear, delete old entries, backups (`backend/app/api/admin.py`).

use crate::AppState;
use crate::error::ApiError;
use crate::moment;
use crate::repo::logs;
use crate::schemas::CleanupRequest;
use crate::services::backup;
use crate::validation::Body;
use axum::extract::State;
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/db/info", get(info))
        .route("/api/db/clear", post(clear))
        .route("/api/db/cleanup", post(cleanup))
        .route("/api/db/backup", post(create_backup))
        .route("/api/db/backups", get(backups))
}

async fn info(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    Ok(Json(logs::get_db_info(&state.db, state.settings.db_path.clone()).await?))
}

async fn clear(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    logs::clear_db(&state.db).await?;
    state.stats.invalidate();
    Ok(Json(json!({ "ok": true })))
}

/// Deletes log entries older than N days, optionally of one tenant.
async fn cleanup(State(state): State<AppState>, Body(request): Body<CleanupRequest>) -> Result<Json<Value>, ApiError> {
    let result = logs::cleanup_old_logs(&state.db, request.older_than_days, request.tenant, moment::now()).await?;
    state.stats.invalidate();
    let mut answer = json!({ "ok": true });
    if let (Some(answer), Value::Object(result)) = (answer.as_object_mut(), result) {
        answer.extend(result);
    }
    Ok(Json(answer))
}

/// Writes a copy of the database into the backup directory.
async fn create_backup(State(state): State<AppState>) -> Result<(StatusCode, Json<Value>), ApiError> {
    if state.fetch.is_running() {
        return Err(ApiError::new(StatusCode::CONFLICT, "A fetch is running; start the backup when it has finished."));
    }
    Ok((StatusCode::CREATED, Json(backup::create_backup(&state).await?)))
}

async fn backups(State(state): State<AppState>) -> Json<Value> {
    Json(Value::Array(backup::list_backups(&state.settings)))
}

#[cfg(test)]
mod tests {
    use crate::AppState;
    use crate::moment;
    use crate::test_support::{frontend, seed_logs, send};
    use axum::http::StatusCode;
    use serde_json::{Value, json};

    fn days_ago(days: i64) -> String {
        moment::iso_space(moment::now() - time::Duration::days(days))
    }

    async fn seeded(extra: &[(&str, &str)]) -> (crate::test_support::Env, axum::Router, AppState) {
        let env = frontend();
        let state = env.state(extra).await;
        let rows = [("one", 40, "forty one"), ("two", 40, "forty two"), ("one", 10, "ten"), ("one", 0, "now")];
        let rows = rows
            .iter()
            .map(|(tenant, days, message)| {
                ((*tenant).into(), days_ago(*days), "INFO".into(), None, "l".into(), (*message).into())
            })
            .collect();
        seed_logs(&state.db, rows).await;
        let app = crate::router(state.clone());
        (env, app, state)
    }

    async fn messages(app: &axum::Router) -> Vec<String> {
        let (_, page) = send(app, "GET", "/api/logs?page_size=100&date_from=2000-01-01", None).await;
        let mut found: Vec<String> =
            page["items"].as_array().unwrap().iter().map(|e| e["message"].as_str().unwrap().to_owned()).collect();
        found.sort();
        found
    }

    #[tokio::test]
    async fn the_database_info_names_the_file_and_what_is_in_it() {
        let (env, app, _state) = seeded(&[]).await;
        let (status, info) = send(&app, "GET", "/api/db/info", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(info["path"], env.path("data/cpi.duckdb"));
        assert_eq!((info["entries"].clone(), info["tenants"].clone()), (json!(4), json!(0)));
        let size = info["size_bytes"].as_u64().unwrap();
        assert!(size > 0 && info["size_mb"].as_f64().unwrap() >= 0.0);
        assert!(info["schema_version"].as_i64().unwrap() >= 1);
    }

    #[tokio::test]
    async fn clearing_deletes_entries_and_history_but_keeps_tenants() {
        let (_env, app, state) = seeded(&[]).await;
        let tenant = json!({"id": "t", "name": "T", "api_url": "https://x.example/api/v1", "oauth_url": "https://x.example/t",
            "client_id": "c", "client_secret": "s"});
        send(&app, "POST", "/api/tenants", Some(tenant)).await;
        state
            .db
            .write(|c| {
                c.execute_batch(
                    "INSERT INTO file_imports (tenant, log_type, filename, lines, size) VALUES ('t', 'trace', 'a.log', 3, 9);
                     INSERT INTO fetch_runs (id, trigger, params, status, started_at) VALUES ('r', 'manual', '{}', 'done', now());",
                )
            })
            .await
            .unwrap();
        let (status, answer) = send(&app, "POST", "/api/db/clear", None).await;
        assert_eq!((status, answer), (StatusCode::OK, json!({"ok": true})));
        assert_eq!(messages(&app).await, Vec::<String>::new());
        let count = |table: &'static str| {
            let state = state.clone();
            async move {
                state
                    .db
                    .read(move |c| c.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get::<_, i64>(0)))
                    .await
                    .unwrap()
            }
        };
        assert_eq!((count("file_imports").await, count("fetch_runs").await, count("tenants").await), (0, 0, 1));
        assert_eq!(send(&app, "POST", "/api/db/clear", None).await.1, json!({"ok": true}), "an empty database is fine");
    }

    #[tokio::test]
    async fn old_entries_are_deleted_by_age_and_optionally_by_tenant() {
        let (_env, app, _state) = seeded(&[]).await;
        let cleanup = |body: Value| {
            let app = app.clone();
            async move { send(&app, "POST", "/api/db/cleanup", Some(body)).await }
        };
        assert_eq!(cleanup(json!({"older_than_days": 60})).await.1, json!({"ok": true, "deleted": 0, "remaining": 4}));
        let (status, answer) = cleanup(json!({"older_than_days": 30, "tenant": "one"})).await;
        assert_eq!((status, answer), (StatusCode::OK, json!({"ok": true, "deleted": 1, "remaining": 3})));
        assert_eq!(messages(&app).await, ["forty two", "now", "ten"]);
        assert_eq!(
            cleanup(json!({"older_than_days": 5, "tenant": "all"})).await.1,
            json!({"ok": true, "deleted": 2, "remaining": 1})
        );
        assert_eq!(messages(&app).await, ["now"]);
    }

    #[tokio::test]
    async fn a_cleanup_needs_an_age_between_1_and_36500_days() {
        let (_env, app, _state) = seeded(&[]).await;
        for body in [
            json!({}),
            json!({"older_than_days": 0}),
            json!({"older_than_days": -1}),
            json!({"older_than_days": 36501}),
            json!({"older_than_days": "x"}),
        ] {
            let (status, answer) = send(&app, "POST", "/api/db/cleanup", Some(body)).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!(answer["detail"][0]["loc"], json!(["body", "older_than_days"]));
        }
        assert_eq!(send(&app, "POST", "/api/db/cleanup", Some(json!({}))).await.1["detail"][0]["type"], "missing");
        assert_eq!(messages(&app).await.len(), 4, "nothing was deleted");
    }

    #[tokio::test]
    async fn clearing_and_cleaning_up_drop_the_cached_statistics() {
        let (_env, app, state) = seeded(&[("STATS_CACHE_SECONDS", "600")]).await;
        assert_eq!(send(&app, "GET", "/api/stats", None).await.1["total"], 4);
        send(&app, "POST", "/api/db/cleanup", Some(json!({"older_than_days": 5}))).await;
        assert_eq!(send(&app, "GET", "/api/stats", None).await.1["total"], 1);
        send(&app, "POST", "/api/db/clear", None).await;
        assert_eq!(send(&app, "GET", "/api/stats", None).await.1["total"], 0);
        state.db.close(std::time::Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn a_backup_is_written_listed_and_is_a_database_that_opens() {
        let (env, app, state) = seeded(&[]).await;
        assert_eq!(send(&app, "GET", "/api/db/backups", None).await.1, json!([]));
        let (status, backup) = send(&app, "POST", "/api/db/backup", None).await;
        assert_eq!(status, StatusCode::CREATED);
        let path = backup["path"].as_str().unwrap().to_owned();
        let file = std::path::Path::new(&path);
        let name = file.file_name().unwrap().to_str().unwrap().to_owned();
        assert_eq!(file.parent().unwrap(), env.dir.path().join("data").join("backups"), "{path}");
        assert!(
            name.starts_with("cpi-") && name.ends_with(".duckdb") && name.len() == "cpi-20260101-000000.duckdb".len(),
            "{name}"
        );
        assert_eq!(backup["size_bytes"].as_u64(), Some(std::fs::metadata(&path).unwrap().len()));
        assert!(backup["duration_s"].is_number());
        std::fs::write(std::path::Path::new(&env.path("data/backups")).join("notes.txt"), "not a backup").unwrap();
        let (_, listed) = send(&app, "GET", "/api/db/backups", None).await;
        let listed = listed.as_array().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(
            (listed[0]["name"].clone(), listed[0]["size_bytes"].clone()),
            (json!(name), backup["size_bytes"].clone())
        );
        let created = listed[0]["created_at"].as_str().unwrap();
        assert!(created.len() == 25 && created.ends_with("+00:00") && &created[10..11] == "T", "{created}");
        state.db.close(std::time::Duration::from_secs(1)).await;
        // the copy starts as a database of its own, with all the entries
        let copy = tempfile::tempdir().unwrap();
        let file = copy.path().join("cpi.duckdb");
        std::fs::copy(&path, &file).unwrap();
        let env2 = frontend();
        let restored = env2.state(&[("DB_PATH", file.to_str().unwrap())]).await;
        let (_, info) = send(&crate::router(restored), "GET", "/api/db/info", None).await;
        assert_eq!(info["entries"], 4);
    }

    #[tokio::test]
    async fn backups_are_listed_newest_first() {
        let (env, app, _state) = seeded(&[]).await;
        let directory = std::path::PathBuf::from(env.path("data/backups"));
        std::fs::create_dir_all(&directory).unwrap();
        for (name, age) in [("cpi-a.duckdb", 300), ("cpi-b.duckdb", 100), ("cpi-c.duckdb", 200)] {
            let file = std::fs::File::create(directory.join(name)).unwrap();
            file.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(age)).unwrap();
        }
        std::fs::create_dir(directory.join("folder.duckdb")).unwrap();
        let (_, listed) = send(&app, "GET", "/api/db/backups", None).await;
        let names: Vec<_> = listed.as_array().unwrap().iter().map(|b| b["name"].as_str().unwrap().to_owned()).collect();
        assert_eq!(names, ["cpi-b.duckdb", "cpi-c.duckdb", "cpi-a.duckdb"]);
    }

    #[tokio::test]
    async fn a_backup_is_refused_while_a_fetch_runs() {
        use crate::cpi::fake::FakeCpi;
        use crate::repo::tenants::{self, Details};
        use crate::schemas::DefaultFetchConfig;
        let (_env, app, state) = seeded(&[]).await;
        let fake = FakeCpi::with_sample().await.unwrap();
        fake.set_download_delay(std::time::Duration::from_secs(30));
        let details = Details {
            name: "T".into(),
            api_url: fake.url().into(),
            oauth_url: fake.oauth_url(),
            client_id: "c".into(),
            client_secret: "s".into(),
        };
        state.db.write(move |conn| tenants::upsert(conn, "t", &details)).await.unwrap();
        let params = DefaultFetchConfig { tenants: vec!["t".into()], log_types: vec!["trace".into()], hours: 0 };
        state.fetch.start(params, "manual").await.unwrap();
        let (status, answer) = send(&app, "POST", "/api/db/backup", None).await;
        assert_eq!(
            (status, answer),
            (StatusCode::CONFLICT, json!({"detail": "A fetch is running; start the backup when it has finished."}))
        );
        state.fetch.shutdown().await;
        assert_eq!(send(&app, "POST", "/api/db/backup", None).await.0, StatusCode::CREATED);
    }

    #[tokio::test]
    async fn runs_cut_off_by_the_last_stop_are_marked_interrupted_at_the_start() {
        let env = frontend();
        let first = env.state(&[]).await;
        first
            .db
            .write(|c| c.execute_batch("INSERT INTO fetch_runs (id, trigger, params, status, started_at) VALUES ('r', 'manual', '{}', 'running', now())"))
            .await
            .unwrap();
        first.db.close(std::time::Duration::from_secs(2)).await;
        let second = env.state(&[]).await;
        let status: String = second
            .db
            .read(|c| c.query_row("SELECT status FROM fetch_runs WHERE id = 'r'", [], |r| r.get(0)))
            .await
            .unwrap();
        assert_eq!(status, "interrupted");
    }
}
