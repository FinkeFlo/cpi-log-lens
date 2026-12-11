//! Helpers of the tests that start the whole app in a temporary directory.

use crate::config::Settings;
use crate::{AppState, router};
use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use http_body_util::BodyExt;
use serde_json::Value;
use std::collections::HashMap;
use tower::ServiceExt;

/// A temporary directory with a small frontend (`ui/`) and a place for the database (`data/`).
pub(crate) struct Env {
    pub(crate) dir: tempfile::TempDir,
}

impl Env {
    pub(crate) fn path(&self, name: &str) -> String {
        self.dir.path().join(name).display().to_string()
    }

    pub(crate) fn settings(&self, extra: &[(&str, &str)]) -> Settings {
        let mut env: HashMap<String, String> = HashMap::from([
            ("FRONTEND_DIR".into(), self.path("ui")),
            ("DB_PATH".into(), self.path("data/cpi.duckdb")),
            ("LOGS_DIR".into(), self.path("data/logs")),
        ]);
        env.extend(extra.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())));
        Settings::from_lookup(|name| env.get(name).cloned()).unwrap()
    }

    pub(crate) async fn state(&self, extra: &[(&str, &str)]) -> AppState {
        AppState::start(self.settings(extra)).await.unwrap()
    }
}

pub(crate) fn frontend() -> Env {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("ui/js")).unwrap();
    std::fs::write(dir.path().join("ui/index.html"), "<title>CPI Log Lens</title>").unwrap();
    std::fs::write(dir.path().join("ui/js/api.js"), "export {};").unwrap();
    Env { dir }
}

pub(crate) async fn call(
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

pub(crate) async fn app(env: &Env, extra: &[(&str, &str)]) -> Router {
    router(env.state(extra).await)
}

pub(crate) fn json_of(body: &str) -> Value {
    serde_json::from_str(body).unwrap()
}

/// A request with a JSON body (or none): `(status, parsed JSON body)`.
pub(crate) async fn send(app: &Router, method: &str, path: &str, body: Option<Value>) -> (StatusCode, Value) {
    let (status, text) = send_raw(app, method, path, body.as_ref().map(|b| ("application/json", b.to_string()))).await;
    (status, serde_json::from_str(&text).unwrap_or(Value::Null))
}

/// A request with any content type and body: `(status, body text)`.
pub(crate) async fn send_raw(
    app: &Router,
    method: &str,
    path: &str,
    body: Option<(&str, String)>,
) -> (StatusCode, String) {
    let mut request = Request::builder().method(method).uri(path);
    if let Some((content_type, _)) = &body {
        request = request.header(header::CONTENT_TYPE, *content_type);
    }
    let mut request = request.body(Body::from(body.map(|(_, b)| b).unwrap_or_default())).unwrap();
    request.headers_mut().insert(header::HOST, "localhost:8080".parse().unwrap());
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, String::from_utf8_lossy(&bytes).into_owned())
}

/// One log entry for the tests: `(tenant, timestamp, level, iflow, logger, message)`.
pub(crate) type Seed<'a> = (&'a str, &'a str, &'a str, Option<&'a str>, &'a str, &'a str);

/// Inserts entries in the order given (so their ids rise in that order).
pub(crate) async fn seed_logs(
    db: &crate::db::Database,
    entries: Vec<(String, String, String, Option<String>, String, String)>,
) {
    db.write(move |conn| {
        let mut insert = conn.prepare(
            "INSERT INTO logs (tenant, log_type, filename, timestamp, level, logger, iflow, message, raw_line) \
             VALUES (?, 'trace', 'f.log', CAST(? AS TIMESTAMP), ?, ?, ?, ?, 'raw')",
        )?;
        for (tenant, timestamp, level, iflow, logger, message) in &entries {
            insert.execute(duckdb::params![tenant, timestamp, level, logger, iflow, message])?;
        }
        Ok(())
    })
    .await
    .unwrap();
}

pub(crate) fn owned(seeds: &[Seed<'_>]) -> Vec<(String, String, String, Option<String>, String, String)> {
    seeds
        .iter()
        .map(|(t, ts, l, i, lg, m)| {
            ((*t).into(), (*ts).into(), (*l).into(), i.map(Into::into), (*lg).into(), (*m).into())
        })
        .collect()
}
