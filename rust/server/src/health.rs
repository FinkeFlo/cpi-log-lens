//! Liveness and readiness probes (`backend/app/api/health.py`).

use crate::AppState;
use axum::Json;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// How late the async runtime wakes a task that asked to sleep: a sign that something blocks it.
#[derive(Debug, Default)]
pub struct LoopLag(AtomicU64);

const PROBE_INTERVAL: Duration = Duration::from_millis(250);

impl LoopLag {
    /// The last measured lag in seconds.
    pub fn seconds(&self) -> f64 {
        self.0.load(Ordering::Relaxed) as f64 / 1e6
    }

    fn record(&self, lag: Duration) {
        self.0.store(u64::try_from(lag.as_micros()).unwrap_or(u64::MAX), Ordering::Relaxed);
    }

    /// Measures until the returned task is dropped or aborted.
    pub fn spawn_probe(self: &Arc<Self>) -> tokio::task::JoinHandle<()> {
        let lag = Arc::clone(self);
        tokio::spawn(async move {
            loop {
                let started = Instant::now();
                tokio::time::sleep(PROBE_INTERVAL).await;
                lag.record(started.elapsed().saturating_sub(PROBE_INTERVAL));
            }
        })
    }
}

/// Liveness: answers as long as the runtime runs; no database access.
pub async fn healthz(State(state): State<AppState>) -> Json<Value> {
    let lag = (state.lag.seconds() * 100.0).round() / 100.0;
    Json(json!({ "ok": true, "version": state.settings.app_version, "loop_lag_s": lag }))
}

/// Readiness: the database answers a trivial query within 2 s. It also reports the state of the fetch job.
pub async fn readyz(State(state): State<AppState>) -> Response {
    let probe = state.db.read(|conn| conn.query_row("SELECT 1", [], |row| row.get::<_, i64>(0)));
    let failure = match tokio::time::timeout(Duration::from_secs(2), probe).await {
        Ok(Ok(_)) => return Json(json!({ "ok": true, "fetch_job": state.fetch.status_name() })).into_response(),
        Ok(Err(e)) => e.kind(),
        Err(_) => "TimeoutError",
    };
    let body = json!({ "ok": false, "detail": format!("database not ready ({failure})") });
    (StatusCode::SERVICE_UNAVAILABLE, Json(body)).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_lag_is_kept_in_seconds() {
        let lag = LoopLag::default();
        assert_eq!(lag.seconds(), 0.0);
        lag.record(Duration::from_millis(1500));
        assert_eq!(lag.seconds(), 1.5);
        lag.record(Duration::MAX);
        assert!(lag.seconds() > 1e6);
    }

    #[tokio::test(start_paused = true)]
    async fn the_probe_measures_how_late_it_wakes_up() {
        let lag = Arc::new(LoopLag::default());
        let probe = lag.spawn_probe();
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(lag.seconds() < 0.1, "{}", lag.seconds());
        probe.abort();
    }
}
