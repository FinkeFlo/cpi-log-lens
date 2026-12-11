//! Spike: axum serving the real frontend directory plus a few JSON endpoints backed by DuckDB.
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post};
use axum::{Json, Router};
use duckdb::Connection;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use tower_http::services::ServeDir;

pub struct Pool {
    readers: Vec<Mutex<Connection>>,
    next: AtomicUsize,
    pub results: Mutex<Vec<Value>>,
}

type Shared = Arc<Pool>;

fn page(conn: &Connection, p: &HashMap<String, String>) -> duckdb::Result<Value> {
    let mut sql = String::from(
        "SELECT id, tenant, log_type, filename, strftime(timestamp, '%Y-%m-%dT%H:%M:%S'), level, iflow, message FROM logs WHERE true",
    );
    let mut args: Vec<String> = vec![];
    for (key, clause) in [("level", "AND upper(level) = upper(?)"), ("iflow", "AND iflow = ?"), ("tenant", "AND tenant = ?")] {
        if let Some(v) = p.get(key) {
            sql.push_str(&format!(" {clause}"));
            args.push(v.clone());
        }
    }
    if let Some(v) = p.get("grep") {
        sql.push_str(" AND message ILIKE ? ESCAPE '\\'");
        args.push(format!("%{}%", v.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_")));
    }
    sql.push_str(" ORDER BY timestamp DESC, id DESC LIMIT 100");
    let mut st = conn.prepare(&sql)?;
    let rows = st.query_map(duckdb::params_from_iter(args.iter()), |r| {
        Ok(json!({"id": r.get::<_, i64>(0)?, "tenant": r.get::<_, String>(1)?, "log_type": r.get::<_, String>(2)?,
                  "filename": r.get::<_, String>(3)?, "timestamp": r.get::<_, String>(4)?, "level": r.get::<_, Option<String>>(5)?,
                  "iflow": r.get::<_, Option<String>>(6)?, "message": r.get::<_, Option<String>>(7)?}))
    })?;
    let items: Vec<Value> = rows.collect::<Result<_, _>>()?;
    Ok(json!({"items": items, "page_size": 100}))
}

async fn logs(State(pool): State<Shared>, Query(p): Query<HashMap<String, String>>) -> Result<Json<Value>, (StatusCode, String)> {
    tokio::task::spawn_blocking(move || {
        let i = pool.next.fetch_add(1, Ordering::Relaxed) % pool.readers.len();
        let conn = pool.readers[i].lock().unwrap();
        page(&conn, &p).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))
    })
    .await
    .unwrap()
    .map(Json)
}

async fn stats(State(pool): State<Shared>) -> Result<Json<Value>, (StatusCode, String)> {
    tokio::task::spawn_blocking(move || {
        let conn = pool.readers[0].lock().unwrap();
        let total: i64 = conn.query_row("SELECT count(*) FROM logs", [], |r| r.get(0)).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()))?;
        Ok(json!({"total": total}))
    })
    .await
    .unwrap()
    .map(Json)
}

/// The test page posts what the system web view reports (localStorage, clipboard, user agent).
async fn report(State(pool): State<Shared>, Json(v): Json<Value>) -> StatusCode {
    pool.results.lock().unwrap().push(v);
    StatusCode::NO_CONTENT
}

async fn sse() -> axum::response::Sse<impl futures_util::Stream<Item = Result<axum::response::sse::Event, std::convert::Infallible>>> {
    let events = futures_util::stream::once(async { Ok(axum::response::sse::Event::default().data("hello from sse")) });
    axum::response::Sse::new(events)
}

async fn results(State(pool): State<Shared>) -> Json<Value> {
    Json(Value::Array(pool.results.lock().unwrap().clone()))
}

pub fn router(db: &str, frontend: PathBuf, extra: Option<PathBuf>) -> duckdb::Result<(Router, Shared)> {
    let main = Connection::open_with_flags(db, crate::config("256MB", "64MB")?)?;
    let readers = (0..4).map(|_| main.try_clone().map(Mutex::new)).collect::<Result<Vec<_>, _>>()?;
    std::mem::forget(main); // the spike keeps the database open for the life of the process
    let pool = Arc::new(Pool { readers, next: AtomicUsize::new(0), results: Mutex::new(vec![]) });
    let files = ServeDir::new(&frontend).fallback(ServeDir::new(extra.unwrap_or(frontend)));
    let app = Router::new()
        .route("/healthz", get(|| async { Json(json!({"status": "ok"})) }))
        .route("/api/logs", get(logs))
        .route("/api/stats", get(stats))
        .route("/spike/report", post(report))
        .route("/spike/results", get(results))
        .route("/spike/sse", get(sse))
        .fallback_service(files)
        .with_state(pool.clone());
    Ok((app, pool))
}

pub async fn serve(db: &str, frontend: PathBuf, extra: Option<PathBuf>, port: u16) -> std::io::Result<(SocketAddr, Shared)> {
    let (app, pool) = router(db, frontend, extra).map_err(std::io::Error::other)?;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", port)).await?;
    let addr = listener.local_addr()?;
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    Ok((addr, pool))
}
