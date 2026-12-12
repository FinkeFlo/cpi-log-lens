//! `/api/tenants`: create, list, update, delete and the connection tests (`backend/app/api/tenants.py`).

use crate::AppState;
use crate::error::ApiError;
use crate::repo::tenants as repo;
use crate::repo::tenants::Tenant;
use crate::schemas::{ConnectionTest, TenantCreate, is_blank_or_masked};
use crate::services::tenants::{self as service, Check};
use crate::validation::{Body, query_bool};
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, post, put};
use axum::{Json, Router};
use serde_json::{Value, json};
use std::collections::HashMap;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/tenants", get(list).post(create))
        // `test` is a valid tenant id, and a static route hides `/api/tenants/{tenant_id}` for every method: PUT and
        // DELETE must still reach a tenant that is called `test` (as in the Python backend), only POST is the test.
        .route("/api/tenants/test", post(test_details).put(update_test).delete(remove_test))
        .route("/api/tenants/{tenant_id}", put(update).delete(remove))
        .route("/api/tenants/{tenant_id}/test", post(test_saved))
}

const TEST_TENANT: &str = "test";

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
    // The id in the path is the tenant that changes; the form never pre-fills the stored secret.
    let mut details = body.details;
    if is_blank_or_masked(&details.client_secret) {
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
    let deleted = service::delete(&state, &tenant_id, purge).await?;
    state.schedules.reload().await?; // the schedules may have lost a tenant, or gone
    Ok(Json(json!({
        "ok": true,
        "deleted_entries": deleted.entries,
        "schedules_changed": deleted.schedules_changed,
        "schedules_deleted": deleted.schedules_deleted,
    })))
}

/// `PUT /api/tenants/test`: the update of the tenant called `test`.
async fn update_test(state: State<AppState>, body: Body<TenantCreate>) -> Result<Json<Value>, ApiError> {
    update(state, Path(TEST_TENANT.to_owned()), body).await
}

/// `DELETE /api/tenants/test`: the deletion of the tenant called `test`.
async fn remove_test(state: State<AppState>, query: Query<HashMap<String, String>>) -> Result<Json<Value>, ApiError> {
    remove(state, Path(TEST_TENANT.to_owned()), query).await
}

/// The start of a token (12 characters, not bytes) with an ellipsis: enough to see that a token came, not to use it.
fn token_preview(token: &str) -> String {
    format!("{}…", token.chars().take(12).collect::<String>())
}

/// The connection check of a tenant, or its failure as the 502 answer: `detail` (message and hint), `kind`, `step`
/// (`token` or `api`), `message`, `hint` and the CPI side's `upstream_status`.
async fn check(state: &AppState, tenant: &Tenant) -> Result<Check, ApiError> {
    service::check_connection(&state.cpi, tenant).await.map_err(|failed| {
        let problem = failed.problem;
        ApiError::bad_gateway(json!({
            "detail": problem.text(),
            "kind": problem.kind,
            "step": failed.step.as_str(),
            "message": problem.message,
            "hint": problem.hint,
            "upstream_status": problem.status,
        }))
    })
}

/// Tests connection details before they are saved, like the test of a saved tenant. Without a client secret (empty
/// or masked) the stored secret of tenant `id` is used, but only with that tenant's saved URLs.
async fn test_details(
    State(state): State<AppState>,
    Body(body): Body<ConnectionTest>,
) -> Result<Json<Value>, ApiError> {
    let mut client_secret = body.client_secret;
    if is_blank_or_masked(&client_secret) {
        let stored = match body.id.clone() {
            Some(id) => state.db.read(move |conn| repo::get(conn, &id)).await?,
            None => None,
        };
        let unprocessable = |detail| ApiError::new(StatusCode::UNPROCESSABLE_ENTITY, detail);
        let stored = stored.ok_or_else(|| unprocessable("Enter the client secret."))?;
        if (&stored.api_url, &stored.oauth_url) != (&body.api_url, &body.oauth_url) {
            return Err(unprocessable(
                "Enter the client secret to test changed URLs: the saved secret is only sent to the saved URLs.",
            ));
        }
        client_secret = stored.client_secret;
    }
    let tenant = Tenant {
        id: body.id.unwrap_or_default(),
        name: String::new(),
        api_url: body.api_url,
        oauth_url: body.oauth_url,
        client_id: body.client_id,
        client_secret,
        created_at: None,
    };
    let found = check(&state, &tenant).await?;
    Ok(Json(json!({ "ok": true, "trace_files": found.trace_files })))
}

/// Tests the connection of a saved tenant: requests an OAuth token, then lists the trace log files (which needs a
/// role that may read log files). 200 with the number of trace log files when both work, 502 with a readable
/// reason when not. The demo tenant needs no connection.
async fn test_saved(State(state): State<AppState>, Path(tenant_id): Path<String>) -> Result<Json<Value>, ApiError> {
    let tenant = state.db.read(move |conn| repo::get(conn, &tenant_id)).await?.ok_or_else(not_found)?;
    if crate::cpi::is_demo(&tenant.api_url) {
        return Ok(Json(json!({ "ok": true, "demo": true })));
    }
    let found = check(&state, &tenant).await?;
    let preview = token_preview(&found.token);
    Ok(Json(json!({ "ok": true, "trace_files": found.trace_files, "token_preview": preview })))
}

#[cfg(test)]
mod tests {
    use crate::cpi::fake::{FakeCpi, FakeFile};
    use crate::test_support::{Env, app, frontend, send, send_raw};
    use axum::Router;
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

    // ── connection test ──

    /// `base` with the fields of `overrides` set (or replaced).
    fn merged(mut base: Value, overrides: Value) -> Value {
        base.as_object_mut().unwrap().extend(overrides.as_object().unwrap().clone());
        base
    }

    /// The app and a fake CPI with two trace files and one HTTP file; the tenant `mock` points to it.
    async fn with_tenant() -> (Env, Router, FakeCpi) {
        let env = frontend();
        let app = app(&env, &[]).await;
        let fake = FakeCpi::start().await.unwrap();
        for name in ["trace_a.log", "trace_b.log"] {
            fake.add(name, FakeFile::lines(&["one".to_owned()]));
        }
        fake.add("http_a.log", FakeFile::lines(&["one".to_owned()]).log_type("http"));
        let tenant = body(json!({
            "id": "mock", "api_url": fake.url(), "oauth_url": fake.oauth_url(), "client_id": "client",
            "client_secret": "secret",
        }));
        assert_eq!(send(&app, "POST", "/api/tenants", Some(tenant)).await.0, StatusCode::CREATED);
        (env, app, fake)
    }

    /// Unsaved connection details that point to the fake.
    fn details(fake: &FakeCpi, overrides: Value) -> Value {
        let base = json!({
            "api_url": fake.url(), "oauth_url": fake.oauth_url(), "client_id": "client", "client_secret": "secret",
        });
        merged(base, overrides)
    }

    #[test]
    fn the_token_preview_is_the_first_12_characters() {
        assert_eq!(super::token_preview("abcdefghijklmnopqrstuvwxyz"), "abcdefghijkl…");
        assert_eq!(super::token_preview("short"), "short…");
        assert_eq!(super::token_preview(""), "…");
        // characters, not bytes: a cut inside a multi-byte character would panic
        assert_eq!(super::token_preview("äöüäöüäöüäöüäöü"), "äöüäöüäöüäöü…");
    }

    #[tokio::test]
    async fn a_saved_tenant_is_tested_with_a_token_and_the_count_of_trace_files() {
        let (_env, app, fake) = with_tenant().await;
        let (status, answer) = send(&app, "POST", "/api/tenants/mock/test", None).await;
        let expected = json!({"ok": true, "trace_files": 2, "token_preview": "fake-token…"});
        assert_eq!((status, answer), (StatusCode::OK, expected));
        assert_eq!(fake.requests(), ["token", "list"]);
    }

    #[tokio::test]
    async fn the_demo_tenant_needs_no_test_and_an_unknown_tenant_is_404() {
        let env = frontend();
        let app = app(&env, &[]).await;
        let (status, answer) = send(&app, "POST", "/api/tenants/ghost/test", None).await;
        assert_eq!((status, answer), (StatusCode::NOT_FOUND, json!({"detail": "Tenant not found"})));
        assert_eq!(send(&app, "POST", "/api/demo", None).await.0, StatusCode::OK);
        let (status, answer) = send(&app, "POST", "/api/tenants/demo/test", None).await;
        assert_eq!((status, answer), (StatusCode::OK, json!({"ok": true, "demo": true})));
    }

    #[tokio::test]
    async fn unsaved_details_are_tested_without_a_token_preview() {
        let (_env, app, fake) = with_tenant().await;
        let expected = (StatusCode::OK, json!({"ok": true, "trace_files": 2}));
        assert_eq!(send(&app, "POST", "/api/tenants/test", Some(details(&fake, json!({})))).await, expected);
        // the id is optional and may be null
        let with_null = details(&fake, json!({"id": null}));
        assert_eq!(send(&app, "POST", "/api/tenants/test", Some(with_null)).await, expected);
        assert_eq!(fake.requests(), ["token", "list", "token", "list"]);
    }

    #[tokio::test]
    async fn the_entered_credentials_are_what_the_cpi_gets() {
        let (_env, app, fake) = with_tenant().await;
        fake.set_credentials("client", "secret");
        let test = |overrides: Value| send(&app, "POST", "/api/tenants/test", Some(details(&fake, overrides)));
        assert_eq!(test(json!({})).await.0, StatusCode::OK);
        let (status, answer) = test(json!({"client_secret": "wrong"})).await;
        assert_eq!((status, answer["kind"].as_str()), (StatusCode::BAD_GATEWAY, Some("invalid_credentials")));
        let (status, answer) = test(json!({"client_id": "someone"})).await;
        assert_eq!((status, answer["kind"].as_str()), (StatusCode::BAD_GATEWAY, Some("invalid_credentials")));
    }

    #[tokio::test]
    async fn without_a_secret_the_stored_one_is_used_for_the_saved_urls() {
        let (_env, app, fake) = with_tenant().await;
        fake.set_credentials("client", "secret");
        for blank in ["", "••••••••", "•"] {
            let form = details(&fake, json!({"id": "mock", "client_secret": blank}));
            let (status, answer) = send(&app, "POST", "/api/tenants/test", Some(form)).await;
            assert_eq!((status, answer), (StatusCode::OK, json!({"ok": true, "trace_files": 2})), "{blank:?}");
        }
        // the secret may be left out of the body altogether
        let mut form = details(&fake, json!({"id": "mock"}));
        form.as_object_mut().unwrap().remove("client_secret");
        assert_eq!(send(&app, "POST", "/api/tenants/test", Some(form)).await.0, StatusCode::OK);
        // a typed secret wins over the stored one
        let form = details(&fake, json!({"id": "mock", "client_secret": "wrong"}));
        assert_eq!(send(&app, "POST", "/api/tenants/test", Some(form)).await.0, StatusCode::BAD_GATEWAY);
    }

    #[tokio::test]
    async fn the_stored_secret_is_never_sent_to_other_urls() {
        let (_env, app, fake) = with_tenant().await;
        let detail = "Enter the client secret to test changed URLs: the saved secret is only sent to the saved URLs.";
        for changed in [
            json!({"api_url": "https://elsewhere.example.com"}),
            json!({"oauth_url": "https://elsewhere.example.com/oauth/token"}),
            json!({"api_url": format!("{}/", fake.url())}),
        ] {
            let form = details(&fake, merged(json!({"id": "mock", "client_secret": ""}), changed.clone()));
            let (status, answer) = send(&app, "POST", "/api/tenants/test", Some(form)).await;
            assert_eq!((status, answer), (StatusCode::UNPROCESSABLE_ENTITY, json!({"detail": detail})), "{changed}");
        }
        assert_eq!(fake.requests(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn unsaved_details_without_a_secret_need_a_saved_tenant_to_take_it_from() {
        let (_env, app, fake) = with_tenant().await;
        let expected = (StatusCode::UNPROCESSABLE_ENTITY, json!({"detail": "Enter the client secret."}));
        for form in [
            details(&fake, json!({"client_secret": ""})),
            details(&fake, json!({"client_secret": "••••"})),
            details(&fake, json!({"id": null, "client_secret": ""})),
            details(&fake, json!({"id": "ghost", "client_secret": ""})),
            details(&fake, json!({"id": "ghost", "client_secret": "••••••••"})),
        ] {
            assert_eq!(send(&app, "POST", "/api/tenants/test", Some(form.clone())).await, expected, "{form}");
        }
        let mut form = details(&fake, json!({}));
        form.as_object_mut().unwrap().remove("client_secret");
        assert_eq!(send(&app, "POST", "/api/tenants/test", Some(form)).await, expected);
        assert_eq!(fake.requests(), Vec::<String>::new());
    }

    #[tokio::test]
    async fn an_invalid_test_body_is_a_validation_error_and_sends_nothing() {
        let (_env, app, fake) = with_tenant().await;
        for (overrides, field) in [
            (json!({"api_url": "nope"}), "api_url"),
            (json!({"api_url": "ftp://x.example"}), "api_url"),
            (json!({"api_url": format!("https://{}", "a".repeat(500))}), "api_url"),
            (json!({"oauth_url": "https://has space.example"}), "oauth_url"),
            (json!({"oauth_url": 5}), "oauth_url"),
            (json!({"client_id": ""}), "client_id"),
            (json!({"client_id": "c".repeat(501)}), "client_id"),
            (json!({"client_secret": "s".repeat(2001)}), "client_secret"),
            (json!({"client_secret": 5}), "client_secret"),
            (json!({"id": "Not Valid"}), "id"),
            (json!({"id": ""}), "id"),
            (json!({"id": "x".repeat(33)}), "id"),
            (json!({"id": 5}), "id"),
        ] {
            let form = details(&fake, overrides.clone());
            let (status, answer) = send(&app, "POST", "/api/tenants/test", Some(form)).await;
            assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{overrides}");
            assert_eq!(answer["detail"][0]["loc"], json!(["body", field]), "{overrides}");
            assert!(!answer.to_string().contains(&"s".repeat(50)), "a secret is not echoed back");
        }
        let (status, answer) = send(&app, "POST", "/api/tenants/test", Some(json!({}))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        let missing: Vec<_> = answer["detail"].as_array().unwrap().iter().map(|e| e["loc"][1].clone()).collect();
        assert_eq!(missing, ["api_url", "oauth_url", "client_id"]);
        assert_eq!(fake.requests(), Vec::<String>::new());
    }

    type Setup = fn(&FakeCpi);

    #[tokio::test]
    async fn a_failed_test_says_what_failed_and_where() {
        let cases: [(Setup, &str, &str, Option<u64>); 14] = [
            (|f| f.set_token_status(401), "invalid_credentials", "token", Some(401)),
            (|f| f.set_token_status(404), "not_found", "token", Some(404)),
            (|f| f.set_token_status(429), "rate_limited", "token", Some(429)),
            (|f| f.set_token_status(500), "server_error", "token", Some(500)),
            (|f| f.set_token_status(302), "redirect", "token", Some(302)),
            (|f| f.set_token_status(418), "failed", "token", Some(418)),
            (|f| f.set_list_status(401), "token_rejected", "api", Some(401)),
            (|f| f.set_list_status(403), "missing_role", "api", Some(403)),
            (|f| f.set_list_status(404), "not_found", "api", Some(404)),
            (|f| f.set_list_status(429), "rate_limited", "api", Some(429)),
            (|f| f.set_list_status(500), "server_error", "api", Some(500)),
            (|f| f.set_token_body("<html>Sign in</html>"), "unexpected_response", "token", None),
            (|f| f.set_token_body(r#"{"no_token": true}"#), "unexpected_response", "token", None),
            (|f| f.set_list_body("<html>Sign in</html>"), "unexpected_response", "api", None),
        ];
        for (setup, kind, step, upstream_status) in cases {
            let (_env, app, fake) = with_tenant().await;
            setup(&fake);
            let (status, answer) = send(&app, "POST", "/api/tenants/mock/test", None).await;
            assert_eq!(status, StatusCode::BAD_GATEWAY, "{kind} {step}: {answer}");
            assert_eq!((answer["kind"].as_str(), answer["step"].as_str()), (Some(kind), Some(step)), "{answer}");
            assert_eq!(answer["upstream_status"].as_u64(), upstream_status, "{kind} {step}");
            let (message, hint) = (answer["message"].as_str().unwrap(), answer["hint"].as_str().unwrap());
            assert!(!message.is_empty() && !hint.is_empty(), "{answer}");
            assert_eq!(answer["detail"], format!("{message} {hint}"));
            assert_eq!(answer.as_object().unwrap().len(), 6, "{answer}");
            // the unsaved details of the same tenant fail in the same way
            let form = details(&fake, json!({"id": "mock", "client_secret": ""}));
            let (status, again) = send(&app, "POST", "/api/tenants/test", Some(form)).await;
            assert_eq!((status, again), (StatusCode::BAD_GATEWAY, answer), "{kind} {step}");
        }
    }

    #[tokio::test]
    async fn the_api_is_only_tried_after_the_token_worked() {
        let (_env, app, fake) = with_tenant().await;
        fake.set_list_status(500);
        send(&app, "POST", "/api/tenants/mock/test", None).await;
        assert_eq!(fake.requests(), ["token", "list"]);
        let (_env, app, fake) = with_tenant().await;
        fake.set_token_status(401);
        send(&app, "POST", "/api/tenants/mock/test", None).await;
        assert_eq!(fake.requests(), ["token"]);
    }

    #[tokio::test]
    async fn a_failing_request_is_not_repeated_by_the_test() {
        let (_env, app, fake) = with_tenant().await;
        fake.set_list_status(500); // a status the fetch retries
        send(&app, "POST", "/api/tenants/mock/test", None).await;
        assert_eq!(fake.count("list"), 1);
    }

    #[tokio::test]
    async fn an_unreachable_host_and_invalid_urls_are_502_without_an_upstream_status() {
        let env = frontend();
        let app = app(&env, &[]).await;
        let form = |overrides: Value| {
            let base = json!({
                "api_url": "http://127.0.0.1:9", "oauth_url": "http://127.0.0.1:9/oauth/token",
                "client_id": "c", "client_secret": "s",
            });
            merged(base, overrides)
        };
        let cases = [
            (form(json!({})), "unreachable", "token"),
            (form(json!({"oauth_url": "https://[::1/x"})), "invalid_url", "token"),
        ];
        for (body, kind, step) in cases {
            let (status, answer) = send(&app, "POST", "/api/tenants/test", Some(body)).await;
            assert_eq!(status, StatusCode::BAD_GATEWAY, "{answer}");
            assert_eq!((answer["kind"].as_str(), answer["step"].as_str()), (Some(kind), Some(step)), "{answer}");
            assert_eq!(answer["upstream_status"], Value::Null);
        }
    }

    #[tokio::test]
    async fn an_invalid_api_url_fails_at_the_api_step_after_a_good_token() {
        let (_env, app, fake) = with_tenant().await;
        let form = details(&fake, json!({"api_url": "https://[::1/x"}));
        let (status, answer) = send(&app, "POST", "/api/tenants/test", Some(form)).await;
        assert_eq!(status, StatusCode::BAD_GATEWAY, "{answer}");
        assert_eq!((answer["kind"].as_str(), answer["step"].as_str()), (Some("invalid_url"), Some("api")));
        assert_eq!(fake.requests(), ["token"]);
    }

    #[tokio::test]
    async fn the_secret_is_shown_nowhere_in_the_answers_of_a_failed_test() {
        let (_env, app, fake) = with_tenant().await;
        fake.set_token_status(401);
        let secret = "s3cret-marker-7731";
        let (_, saved) = send(&app, "POST", "/api/tenants/mock/test", None).await;
        let form = details(&fake, json!({"client_secret": secret}));
        let (_, unsaved) = send(&app, "POST", "/api/tenants/test", Some(form)).await;
        fake.set_token_status(200);
        fake.set_list_status(500);
        let (_, listing) = send(&app, "POST", "/api/tenants/mock/test", None).await;
        for text in [saved.to_string(), unsaved.to_string(), listing.to_string()] {
            assert!(!text.contains(secret) && !text.contains("secret\""), "{text}");
        }
    }

    #[tokio::test]
    async fn in_mock_mode_a_saved_tenant_is_tested_against_the_built_in_fake() {
        let env = frontend();
        let app = app(&env, &[("MOCK", "true")]).await;
        let tenant = body(json!({"id": "real", "api_url": "https://cpi.invalid"}));
        assert_eq!(send(&app, "POST", "/api/tenants", Some(tenant)).await.0, StatusCode::CREATED);
        let (status, answer) = send(&app, "POST", "/api/tenants/real/test", None).await;
        assert_eq!(status, StatusCode::OK, "{answer}");
        assert_eq!((&answer["trace_files"], &answer["token_preview"]), (&json!(1), &json!("fake-token…")));
    }

    #[tokio::test]
    async fn a_tenant_called_test_is_still_created_changed_tested_and_deleted() {
        let (_env, app, fake) = with_tenant().await;
        let tenant = body(json!({
            "id": "test", "name": "Test", "api_url": fake.url(), "oauth_url": fake.oauth_url(),
            "client_id": "client", "client_secret": "secret",
        }));
        assert_eq!(send(&app, "POST", "/api/tenants", Some(tenant.clone())).await.0, StatusCode::CREATED);
        // PUT and DELETE on /api/tenants/test belong to the tenant, only POST is the test of unsaved details
        let renamed = merged(tenant, json!({"name": "Renamed", "client_secret": ""}));
        assert_eq!(send(&app, "PUT", "/api/tenants/test", Some(renamed)).await, (StatusCode::OK, json!({"ok": true})));
        let names = |listed: Value| -> Vec<String> {
            listed.as_array().unwrap().iter().map(|t| format!("{}:{}", t["id"], t["name"])).collect()
        };
        let listed = send(&app, "GET", "/api/tenants", None).await.1;
        assert_eq!(names(listed), ["\"mock\":\"Acme\"", "\"test\":\"Renamed\""]);
        let (status, answer) = send(&app, "PUT", "/api/tenants/test", Some(body(json!({"api_url": "nope"})))).await;
        assert_eq!((status, &answer["detail"][0]["loc"][1]), (StatusCode::UNPROCESSABLE_ENTITY, &json!("api_url")));
        let (status, answer) = send(&app, "POST", "/api/tenants/test/test", None).await;
        let expected = json!({"ok": true, "trace_files": 2, "token_preview": "fake-token…"});
        assert_eq!((status, answer), (StatusCode::OK, expected));
        let (status, answer) = send(&app, "POST", "/api/tenants/test", Some(details(&fake, json!({})))).await;
        assert_eq!((status, answer), (StatusCode::OK, json!({"ok": true, "trace_files": 2})));
        assert_eq!(send(&app, "GET", "/api/tenants/test", None).await.0, StatusCode::METHOD_NOT_ALLOWED);
        let (status, answer) = send(&app, "DELETE", "/api/tenants/test?purge=maybe", None).await;
        assert_eq!(
            (status, &answer["detail"][0]["loc"]),
            (StatusCode::UNPROCESSABLE_ENTITY, &json!(["query", "purge"]))
        );
        let deleted = json!({"ok": true, "deleted_entries": 0, "schedules_changed": 0, "schedules_deleted": 0});
        assert_eq!(send(&app, "DELETE", "/api/tenants/test", None).await, (StatusCode::OK, deleted));
        let (status, answer) = send(&app, "DELETE", "/api/tenants/test", None).await;
        assert_eq!((status, answer), (StatusCode::NOT_FOUND, json!({"detail": "Tenant not found"})));
        assert_eq!(names(send(&app, "GET", "/api/tenants", None).await.1), ["\"mock\":\"Acme\""]);
        let (status, answer) = send(&app, "PUT", "/api/tenants/test", Some(body(json!({"id": "test"})))).await;
        assert_eq!((status, answer), (StatusCode::NOT_FOUND, json!({"detail": "Tenant not found"})));
    }
}
