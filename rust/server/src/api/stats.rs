//! Statistics for the Stats page (`backend/app/api/stats.py`).

use crate::AppState;
use crate::api::logs::TenantOnly;
use crate::error::ApiError;
use crate::validation::Params;
use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::Value;
use std::time::Duration;

pub fn routes() -> Router<AppState> {
    Router::new().route("/api/stats", get(stats))
}

async fn stats(
    State(state): State<AppState>,
    Params(TenantOnly(tenant)): Params<TenantOnly>,
) -> Result<Json<Value>, ApiError> {
    let max_age = Duration::from_secs_f64(state.settings.stats_cache_seconds);
    Ok(Json(state.stats.get(&state.db, tenant, max_age).await?))
}

#[cfg(test)]
mod tests {
    use crate::test_support::{frontend, owned, seed_logs, send};
    use axum::http::StatusCode;
    use serde_json::json;

    #[tokio::test]
    async fn the_statistics_are_cached_until_something_invalidates_them() {
        let env = frontend();
        let state = env.state(&[("STATS_CACHE_SECONDS", "600")]).await;
        let app = crate::router(state.clone());
        let (status, empty) = send(&app, "GET", "/api/stats", None).await;
        assert_eq!((status, empty["total"].clone()), (StatusCode::OK, json!(0)));
        seed_logs(&state.db, owned(&[("a", "2026-01-15 08:00:00", "ERROR", Some("F"), "l", "m")])).await;
        assert_eq!(send(&app, "GET", "/api/stats", None).await.1["total"], 0, "the cached answer");
        assert_eq!(send(&app, "GET", "/api/stats?tenant=a", None).await.1["total"], 1, "another key is computed");
        state.stats.invalidate();
        assert_eq!(send(&app, "GET", "/api/stats", None).await.1["total"], 1);
    }

    #[tokio::test]
    async fn concurrent_requests_share_one_computation_and_a_zero_ttl_never_caches() {
        let env = frontend();
        let state = env.state(&[("STATS_CACHE_SECONDS", "0")]).await;
        let app = crate::router(state.clone());
        let get = || send(&app, "GET", "/api/stats", None);
        let answers = tokio::join!(get(), get(), get(), get(), get(), get());
        for (status, body) in [answers.0, answers.1, answers.2, answers.3, answers.4, answers.5] {
            assert_eq!((status, body["total"].clone()), (StatusCode::OK, json!(0)));
        }
        seed_logs(&state.db, owned(&[("a", "2026-01-15 08:00:00", "INFO", None, "l", "m")])).await;
        assert_eq!(send(&app, "GET", "/api/stats", None).await.1["total"], 1);
    }

    #[tokio::test]
    async fn purging_a_tenant_drops_the_cached_statistics() {
        let env = frontend();
        let state = env.state(&[("STATS_CACHE_SECONDS", "600")]).await;
        let app = crate::router(state.clone());
        let tenant = json!({"id": "a", "name": "A", "api_url": "https://x.example/api/v1", "oauth_url": "https://x.example/oauth/token",
            "client_id": "c", "client_secret": "s"});
        send(&app, "POST", "/api/tenants", Some(tenant)).await;
        seed_logs(&state.db, owned(&[("a", "2026-01-15 08:00:00", "INFO", None, "l", "m")])).await;
        assert_eq!(send(&app, "GET", "/api/stats", None).await.1["total"], 1);
        send(&app, "DELETE", "/api/tenants/a?purge=true", None).await;
        assert_eq!(send(&app, "GET", "/api/stats", None).await.1["total"], 0);
    }
}
