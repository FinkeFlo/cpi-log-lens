//! The Rust server answers like the Python backend on the same database: the log list with all its cursors and
//! filters, entries, the IFlow list, the query API, the statistics and the database administration (info, cleanup,
//! clear). `scripts/logs-differential.py` builds the database and records the Python answers; this test replays the
//! requests. It only runs when `CPI_DIFF_DIR` is set
//! (CI does, see rust.yml):
//!
//! ```text
//! (cd backend && PYTHONPATH=. uv run python ../scripts/logs-differential.py make "$DIR")
//! (cd backend && PYTHONPATH=. uv run python ../scripts/logs-differential.py answers "$DIR")
//! CPI_DIFF_DIR="$DIR" cargo test -p cpi-log-lens-server --test python_logs
//! ```

#![allow(clippy::unwrap_used, clippy::expect_used)] // a test file: a failed unwrap is a failed test

use axum::body::Body;
use axum::http::{Request, header};
use cpi_log_lens_server::config::Settings;
use cpi_log_lens_server::{AppState, router};
use http_body_util::BodyExt;
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;
use tower::ServiceExt;

/// The order of levels with the same count is not specified (Python's query has no tie-break, the Rust one has):
/// sort them the same way before comparing.
fn sort_ties(answer: &mut Value) {
    if let Some(levels) = answer.get_mut("levels").and_then(Value::as_array_mut) {
        levels.sort_by_key(|l| (std::cmp::Reverse(l["cnt"].as_i64()), l["lvl"].as_str().map(str::to_owned)));
    }
}

/// A 422 of pydantic carries more than the Rust server writes (`input`, `ctx`, a link): compare what the UI reads.
fn essence(answer: &Value) -> Value {
    let Some(errors) = answer.get("detail").and_then(Value::as_array) else { return answer.clone() };
    let kept = errors
        .iter()
        .map(|e| serde_json::json!({ "type": e["type"], "loc": e["loc"], "msg": e["msg"] }))
        .collect::<Vec<_>>();
    serde_json::json!({ "detail": kept })
}

#[tokio::test]
async fn the_answers_of_the_python_backend_are_the_answers_of_the_rust_server() {
    let Some(dir) = std::env::var_os("CPI_DIFF_DIR").map(PathBuf::from) else {
        eprintln!("CPI_DIFF_DIR is not set: skipped");
        return;
    };
    let work = tempfile::tempdir().unwrap();
    // The requests at the end delete entries: the Rust server works on a copy, like Python does.
    let database = work.path().join("diff.duckdb");
    std::fs::copy(dir.join("diff.duckdb"), &database).unwrap();
    let env = HashMap::from([
        ("DB_PATH".to_owned(), database.display().to_string()),
        ("LOGS_DIR".to_owned(), work.path().join("logs").display().to_string()),
        ("TENANTS_CONFIG".to_owned(), work.path().join("none.jsonc").display().to_string()),
        ("STATS_CACHE_SECONDS".to_owned(), "0".to_owned()),
    ]);
    let settings = Settings::from_lookup(|name| env.get(name).cloned()).unwrap();
    let state = AppState::start(settings).await.unwrap();
    let app = router(state.clone());

    let recorded: Vec<Value> =
        serde_json::from_str(&std::fs::read_to_string(dir.join("answers.json")).unwrap()).unwrap();
    assert!(recorded.len() > 300, "{} answers recorded", recorded.len());
    let mut differences = Vec::new();
    for case in &recorded {
        let (method, path) = (case["method"].as_str().unwrap(), case["path"].as_str().unwrap());
        let mut request =
            Request::builder().method(method).uri(path.replace(' ', "%20")).header(header::HOST, "localhost");
        let body = match (&case["body"], &case["raw"]) {
            (_, Value::String(raw)) => Body::from(raw.clone()), // sent without a content type, as recorded
            (Value::Null, _) => Body::empty(),
            (value, _) => {
                request = request.header(header::CONTENT_TYPE, "application/json");
                Body::from(value.to_string())
            }
        };
        let response = app.clone().oneshot(request.body(body).unwrap()).await.unwrap();
        let status = response.status().as_u16();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let answer: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);

        let mut expected = case["json"].clone();
        let mut got = answer.clone();
        sort_ties(&mut expected);
        sort_ties(&mut got);
        for field in case["loose"].as_array().unwrap() {
            let field = field.as_str().unwrap();
            if let (Some(e), Some(g)) = (expected.as_object_mut(), got.as_object_mut()) {
                e.remove(field);
                g.remove(field);
            }
        }
        if i64::from(status) != case["status"].as_i64().unwrap() || essence(&expected) != essence(&got) {
            differences.push(format!(
                "{method} {path}\n  python {}: {}\n  rust   {status}: {}",
                case["status"],
                shorten(&expected),
                shorten(&got)
            ));
        }
    }
    state.db.close(Duration::from_secs(5)).await;
    assert!(
        differences.is_empty(),
        "{} of {} answers differ:\n{}",
        differences.len(),
        recorded.len(),
        differences.iter().take(12).cloned().collect::<Vec<_>>().join("\n")
    );
}

fn shorten(value: &Value) -> String {
    let text = value.to_string();
    if text.len() > 600 { format!("{}…", text.chars().take(600).collect::<String>()) } else { text }
}
