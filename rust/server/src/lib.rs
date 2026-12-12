//! CPI Log Lens: the HTTP API and the web UI, as a library. The headless binary (`cli`) and the desktop shell
//! start it; the contract suite in `contract/` is the specification of what it has to do.

pub mod api;
pub mod config;
pub mod cpi;
pub mod db;
pub mod error;
pub mod health;
pub mod logging;
pub mod middleware;
pub mod moment;
pub mod parsing;
pub mod repo;
pub mod schemas;
pub mod services;
mod static_files;
#[cfg(test)]
mod test_support;
pub mod validation;

use axum::Router;
use axum::middleware::{from_fn, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use config::Settings;
use error::ApiError;
use health::LoopLag;
use std::any::Any;
use std::future::Future;
use std::sync::Arc;
use tokio::net::TcpListener;
use tower_http::catch_panic::CatchPanicLayer;

/// What the handlers share.
#[derive(Debug, Clone)]
pub struct AppState {
    pub settings: Arc<Settings>,
    pub lag: Arc<LoopLag>,
    pub db: db::Database,
    pub stats: Arc<services::stats::StatsCache>,
    pub cpi: Arc<cpi::CpiAccess>,
    pub fetch: Arc<services::fetch::FetchService>,
    pub schedules: Arc<services::scheduler::ScheduleService>,
}

/// Why the app could not start.
#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error("cannot create {path}: {source}")]
    Directory { path: std::path::PathBuf, source: std::io::Error },
    #[error(transparent)]
    Database(#[from] db::OpenError),
    #[error("the database task failed: {0}")]
    Task(String),
    #[error("cannot seed the tenants: {0}")]
    Seed(#[from] db::DbError),
    #[error("cannot load the schedules: {0}")]
    Schedules(db::DbError),
}

impl AppState {
    /// Prepares the folders, converts the database file to the compressed storage format if asked to
    /// (`DB_STORAGE_UPGRADE`), opens the database, applies pending migrations and seeds the tenants of the seed file.
    pub async fn start(settings: Settings) -> Result<Self, StartError> {
        let settings = Arc::new(settings);
        let directory = |path: &std::path::Path| {
            std::fs::create_dir_all(path).map_err(|source| StartError::Directory { path: path.to_owned(), source })
        };
        if let Some(parent) = settings.db_path.parent().filter(|p| !p.as_os_str().is_empty()) {
            directory(parent)?;
        }
        directory(&settings.logs_dir)?;
        let opened = Arc::clone(&settings);
        let db = tokio::task::spawn_blocking(move || {
            if opened.db_storage_upgrade && opened.db_path.exists() {
                upgrade_storage(&opened);
            }
            db::Database::open(&opened.db_path, &opened)
        })
        .await
        .map_err(|e| StartError::Task(e.to_string()))??;
        services::tenants::load_from_file(&db, &settings).await?;
        // Runs that were still going when the app stopped or crashed.
        let interrupted = db.write(|conn| repo::fetch_runs::mark_interrupted(conn, moment::now())).await?;
        if interrupted > 0 {
            tracing::warn!(target: "cpi", "{interrupted} fetch run(s) were cut off by the last stop and are marked interrupted");
        }
        let stats = Arc::<services::stats::StatsCache>::default();
        let cpi = Arc::new(cpi::CpiAccess::new(settings.mock));
        let fetch = Arc::new(services::fetch::FetchService::new(
            db.clone(),
            Arc::clone(&settings),
            Arc::clone(&stats),
            Arc::clone(&cpi),
        ));
        let schedules = Arc::new(services::scheduler::ScheduleService::new(
            db.clone(),
            Arc::clone(&settings),
            Arc::clone(&stats),
            Arc::clone(&fetch),
            services::scheduler::Clock::system(),
        ));
        Ok(Self { settings, lag: Arc::new(LoopLag::default()), db, stats, cpi, fetch, schedules })
    }
}

/// Opt-in (`DB_STORAGE_UPGRADE`): converts the database file to the compressed storage format before it is opened.
/// On any problem the file stays as it is.
fn upgrade_storage(settings: &Settings) {
    let result = db::needs_upgrade(&settings.db_path).map_err(|e| e.to_string()).and_then(|needed| {
        if !needed {
            tracing::info!(target: "cpi", "storage upgrade: the database already uses the compressed format");
            return Ok(());
        }
        db::upgrade_file(
            &settings.db_path,
            &settings.duckdb_memory_limit,
            settings.duckdb_threads,
            &settings.duckdb_temp_dir,
        )
        .map(|_| ())
        .map_err(|e| e.to_string())
    });
    if let Err(e) = result {
        tracing::error!(target: "cpi", "storage upgrade skipped, the database is unchanged: {e}");
    }
}

/// A handler that panics is a bug: log it and answer 500 without details.
fn panic_to_500(panic: Box<dyn Any + Send + 'static>) -> Response {
    let what = panic
        .downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| panic.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".to_owned());
    tracing::error!(target: "cpi", "handler panicked: {what}");
    ApiError::internal().into_response()
}

async fn method_not_allowed() -> impl IntoResponse {
    ApiError::method_not_allowed()
}

/// The whole application: the API routes and the UI behind the guards.
pub fn router(state: AppState) -> Router {
    build_router(state, Router::new())
}

/// `router` with more routes; the tests add one that panics.
fn build_router(state: AppState, extra: Router<AppState>) -> Router {
    let settings = Arc::clone(&state.settings);
    let api = Router::new()
        .route("/healthz", get(health::healthz))
        .route("/readyz", get(health::readyz))
        .merge(api::routes())
        .merge(extra)
        .method_not_allowed_fallback(method_not_allowed);
    let mut app = static_files::serve_ui(api, &settings.frontend_dir)
        .layer(CatchPanicLayer::custom(panic_to_500))
        .layer(from_fn_with_state(Arc::clone(&settings), middleware::allowed_hosts));
    if let Some(cors) = middleware::cors(&settings) {
        app = app.layer(cors);
    }
    app.layer(from_fn_with_state(Arc::clone(&settings), middleware::reject_cross_origin_writes))
        .layer(from_fn(middleware::request_log_and_no_cache_js))
        .with_state(state)
}

#[derive(Debug, thiserror::Error)]
pub enum ServeError {
    #[error(transparent)]
    Start(#[from] StartError),
    #[error("server error: {0}")]
    Io(#[from] std::io::Error),
}

/// What runs by itself stops first: nothing starts a fetch any more, and then a running one is stopped (its progress
/// streams would keep the server from ever stopping).
async fn stop_background(state: &AppState) {
    state.schedules.shutdown();
    state.fetch.shutdown().await;
}

/// Starts the app and serves on `listener` until `shutdown` completes. Then running requests finish and the
/// database is checkpointed and closed.
pub async fn serve(
    listener: TcpListener,
    settings: Settings,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), ServeError> {
    serve_state(listener, AppState::start(settings).await?, shutdown).await
}

/// `serve` for a state the caller started (`AppState::start`) and keeps a clone of: the desktop app asks it whether a
/// fetch is running before it quits, and reports a failing start itself.
pub async fn serve_state(
    listener: TcpListener,
    state: AppState,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> Result<(), ServeError> {
    state.schedules.start().await.map_err(StartError::Schedules)?;
    let db = state.db.clone();
    let probe = state.lag.spawn_probe();
    tracing::info!(target: "cpi", "listening on http://{}", listener.local_addr()?);
    let background = state.clone();
    let stop = async move {
        shutdown.await;
        stop_background(&background).await;
    };
    let result = axum::serve(listener, router(state)).with_graceful_shutdown(stop).await;
    probe.abort();
    db.close(db::SHUTDOWN_WRITE_WAIT).await;
    Ok(result?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{Env, app, call, frontend, json_of};
    use axum::http::{StatusCode, header};
    use serde_json::json;
    use std::time::Duration;

    #[tokio::test]
    async fn the_probes_answer_in_json() {
        let dir = frontend();
        let app = app(&dir, &[("APP_VERSION", "1.2.3")]).await;
        let (status, _, body) = call(&app, "GET", "/healthz", &[]).await;
        let body = json_of(&body);
        assert_eq!(status, StatusCode::OK);
        assert_eq!((&body["ok"], &body["version"]), (&json!(true), &json!("1.2.3")));
        assert!(body["loop_lag_s"].is_number());
        let (status, _, body) = call(&app, "GET", "/readyz", &[]).await;
        assert_eq!((status, json_of(&body)), (StatusCode::OK, json!({"ok": true, "fetch_job": "idle"})));
    }

    #[tokio::test]
    async fn readiness_needs_the_database() {
        let dir = frontend();
        let state = dir.state(&[]).await;
        let db = state.db.clone();
        let app = router(state);
        db.close(Duration::from_secs(1)).await;
        let (status, _, body) = call(&app, "GET", "/readyz", &[]).await;
        assert_eq!(
            (status, json_of(&body)),
            (StatusCode::SERVICE_UNAVAILABLE, json!({"ok": false, "detail": "database not ready (Closed)"}))
        );
        assert_eq!(call(&app, "GET", "/healthz", &[]).await.0, StatusCode::OK); // liveness does not need it
    }

    #[tokio::test]
    async fn the_ui_is_served_and_scripts_are_not_cached() {
        let dir = frontend();
        let app = app(&dir, &[]).await;
        let (status, headers, body) = call(&app, "GET", "/", &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert!(headers[header::CONTENT_TYPE].to_str().unwrap().starts_with("text/html"));
        assert!(body.contains("CPI Log Lens"));
        let (status, headers, _) = call(&app, "GET", "/js/api.js", &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::CACHE_CONTROL], "no-cache, no-store, must-revalidate");
        assert_eq!(headers[header::PRAGMA], "no-cache");
        let (_, headers, _) = call(&app, "GET", "/", &[]).await;
        assert!(!headers.contains_key(header::PRAGMA));
    }

    #[tokio::test]
    async fn unknown_paths_answer_404_in_the_shape_of_the_api() {
        let dir = frontend();
        let app = app(&dir, &[]).await;
        for path in ["/api/nope", "/nope.js", "/js/nope.js"] {
            let (status, _, body) = call(&app, "GET", path, &[]).await;
            assert_eq!((status, json_of(&body)), (StatusCode::NOT_FOUND, json!({"detail": "Not Found"})), "{path}");
        }
    }

    #[tokio::test]
    async fn without_a_frontend_directory_only_the_api_answers() {
        let env = frontend();
        let app = app(&env, &[("FRONTEND_DIR", &env.path("missing"))]).await;
        assert_eq!(call(&app, "GET", "/healthz", &[]).await.0, StatusCode::OK);
        let (status, _, body) = call(&app, "GET", "/", &[]).await;
        assert_eq!((status, json_of(&body)), (StatusCode::NOT_FOUND, json!({"detail": "Not Found"})));
    }

    #[tokio::test]
    async fn a_wrong_method_answers_405_in_json() {
        let dir = frontend();
        let app = app(&dir, &[]).await;
        let (status, _, body) = call(&app, "DELETE", "/healthz", &[]).await;
        assert_eq!((status, json_of(&body)), (StatusCode::METHOD_NOT_ALLOWED, json!({"detail": "Method Not Allowed"})));
    }

    #[tokio::test]
    async fn files_outside_the_ui_directory_are_not_served() {
        let env = frontend();
        std::fs::write(env.dir.path().join("secret.txt"), "root:").unwrap(); // next to the ui directory
        let app = app(&env, &[]).await;
        for path in ["/../secret.txt", "/..%2fsecret.txt", "/%2e%2e/secret.txt", "/js/../../secret.txt"] {
            let (status, _, body) = call(&app, "GET", path, &[]).await;
            assert!(matches!(status, StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND), "{path}: {status}");
            assert!(!body.contains("root:"), "{path}");
        }
    }

    #[tokio::test]
    async fn a_panicking_handler_answers_500_and_the_server_goes_on() {
        let dir = frontend();
        let state = dir.state(&[]).await;
        async fn boom() -> &'static str {
            panic!("kaputt")
        }
        let boom = Router::new().route("/boom", get(boom));
        let app = build_router(state, boom);
        let (status, _, body) = call(&app, "GET", "/boom", &[]).await;
        assert_eq!(
            (status, json_of(&body)),
            (StatusCode::INTERNAL_SERVER_ERROR, json!({"detail": "Internal server error"}))
        );
        assert_eq!(call(&app, "GET", "/healthz", &[]).await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn requests_for_other_hosts_are_refused_before_anything_else() {
        let dir = frontend();
        let app = app(&dir, &[]).await;
        for method in ["GET", "POST"] {
            let (status, _, body) = call(&app, method, "/healthz", &[("host", "evil.example")]).await;
            assert_eq!((status, body.as_str()), (StatusCode::BAD_REQUEST, "Invalid host header"));
        }
        let (_dir, app) = app_with(&[("ALLOWED_HOSTS", "*")]).await;
        assert_eq!(call(&app, "GET", "/healthz", &[("host", "anything.example")]).await.0, StatusCode::OK);
    }

    /// The router and the directory it serves (which must outlive it).
    async fn app_with(extra: &[(&str, &str)]) -> (Env, Router) {
        let dir = frontend();
        let router = app(&dir, extra).await;
        (dir, router)
    }

    #[tokio::test]
    async fn writes_from_another_origin_are_refused() {
        let (_dir, app) = app_with(&[]).await;
        let evil = [("origin", "https://evil.example")];
        for method in ["POST", "PUT", "DELETE", "PATCH"] {
            let (status, _, body) = call(&app, method, "/api/schedules", &evil).await;
            assert_eq!(
                (status, json_of(&body)),
                (StatusCode::FORBIDDEN, json!({"detail": "cross-origin request refused"})),
                "{method}"
            );
        }
        let (status, headers, _) = call(&app, "GET", "/healthz", &evil).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!headers.contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));
        // the app's own origin and requests without an origin pass the guard and reach the route (no body is a 422)
        for origin in [&[("origin", "http://localhost:8080")][..], &[][..]] {
            assert_eq!(call(&app, "POST", "/api/schedules", origin).await.0, StatusCode::UNPROCESSABLE_ENTITY);
        }
        let (status, ..) = call(&app, "OPTIONS", "/api/schedules", &evil).await;
        assert_ne!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn configured_origins_may_call_the_api() {
        let (_dir, app) = app_with(&[("CORS_ORIGINS", "https://ui.example.com")]).await;
        let ui = [("origin", "https://ui.example.com")];
        let (_, headers, _) = call(&app, "GET", "/healthz", &ui).await;
        assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_ORIGIN], "https://ui.example.com");
        let preflight = [
            ("origin", "https://ui.example.com"),
            ("access-control-request-method", "POST"),
            ("access-control-request-headers", "content-type"),
        ];
        let (status, headers, _) = call(&app, "OPTIONS", "/healthz", &preflight).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(headers[header::ACCESS_CONTROL_ALLOW_ORIGIN], "https://ui.example.com");
        assert_eq!(call(&app, "POST", "/api/schedules", &ui).await.0, StatusCode::UNPROCESSABLE_ENTITY); // passes the guard
        let (status, ..) = call(&app, "POST", "/api/schedules", &[("origin", "https://evil.example")]).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (_, headers, _) = call(&app, "GET", "/healthz", &[("origin", "https://evil.example")]).await;
        assert!(!headers.contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));
    }

    /// A database file in the old storage format: a logs table with uncompressed texts and a few rows.
    fn old_format_file(path: &str) {
        let conn = duckdb::Connection::open(path).unwrap();
        conn.execute_batch(
            "CREATE TABLE logs (id BIGINT PRIMARY KEY, tenant TEXT NOT NULL, log_type TEXT NOT NULL, filename TEXT NOT NULL,
                timestamp TIMESTAMP NOT NULL, message VARCHAR, raw_line VARCHAR);
             INSERT INTO logs SELECT i, 't', 'trace', 'f', TIMESTAMP '2026-01-01' + to_seconds(i), 'message ' || i, 'raw'
             FROM range(100) r(i);",
        )
        .unwrap();
    }

    fn backups(env: &Env) -> usize {
        std::fs::read_dir(env.path("data"))
            .unwrap()
            .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().contains(".bak-"))
            .count()
    }

    async fn storage_version_of(state: &AppState) -> String {
        state.db.read(|c| db::storage_version(c, None)).await.unwrap()
    }

    #[tokio::test]
    async fn the_storage_upgrade_at_start_is_opt_in() {
        for enabled in [false, true] {
            let env = frontend();
            std::fs::create_dir_all(env.path("data")).unwrap();
            old_format_file(&env.path("data/cpi.duckdb"));
            let state = env.state(&[("DB_STORAGE_UPGRADE", if enabled { "true" } else { "false" })]).await;
            assert_eq!(storage_version_of(&state).await, if enabled { "v1.5.0+" } else { "v1.0.0+" });
            assert_eq!(backups(&env), usize::from(enabled));
            let rows: i64 =
                state.db.read(|c| c.query_row("SELECT count(*) FROM logs", [], |r| r.get(0))).await.unwrap();
            assert_eq!(rows, 100);
            state.db.close(Duration::from_secs(1)).await;
        }
    }

    #[tokio::test]
    async fn a_file_that_is_already_upgraded_is_left_alone() {
        let env = frontend();
        env.state(&[]).await.db.close(Duration::from_secs(1)).await; // a new file: compressed from the start
        let state = env.state(&[("DB_STORAGE_UPGRADE", "true")]).await;
        assert_eq!(backups(&env), 0);
        assert_eq!(storage_version_of(&state).await, "v1.5.0+");
        state.db.close(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn a_failed_storage_upgrade_does_not_stop_the_start() {
        let env = frontend();
        std::fs::create_dir_all(env.path("data")).unwrap();
        // an old-format file without a logs table cannot be upgraded; the app starts with it anyway
        duckdb::Connection::open(env.path("data/cpi.duckdb"))
            .unwrap()
            .execute_batch("CREATE TABLE other (n INTEGER)")
            .unwrap();
        let state = env.state(&[("DB_STORAGE_UPGRADE", "true")]).await;
        assert_eq!(backups(&env), 0);
        assert_eq!(storage_version_of(&state).await, "v1.0.0+");
        state.db.close(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn the_start_creates_the_folders_and_stops_with_a_message_when_it_cannot() {
        let env = frontend();
        let state = env.state(&[("DB_PATH", &env.path("deep/er/cpi.duckdb")), ("LOGS_DIR", &env.path("logs/x"))]).await;
        assert!(env.dir.path().join("deep/er/cpi.duckdb").is_file() && env.dir.path().join("logs/x").is_dir());
        state.db.close(Duration::from_secs(1)).await;
        std::fs::write(env.path("blocker"), "a file").unwrap();
        let error = AppState::start(env.settings(&[("LOGS_DIR", &env.path("blocker/logs"))])).await.unwrap_err();
        assert!(matches!(error, StartError::Directory { .. }), "{error:?}");
        assert!(error.to_string().starts_with("cannot create "), "{error}");
        let error = AppState::start(env.settings(&[("DB_PATH", &env.path("ui"))])).await.unwrap_err(); // a directory
        assert!(matches!(error, StartError::Database(_)), "{error:?}");
    }

    #[tokio::test]
    async fn serve_listens_until_it_is_told_to_stop() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = frontend();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(serve(listener, dir.settings(&[]), async {
            let _ = stopped.await;
        }));
        let mut socket = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
        socket
            .write_all(
                format!("GET /healthz HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n").as_bytes(),
            )
            .await
            .unwrap();
        let mut answer = String::new();
        socket.read_to_string(&mut answer).await.unwrap();
        assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
        assert!(answer.contains(r#""ok":true"#), "{answer}");
        stop.send(()).unwrap();
        server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn serve_state_serves_a_state_the_caller_keeps_looking_at() {
        // The desktop app starts the state itself (to ask it whether a fetch runs before it quits) and serves it.
        let env = frontend();
        let state = env.state(&[]).await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(serve_state(listener, state.clone(), async {
            let _ = stopped.await;
        }));
        assert!(!state.fetch.is_running());
        stop.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(15), server).await.expect("the server stops").unwrap().unwrap();
        let reopened = env.state(&[]).await; // the database was closed: the file can be opened again
        reopened.db.close(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn stopping_the_background_stops_the_schedules() {
        let env = frontend();
        let state = env.state(&[]).await;
        assert!(!state.schedules.is_running(), "not before the server starts them");
        state.schedules.start().await.unwrap();
        assert!(state.schedules.is_running());
        stop_background(&state).await;
        assert!(!state.schedules.is_running());
        state.db.close(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn serve_starts_the_schedules_that_are_stored() {
        use crate::repo::schedules::{self, Definition};
        let env = frontend();
        let first = env.state(&[]).await;
        let schedule = Definition {
            name: "stored".into(),
            tenants: vec!["all".into()], // there is no tenant: the run fails, which is enough to see that it ran
            log_types: vec!["trace".into()],
            hours: 1,
            interval_minutes: 500,
            enabled: true,
        };
        first.db.write(move |conn| schedules::create(conn, "s1", &schedule)).await.unwrap();
        first.db.close(Duration::from_secs(2)).await;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(serve(listener, env.settings(&[]), async {
            let _ = stopped.await;
        }));
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(20);
        loop {
            let runs = http.get(format!("{base}/api/fetch/runs")).send().await.unwrap().text().await.unwrap();
            if runs.contains(r#""trigger":"schedule:s1""#) {
                break;
            }
            assert!(std::time::Instant::now() < deadline, "the schedule did not run: {runs}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        stop.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(15), server).await.expect("the server stops").unwrap().unwrap();
    }

    #[tokio::test]
    async fn stopping_the_server_stops_a_running_fetch_and_ends_its_stream() {
        use crate::cpi::fake::{FakeCpi, FakeFile};
        use crate::repo::tenants::{self, Details};
        let env = frontend();
        let fake = FakeCpi::start().await.unwrap();
        fake.add("trace_a.log", FakeFile::lines(&["x".to_owned()]));
        fake.set_download_delay(Duration::from_secs(60));
        let first = env.state(&[]).await;
        let details = Details {
            name: "Mock".into(),
            api_url: fake.url().into(),
            oauth_url: fake.oauth_url(),
            client_id: "c".into(),
            client_secret: "s".into(),
        };
        first.db.write(move |conn| tenants::upsert(conn, "mock", &details)).await.unwrap();
        first.db.close(Duration::from_secs(2)).await;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(serve(listener, env.settings(&[]), async {
            let _ = stopped.await;
        }));
        let http = reqwest::Client::builder().no_proxy().build().unwrap();
        let started = http
            .post(format!("{base}/api/fetch"))
            .header("content-type", "application/json")
            .body(json!({"tenants": ["mock"], "log_types": ["trace"], "hours": 0}).to_string())
            .send()
            .await
            .unwrap()
            .text()
            .await
            .unwrap();
        let started: serde_json::Value = serde_json::from_str(&started).unwrap();
        assert_eq!(started["ok"], true, "{started}");
        let watcher = tokio::spawn({
            let (http, url) = (http.clone(), format!("{base}/api/fetch/stream"));
            async move { http.get(url).send().await.unwrap().text().await.unwrap() }
        });
        while fake.count("download trace_a.log") == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }

        stop.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(15), server).await.expect("the server stops").unwrap().unwrap();
        let events = tokio::time::timeout(Duration::from_secs(5), watcher).await.unwrap().unwrap();
        assert!(events.contains(r#""type": "cancelled""#), "{events}");

        let second = env.state(&[]).await;
        let status: String =
            second.db.read(|c| c.query_row("SELECT status FROM fetch_runs", [], |r| r.get(0))).await.unwrap();
        assert_eq!(status, "interrupted");
    }
}
