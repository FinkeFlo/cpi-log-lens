//! CPI Log Lens: the HTTP API and the web UI, as a library. The headless binary (`cli`) and the desktop shell
//! start it; the contract suite in `contract/` is the specification of what it has to do.

pub mod config;
pub mod error;
pub mod health;
pub mod logging;
pub mod middleware;
mod static_files;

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
}

impl AppState {
    pub fn new(settings: Settings) -> Self {
        Self { settings: Arc::new(settings), lag: Arc::new(LoopLag::default()) }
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

/// Serves on `listener` until `shutdown` completes, then lets running requests finish.
pub async fn serve(
    listener: TcpListener,
    settings: Settings,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> std::io::Result<()> {
    let state = AppState::new(settings);
    let probe = state.lag.spawn_probe();
    tracing::info!(target: "cpi", "listening on http://{}", listener.local_addr()?);
    let result = axum::serve(listener, router(state)).with_graceful_shutdown(shutdown).await;
    probe.abort();
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use http_body_util::BodyExt;
    use serde_json::{Value, json};
    use std::collections::HashMap;
    use tower::ServiceExt;

    fn settings(frontend: &std::path::Path, extra: &[(&str, &str)]) -> Settings {
        let mut env: HashMap<String, String> = extra.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        env.insert("FRONTEND_DIR".into(), frontend.display().to_string());
        Settings::from_lookup(|name| env.get(name).cloned()).unwrap()
    }

    /// A frontend directory with the files the tests ask for.
    fn frontend() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join("js")).unwrap();
        std::fs::write(dir.path().join("index.html"), "<title>CPI Log Lens</title>").unwrap();
        std::fs::write(dir.path().join("js/api.js"), "export {};").unwrap();
        dir
    }

    async fn call(
        app: &Router,
        method: &str,
        path: &str,
        headers: &[(&str, &str)],
    ) -> (StatusCode, axum::http::HeaderMap, String) {
        let mut request = Request::builder().method(method).uri(path).body(Body::empty()).unwrap();
        request.headers_mut().insert(header::HOST, "localhost:8080".parse().unwrap());
        for (name, value) in headers {
            request.headers_mut().insert(axum::http::HeaderName::try_from(*name).unwrap(), value.parse().unwrap());
        }
        let response = app.clone().oneshot(request).await.unwrap();
        let (status, headers) = (response.status(), response.headers().clone());
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, headers, String::from_utf8_lossy(&body).into_owned())
    }

    fn app(dir: &tempfile::TempDir, extra: &[(&str, &str)]) -> Router {
        router(AppState::new(settings(dir.path(), extra)))
    }

    fn json_of(body: &str) -> Value {
        serde_json::from_str(body).unwrap()
    }

    #[tokio::test]
    async fn the_probes_answer_in_json() {
        let dir = frontend();
        let app = app(&dir, &[("APP_VERSION", "1.2.3")]);
        let (status, _, body) = call(&app, "GET", "/healthz", &[]).await;
        let body = json_of(&body);
        assert_eq!(status, StatusCode::OK);
        assert_eq!((&body["ok"], &body["version"]), (&json!(true), &json!("1.2.3")));
        assert!(body["loop_lag_s"].is_number());
        let (status, _, body) = call(&app, "GET", "/readyz", &[]).await;
        assert_eq!((status, json_of(&body)), (StatusCode::OK, json!({"ok": true, "fetch_job": "idle"})));
    }

    #[tokio::test]
    async fn the_ui_is_served_and_scripts_are_not_cached() {
        let dir = frontend();
        let app = app(&dir, &[]);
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
        let app = app(&dir, &[]);
        for path in ["/api/nope", "/nope.js", "/js/nope.js"] {
            let (status, _, body) = call(&app, "GET", path, &[]).await;
            assert_eq!((status, json_of(&body)), (StatusCode::NOT_FOUND, json!({"detail": "Not Found"})), "{path}");
        }
    }

    #[tokio::test]
    async fn without_a_frontend_directory_only_the_api_answers() {
        let dir = tempfile::tempdir().unwrap();
        let app = router(AppState::new(settings(&dir.path().join("missing"), &[])));
        assert_eq!(call(&app, "GET", "/healthz", &[]).await.0, StatusCode::OK);
        let (status, _, body) = call(&app, "GET", "/", &[]).await;
        assert_eq!((status, json_of(&body)), (StatusCode::NOT_FOUND, json!({"detail": "Not Found"})));
    }

    #[tokio::test]
    async fn a_wrong_method_answers_405_in_json() {
        let dir = frontend();
        let app = app(&dir, &[]);
        let (status, _, body) = call(&app, "DELETE", "/healthz", &[]).await;
        assert_eq!((status, json_of(&body)), (StatusCode::METHOD_NOT_ALLOWED, json!({"detail": "Method Not Allowed"})));
    }

    #[tokio::test]
    async fn files_outside_the_ui_directory_are_not_served() {
        let outer = tempfile::tempdir().unwrap();
        std::fs::write(outer.path().join("secret.txt"), "root:").unwrap();
        let inner = outer.path().join("ui");
        std::fs::create_dir(&inner).unwrap();
        let app = router(AppState::new(settings(&inner, &[])));
        for path in ["/../secret.txt", "/..%2fsecret.txt", "/%2e%2e/secret.txt", "/js/../../secret.txt"] {
            let (status, _, body) = call(&app, "GET", path, &[]).await;
            assert!(matches!(status, StatusCode::BAD_REQUEST | StatusCode::NOT_FOUND), "{path}: {status}");
            assert!(!body.contains("root:"), "{path}");
        }
    }

    #[tokio::test]
    async fn a_panicking_handler_answers_500_and_the_server_goes_on() {
        let dir = frontend();
        let state = AppState::new(settings(dir.path(), &[]));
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
        let app = app(&dir, &[]);
        for method in ["GET", "POST"] {
            let (status, _, body) = call(&app, method, "/healthz", &[("host", "evil.example")]).await;
            assert_eq!((status, body.as_str()), (StatusCode::BAD_REQUEST, "Invalid host header"));
        }
        let (_dir, app) = app_with(&[("ALLOWED_HOSTS", "*")]);
        assert_eq!(call(&app, "GET", "/healthz", &[("host", "anything.example")]).await.0, StatusCode::OK);
    }

    /// The router and the directory it serves (which must outlive it).
    fn app_with(extra: &[(&str, &str)]) -> (tempfile::TempDir, Router) {
        let dir = frontend();
        let router = app(&dir, extra);
        (dir, router)
    }

    #[tokio::test]
    async fn writes_from_another_origin_are_refused() {
        let (_dir, app) = app_with(&[]);
        let evil = [("origin", "https://evil.example")];
        for method in ["POST", "PUT", "DELETE", "PATCH"] {
            let (status, _, body) = call(&app, method, "/api/db/clear", &evil).await;
            assert_eq!(
                (status, json_of(&body)),
                (StatusCode::FORBIDDEN, json!({"detail": "cross-origin request refused"})),
                "{method}"
            );
        }
        let (status, headers, _) = call(&app, "GET", "/healthz", &evil).await;
        assert_eq!(status, StatusCode::OK);
        assert!(!headers.contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));
        // the app's own origin and requests without an origin pass the guard (the route does not exist yet)
        for origin in [&[("origin", "http://localhost:8080")][..], &[][..]] {
            assert_eq!(call(&app, "POST", "/api/db/clear", origin).await.0, StatusCode::METHOD_NOT_ALLOWED);
        }
        let (status, ..) = call(&app, "OPTIONS", "/api/db/clear", &evil).await;
        assert_ne!(status, StatusCode::FORBIDDEN);
    }

    #[tokio::test]
    async fn configured_origins_may_call_the_api() {
        let (_dir, app) = app_with(&[("CORS_ORIGINS", "https://ui.example.com")]);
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
        assert_eq!(call(&app, "POST", "/api/db/clear", &ui).await.0, StatusCode::METHOD_NOT_ALLOWED); // passes the guard
        let (status, ..) = call(&app, "POST", "/api/db/clear", &[("origin", "https://evil.example")]).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        let (_, headers, _) = call(&app, "GET", "/healthz", &[("origin", "https://evil.example")]).await;
        assert!(!headers.contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));
    }

    #[tokio::test]
    async fn serve_listens_until_it_is_told_to_stop() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let dir = frontend();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let server = tokio::spawn(serve(listener, settings(dir.path(), &[]), async {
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
}
