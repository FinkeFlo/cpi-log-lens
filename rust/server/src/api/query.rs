//! The query API for scripts and LLM tools. External tools depend on these shapes (`backend/app/api/query.py`).

use crate::AppState;
use crate::api::query_schema::query_schema;
use crate::error::ApiError;
use crate::moment;
use crate::repo::logs::{self, Filters, ListQuery};
use crate::repo::tenants;
use crate::schemas::QueryRequest;
use crate::services::query::{Asked, MAX_LIMIT, summarize};
use crate::validation::Body;
use axum::extract::State;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};

pub fn routes() -> Router<AppState> {
    Router::new().route("/api/query/schema", get(schema)).route("/api/query", post(query))
}

/// Describes the query API for LLM tool use / function calling.
async fn schema(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let tenants = state.db.read(tenants::list).await?;
    let available = tenants.into_iter().map(|t| json!({ "id": t.id, "name": t.name })).collect();
    Ok(Json(query_schema(available)))
}

/// An LLM-friendly log query: the matching entries and a natural-language summary.
async fn query(State(state): State<AppState>, Body(request): Body<QueryRequest>) -> Result<Json<Value>, ApiError> {
    let limit = request.limit.clamp(1, MAX_LIMIT);
    let now = moment::now();
    let (date_from, date_to) = moment::effective_date_bounds(
        request.grep.as_deref(),
        request.date_from.as_deref(),
        request.date_to.as_deref(),
        now,
    );
    let filters = Filters {
        tenant: request.tenant.clone(),
        level: request.level.clone(),
        iflow: request.iflow.clone(),
        grep: request.grep.clone(),
        date_from: date_from.clone(),
        date_to: date_to.clone(),
    };
    let list = ListQuery { filters, page: Some(1), cursor: None, page_size: limit, count: true };
    let result = logs::query_logs(&state.db, list, now).await?;
    let total = result["total"].as_i64().unwrap_or(0);
    let items = result["items"].clone();
    let returned = items.as_array().map_or(0, Vec::len);
    let asked = Asked {
        tenant: request.tenant.as_deref(),
        level: request.level.as_deref(),
        iflow: request.iflow.as_deref(),
        grep: request.grep.as_deref(),
        date_from: date_from.as_deref(),
        date_to: date_to.as_deref(),
    };
    let summary = summarize(&asked, total, returned, limit);
    Ok(Json(json!({ "total_matching": total, "returned": returned, "summary": summary, "items": items })))
}

#[cfg(test)]
mod tests {
    use crate::test_support::{frontend, owned, seed_logs, send};
    use axum::http::StatusCode;
    use serde_json::{Value, json};

    #[tokio::test]
    async fn the_schema_lists_the_tenants_and_a_query_answers_with_a_summary() {
        let env = frontend();
        let state = env.state(&[]).await;
        let app = crate::router(state.clone());
        let (_, schema) = send(&app, "GET", "/api/query/schema", None).await;
        assert_eq!(schema["available_tenants"], json!([]));
        let tenant = json!({"id": "acme", "name": "Acme", "api_url": "https://x.example/api/v1", "oauth_url": "https://x.example/oauth/token",
            "client_id": "c", "client_secret": "s"});
        send(&app, "POST", "/api/tenants", Some(tenant)).await;
        let (_, schema) = send(&app, "GET", "/api/query/schema", None).await;
        assert_eq!(schema["available_tenants"], json!([{"id": "acme", "name": "Acme"}]));
        seed_logs(
            &state.db,
            owned(&[
                ("acme", "2026-01-15 08:00:00", "ERROR", Some("Order_Sync"), "l", "first"),
                ("acme", "2026-01-15 08:00:01", "INFO", Some("Order_Sync"), "l", "second"),
            ]),
        )
        .await;
        let (status, answer) = send(&app, "POST", "/api/query", Some(json!({"level": "error", "limit": 1}))).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!((answer["total_matching"].clone(), answer["returned"].clone()), (json!(1), json!(1)));
        assert_eq!(answer["summary"], "Found 1 log entry matching level=ERROR. Returning 1 of 1.");
        let (_, all) = send(&app, "POST", "/api/query", Some(json!({"limit": 99999}))).await;
        assert_eq!((all["returned"].clone(), all["items"][0]["message"].clone()), (json!(2), json!("second")));
        let (_, none) = send(&app, "POST", "/api/query", Some(json!({"limit": -4}))).await;
        assert_eq!(none["returned"], 1, "a limit below 1 is raised to 1");
    }

    #[tokio::test]
    async fn invalid_queries_are_refused_like_pydantic_does() {
        let env = frontend();
        let app = crate::test_support::app(&env, &[]).await;
        for (body, loc, message) in [
            (
                json!({"date_from": "yesterday"}),
                json!(["body", "date_from"]),
                "Value error, datetime must use ISO YYYY-MM-DD[THH:MM[:SS[.ffffff]][Z|±HH:MM]]",
            ),
            (
                json!({"date_from": "2026-02-01", "date_to": "2026-01-01"}),
                json!(["body"]),
                "Value error, date_from must be earlier than or equal to date_to",
            ),
        ] {
            let (status, answer) = send(&app, "POST", "/api/query", Some(body)).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
            assert_eq!((answer["detail"][0]["loc"].clone(), answer["detail"][0]["msg"].clone()), (loc, json!(message)));
        }
        let (status, answer) = send(&app, "POST", "/api/query", Some(json!({"limit": "many"}))).await;
        assert_eq!(
            (status, answer["detail"][0]["loc"].clone()),
            (StatusCode::UNPROCESSABLE_ENTITY, json!(["body", "limit"]))
        );
        let (_, ok) =
            send(&app, "POST", "/api/query", Some(json!({"whatever": 1, "limit": "7", "tenant": Value::Null}))).await;
        assert_eq!(ok["returned"], 0);
    }
}
