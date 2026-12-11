//! `/api/tenants`: create, list, update and delete (`backend/app/api/tenants.py`). The connection tests come with
//! the CPI client (phase 4).

use crate::AppState;
use crate::error::ApiError;
use crate::repo::tenants as repo;
use crate::schemas::{TenantCreate, is_blank_or_masked};
use crate::services::tenants as service;
use crate::validation::{Body, query_bool};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, put};
use axum::{Json, Router};
use serde_json::{Value, json};
use std::collections::HashMap;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/tenants", get(list).post(create))
        .route("/api/tenants/{tenant_id}", put(update).delete(remove))
}

fn not_found() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "Tenant not found")
}

async fn list(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let tenants = state.db.read(repo::list).await?;
    Ok(Json(tenants.iter().map(repo::Tenant::masked_json).collect()))
}

async fn create(
    State(state): State<AppState>,
    Body(body): Body<TenantCreate>,
) -> Result<(StatusCode, Json<Value>), ApiError> {
    if body.details.client_secret.is_empty() {
        return Err(ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, "client_secret is required"));
    }
    state.db.write(move |conn| repo::upsert(conn, &body.id, &body.details)).await?;
    Ok((StatusCode::CREATED, Json(json!({ "ok": true }))))
}

async fn update(
    State(state): State<AppState>,
    Path(tenant_id): Path<String>,
    Body(body): Body<TenantCreate>,
) -> Result<Json<Value>, ApiError> {
    let id = tenant_id.clone();
    let existing = state.db.read(move |conn| repo::get(conn, &id)).await?.ok_or_else(not_found)?;
    // The id in the path is the tenant that changes; the form never pre-fills the stored secret. The stored secret
    // is only ever sent to the saved URLs, so it is not kept for other ones.
    let mut details = body.details;
    if is_blank_or_masked(&details.client_secret) {
        if (&existing.api_url, &existing.oauth_url) != (&details.api_url, &details.oauth_url) {
            return Err(ApiError::new(
                StatusCode::UNPROCESSABLE_ENTITY,
                "Enter the client secret to save changed URLs: the saved secret is only sent to the saved URLs.",
            ));
        }
        details.client_secret = existing.client_secret;
    }
    state.db.write(move |conn| repo::upsert(conn, &tenant_id, &details)).await?;
    Ok(Json(json!({ "ok": true })))
}

/// Deletes a tenant; schedules no longer include it. Its log entries, import bookkeeping and downloaded files are
/// kept unless `purge=true`. With purge, the data of a tenant that was deleted earlier can be removed as well.
async fn remove(
    State(state): State<AppState>,
    Path(tenant_id): Path<String>,
    Query(query): Query<HashMap<String, String>>,
) -> Result<Json<Value>, ApiError> {
    let purge = query.get("purge").map_or(Ok(false), |text| query_bool("purge", text))?;
    if !purge {
        let id = tenant_id.clone();
        state.db.read(move |conn| repo::get(conn, &id)).await?.ok_or_else(not_found)?;
    }
    let deleted = service::delete(&state.db, &state.settings, &tenant_id, purge).await?;
    Ok(Json(json!({
        "ok": true,
        "deleted_entries": deleted.entries,
        "schedules_changed": deleted.schedules_changed,
        "schedules_deleted": deleted.schedules_deleted,
    })))
}

#[cfg(test)]
mod tests {
    use crate::test_support::{app, frontend, send, send_raw};
    use axum::http::StatusCode;
    use serde_json::{Value, json};
    use std::time::Duration;

    fn body(overrides: Value) -> Value {
        let mut body = json!({
            "id": "acme", "name": "Acme", "api_url": "https://acme.example.com",
            "oauth_url": "https://acme.example.com/oauth/token", "client_id": "c1", "client_secret": "s3cret-value",
        });
        body.as_object_mut().unwrap().extend(overrides.as_object().unwrap().clone());
        body
    }

    #[tokio::test]
    async fn a_tenant_is_created_listed_with_a_masked_secret_and_stored_with_the_real_one() {
        let env = frontend();
        let state = env.state(&[]).await;
        let app = crate::router(state.clone());
        let (status, created) = send(&app, "POST", "/api/tenants", Some(body(json!({})))).await;
        assert_eq!((status, created), (StatusCode::CREATED, json!({"ok": true})));
        let (status, listed) = send(&app, "GET", "/api/tenants", None).await;
        assert_eq!(status, StatusCode::OK);
        let tenants = listed.as_array().unwrap();
        assert_eq!(tenants.len(), 1);
        assert_eq!((tenants[0]["id"].as_str(), tenants[0]["client_secret"].as_str()), (Some("acme"), Some("••••••••")));
        assert!(tenants[0]["created_at"].as_str().is_some_and(|t| !t.is_empty()));
        assert!(!listed.to_string().contains("s3cret-value"));
        let stored = state.db.read(|c| crate::repo::tenants::get(c, "acme")).await.unwrap().unwrap();
        assert_eq!(stored.client_secret, "s3cret-value");
        state.db.close(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn a_secret_is_required_to_create_but_not_to_update() {
        let env = frontend();
        let app = app(&env, &[]).await;
        let (status, error) = send(&app, "POST", "/api/tenants", Some(body(json!({"client_secret": ""})))).await;
        assert_eq!((status, error), (StatusCode::UNPROCESSABLE_ENTITY, json!({"detail": "client_secret is required"})));
        assert_eq!(send(&app, "GET", "/api/tenants", None).await.1, json!([]));
    }

    #[tokio::test]
    async fn an_update_keeps_the_stored_secret_unless_a_new_one_comes() {
        let env = frontend();
        let state = env.state(&[]).await;
        let app = crate::router(state.clone());
        send(&app, "POST", "/api/tenants", Some(body(json!({})))).await;
        let secret =
            || async { state.db.read(|c| crate::repo::tenants::get(c, "acme")).await.unwrap().unwrap().client_secret };
        for blank in ["", "••••••••"] {
            let update = body(json!({"name": "Renamed", "client_secret": blank}));
            let (status, answer) = send(&app, "PUT", "/api/tenants/acme", Some(update)).await;
            assert_eq!((status, answer), (StatusCode::OK, json!({"ok": true})));
            assert_eq!(secret().await, "s3cret-value", "{blank:?}");
        }
        assert_eq!(send(&app, "GET", "/api/tenants", None).await.1[0]["name"], "Renamed");
        send(&app, "PUT", "/api/tenants/acme", Some(body(json!({"client_secret": "another"})))).await;
        assert_eq!(secret().await, "another");
        state.db.close(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn a_blank_or_masked_secret_is_not_kept_for_changed_urls() {
        let env = frontend();
        let state = env.state(&[]).await;
        let app = crate::router(state.clone());
        send(&app, "POST", "/api/tenants", Some(body(json!({})))).await;
        let expected = json!({
            "detail": "Enter the client secret to save changed URLs: the saved secret is only sent to the saved URLs."
        });
        for field in ["api_url", "oauth_url"] {
            for blank in ["", "••••••••"] {
                let update =
                    body(json!({"name": "Renamed", "client_secret": blank, field: "https://elsewhere.example"}));
                let (status, error) = send(&app, "PUT", "/api/tenants/acme", Some(update)).await;
                assert_eq!((status, error), (StatusCode::UNPROCESSABLE_ENTITY, expected.clone()), "{field} {blank:?}");
            }
        }
        // nothing changed: neither the details nor the stored secret
        let stored = state.db.read(|c| crate::repo::tenants::get(c, "acme")).await.unwrap().unwrap();
        assert_eq!(
            (stored.name.as_str(), stored.api_url.as_str(), stored.oauth_url.as_str(), stored.client_secret.as_str()),
            ("Acme", "https://acme.example.com", "https://acme.example.com/oauth/token", "s3cret-value")
        );
        // a new secret may come with new URLs
        let update = body(json!({"api_url": "https://elsewhere.example", "client_secret": "another"}));
        assert_eq!(send(&app, "PUT", "/api/tenants/acme", Some(update)).await.0, StatusCode::OK);
        let stored = state.db.read(|c| crate::repo::tenants::get(c, "acme")).await.unwrap().unwrap();
        assert_eq!((stored.api_url.as_str(), stored.client_secret.as_str()), ("https://elsewhere.example", "another"));
        state.db.close(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn the_id_in_the_path_is_the_tenant_that_changes() {
        let env = frontend();
        let app = app(&env, &[]).await;
        for id in ["one", "two"] {
            send(&app, "POST", "/api/tenants", Some(body(json!({"id": id})))).await;
        }
        send(&app, "PUT", "/api/tenants/one", Some(body(json!({"id": "two", "name": "Renamed"})))).await;
        let (_, listed) = send(&app, "GET", "/api/tenants", None).await;
        let names: Vec<_> = listed
            .as_array()
            .unwrap()
            .iter()
            .map(|t| (t["id"].as_str().unwrap(), t["name"].as_str().unwrap()))
            .collect();
        assert_eq!(names, [("one", "Renamed"), ("two", "Acme")]);
    }

    #[tokio::test]
    async fn an_unknown_tenant_cannot_be_updated_and_an_invalid_body_is_refused_before_that() {
        let env = frontend();
        let app = app(&env, &[]).await;
        let (status, error) = send(&app, "PUT", "/api/tenants/ghost", Some(body(json!({})))).await;
        assert_eq!((status, error), (StatusCode::NOT_FOUND, json!({"detail": "Tenant not found"})));
        let (status, error) = send(&app, "PUT", "/api/tenants/ghost", Some(body(json!({"api_url": "nope"})))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(error["detail"][0]["loc"], json!(["body", "api_url"]));
    }

    #[tokio::test]
    async fn invalid_bodies_are_described_in_the_shape_of_fastapi() {
        let env = frontend();
        let app = app(&env, &[]).await;
        let (status, error) = send(&app, "POST", "/api/tenants", Some(json!({}))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(error["detail"].as_array().unwrap().len(), 6);
        let invalid = |error: &Value| error["detail"][0]["type"].as_str().unwrap().to_owned();
        let raw = |content_type: &'static str, text: &str| {
            send_raw(&app, "POST", "/api/tenants", Some((content_type, text.to_owned())))
        };
        for (content_type, text, kind) in [
            ("application/json", "not json", "json_invalid"),
            ("application/json", "[1]", "model_attributes_type"),
            ("text/plain", "{}", "model_attributes_type"),
        ] {
            let (status, answer) = raw(content_type, text).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{text}");
            assert_eq!(invalid(&serde_json::from_str(&answer).unwrap()), kind, "{text}");
        }
        let (status, answer) = send_raw(&app, "POST", "/api/tenants", None).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(invalid(&serde_json::from_str(&answer).unwrap()), "missing");
        // a secret that is too long is not echoed back
        let (_, error) =
            send(&app, "POST", "/api/tenants", Some(body(json!({"client_secret": "s".repeat(2001)})))).await;
        assert!(!error.to_string().contains(&"s".repeat(50)));
    }

    #[tokio::test]
    async fn deleting_a_tenant_answers_what_it_changed() {
        let env = frontend();
        let app = app(&env, &[]).await;
        let (status, error) = send(&app, "DELETE", "/api/tenants/ghost", None).await;
        assert_eq!((status, error), (StatusCode::NOT_FOUND, json!({"detail": "Tenant not found"})));
        send(&app, "POST", "/api/tenants", Some(body(json!({})))).await;
        let (status, answer) = send(&app, "DELETE", "/api/tenants/acme", None).await;
        let expected = json!({"ok": true, "deleted_entries": 0, "schedules_changed": 0, "schedules_deleted": 0});
        assert_eq!((status, answer), (StatusCode::OK, expected.clone()));
        assert_eq!(send(&app, "GET", "/api/tenants", None).await.1, json!([]));
        // the data of a tenant that is gone can still be purged
        assert_eq!(send(&app, "DELETE", "/api/tenants/acme?purge=true", None).await, (StatusCode::OK, expected));
    }

    #[tokio::test]
    async fn the_purge_parameter_is_a_boolean() {
        let env = frontend();
        let app = app(&env, &[]).await;
        send(&app, "POST", "/api/tenants", Some(body(json!({})))).await;
        let (status, error) = send(&app, "DELETE", "/api/tenants/acme?purge=maybe", None).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(error["detail"][0]["loc"], json!(["query", "purge"]));
        assert_eq!(send(&app, "GET", "/api/tenants", None).await.1.as_array().unwrap().len(), 1, "nothing was deleted");
        assert_eq!(send(&app, "DELETE", "/api/tenants/acme?purge=false", None).await.0, StatusCode::OK);
    }

    #[tokio::test]
    async fn without_a_database_the_api_answers_500_and_shows_no_details() {
        let env = frontend();
        let state = env.state(&[]).await;
        let db = state.db.clone();
        let app = crate::router(state);
        db.close(Duration::from_secs(1)).await;
        let (status, error) = send(&app, "GET", "/api/tenants", None).await;
        assert_eq!((status, error), (StatusCode::INTERNAL_SERVER_ERROR, json!({"detail": "Internal server error"})));
    }

    #[tokio::test]
    async fn a_wrong_method_on_a_tenant_path_answers_405() {
        let env = frontend();
        let app = app(&env, &[]).await;
        assert_eq!(send(&app, "PATCH", "/api/tenants/acme", None).await.0, StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(send(&app, "DELETE", "/api/tenants", None).await.0, StatusCode::METHOD_NOT_ALLOWED);
    }
}
