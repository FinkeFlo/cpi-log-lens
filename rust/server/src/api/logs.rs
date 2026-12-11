//! The log list and the entry detail, the Browse page (`backend/app/api/logs.py`).

use crate::AppState;
use crate::error::ApiError;
use crate::moment;
use crate::repo::logs::{self, Cursor, Filters, ListQuery};
use crate::schemas::LogsQuery;
use crate::validation::{Params, path_integer};
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/logs", get(list))
        .route("/api/logs/iflows", get(iflows))
        .route("/api/logs/{entry_id}", get(entry))
}

fn refuse(detail: impl Into<String>) -> ApiError {
    ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, detail)
}

/// A date or datetime of a query, normalized.
fn checked(value: Option<String>, field: &str) -> Result<Option<String>, ApiError> {
    value
        .map(|v| moment::normalize_bound(&v).map_err(|_| refuse(format!("{field} must be an ISO date or datetime"))))
        .transpose()
}

async fn iflows(State(state): State<AppState>, Params(query): Params<TenantOnly>) -> Result<Json<Value>, ApiError> {
    Ok(Json(json!({ "items": logs::list_iflows(&state.db, query.0).await? })))
}

/// The one query parameter some endpoints take.
#[derive(Debug)]
pub struct TenantOnly(pub Option<String>);

impl crate::validation::Model for TenantOnly {
    fn parse(fields: &mut crate::validation::Fields<'_>) -> Option<Self> {
        let tenant = fields.optional_string("tenant", &crate::validation::StringRule::new(0, usize::MAX));
        Some(Self(tenant?))
    }
}

/// Log entries, newest first. Page with `older_cursor`/`newer_cursor` from the answer (passed as `cursor`), start at
/// a time with `at`, or use page numbers (`page`).
async fn list(State(state): State<AppState>, Params(query): Params<LogsQuery>) -> Result<Json<Value>, ApiError> {
    let date_from = checked(query.date_from, "date_from")?;
    let date_to = checked(query.date_to, "date_to")?;
    moment::check_range(date_from.as_deref(), date_to.as_deref()).map_err(refuse)?;
    let chosen = [query.page.is_some(), query.cursor.is_some(), query.at.is_some()];
    if chosen.into_iter().filter(|c| *c).count() > 1 {
        return Err(refuse("Use only one of page, cursor and at"));
    }
    let mut cursor = None;
    if let Some(text) = &query.cursor {
        cursor = Some(
            Cursor::parse(text)
                .ok_or_else(|| refuse("cursor is invalid: pass newer_cursor or older_cursor of an answer"))?,
        );
    }
    if let Some(at) = query.at {
        let at = checked(Some(at), "at")?.and_then(|at| moment::to_datetime(&at, true));
        cursor = at.map(Cursor::at);
    }
    let filters =
        Filters { tenant: query.tenant, level: query.level, iflow: query.iflow, grep: query.grep, date_from, date_to };
    let list = ListQuery { filters, page: query.page, cursor, page_size: query.page_size, count: query.count };
    Ok(Json(logs::query_logs(&state.db, list, moment::now()).await?))
}

async fn entry(State(state): State<AppState>, Path(entry_id): Path<String>) -> Result<Json<Value>, ApiError> {
    let found = match path_integer("entry_id", &entry_id)? {
        Some(id) => logs::get_log_entry(&state.db, id).await?,
        None => None,
    };
    found.map(Json).ok_or_else(|| ApiError::new(StatusCode::NOT_FOUND, "Entry not found"))
}

#[cfg(test)]
mod tests {
    use crate::test_support::{app, frontend, seed_logs, send};
    use axum::http::StatusCode;
    use serde_json::{Value, json};

    async fn seeded() -> (crate::test_support::Env, axum::Router, crate::AppState) {
        let env = frontend();
        let state = env.state(&[]).await;
        let rows =
            (0..5).map(|i| ("mock", format!("2026-01-15 08:00:0{i}"), "INFO", Some("Flow"), "l", format!("m{i}")));
        let rows: Vec<_> = rows.collect();
        seed_logs(
            &state.db,
            rows.iter()
                .map(|(t, ts, l, i, lg, m)| {
                    ((*t).into(), ts.clone(), (*l).into(), i.map(Into::into), (*lg).into(), m.clone())
                })
                .collect(),
        )
        .await;
        let router = crate::router(state.clone());
        (env, router, state)
    }

    async fn error_of(app: &axum::Router, path: &str) -> (StatusCode, Value) {
        send(app, "GET", path, None).await
    }

    #[tokio::test]
    async fn the_list_answers_with_the_newest_entries_and_takes_every_kind_of_page() {
        let (_env, app, _state) = seeded().await;
        let (status, page) = send(&app, "GET", "/api/logs?page_size=2", None).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!((page["total"].clone(), page["items"][0]["message"].clone()), (json!(5), json!("m4")));
        let older = page["older_cursor"].as_str().unwrap();
        let (_, next) = send(&app, "GET", &format!("/api/logs?page_size=2&cursor={older}"), None).await;
        assert_eq!(next["items"][0]["message"], "m2");
        let (_, at) = send(&app, "GET", "/api/logs?at=2026-01-15T08:00:01&page_size=1", None).await;
        assert_eq!(at["items"][0]["message"], "m1");
        let (_, by_day) = send(&app, "GET", "/api/logs?at=2026-01-15&page_size=1&count=false", None).await;
        assert_eq!(by_day["items"][0]["message"], "m4");
        let (_, flows) = send(&app, "GET", "/api/logs/iflows", None).await;
        assert_eq!(flows, json!({"items": ["Flow"]}));
        let id = page["items"][0]["id"].as_i64().unwrap();
        let (status, entry) = send(&app, "GET", &format!("/api/logs/{id}"), None).await;
        assert_eq!((status, entry["raw_line"].clone()), (StatusCode::OK, json!("raw")));
    }

    #[tokio::test]
    async fn bad_questions_are_refused_with_the_messages_of_the_python_backend() {
        let (_env, app, _state) = seeded().await;
        let detail = |text: &str| (StatusCode::UNPROCESSABLE_ENTITY, json!({"detail": text}));
        assert_eq!(
            error_of(&app, "/api/logs?date_from=yesterday").await,
            detail("date_from must be an ISO date or datetime")
        );
        assert_eq!(
            error_of(&app, "/api/logs?date_to=2026-13-01").await,
            detail("date_to must be an ISO date or datetime")
        );
        assert_eq!(error_of(&app, "/api/logs?at=nope").await, detail("at must be an ISO date or datetime"));
        assert_eq!(
            error_of(&app, "/api/logs?date_from=2026-02-01&date_to=2026-01-01").await,
            detail("date_from must be earlier than or equal to date_to")
        );
        assert_eq!(
            error_of(&app, "/api/logs?page=1&at=2026-01-01").await,
            detail("Use only one of page, cursor and at")
        );
        assert_eq!(
            error_of(&app, "/api/logs?cursor=o20260115T080000_1&at=2026-01-01").await,
            detail("Use only one of page, cursor and at")
        );
        assert_eq!(
            error_of(&app, "/api/logs?cursor=zzz").await,
            detail("cursor is invalid: pass newer_cursor or older_cursor of an answer")
        );
        for path in [
            "/api/logs?page=0",
            "/api/logs?page=1000001",
            "/api/logs?page=x",
            "/api/logs?page_size=0",
            "/api/logs?page_size=501",
            "/api/logs?count=maybe",
        ] {
            let (status, body) = error_of(&app, path).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{path}");
            assert_eq!(body["detail"][0]["loc"][0], "query", "{path}");
        }
        let long = format!("/api/logs?cursor=o{}", "1".repeat(43));
        assert_eq!(error_of(&app, &long).await.1["detail"][0]["type"], "string_too_long");
        let (status, body) = error_of(&app, "/api/logs/abc").await;
        assert_eq!(
            (status, body["detail"][0]["loc"].clone()),
            (StatusCode::UNPROCESSABLE_ENTITY, json!(["path", "entry_id"]))
        );
        assert_eq!(
            error_of(&app, "/api/logs/99999999").await,
            (StatusCode::NOT_FOUND, json!({"detail": "Entry not found"}))
        );
        assert_eq!(error_of(&app, "/api/logs/9223372036854775808").await.0, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn an_empty_database_answers_with_empty_lists() {
        let env = frontend();
        let app = app(&env, &[]).await;
        let (status, page) = send(&app, "GET", "/api/logs", None).await;
        assert_eq!((status, page["items"].clone(), page["total"].clone()), (StatusCode::OK, json!([]), json!(0)));
        assert_eq!(send(&app, "GET", "/api/logs/iflows", None).await.1, json!({"items": []}));
    }
}
