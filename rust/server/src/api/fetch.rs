//! The saved default of the fetch form (`backend/app/api/fetch.py`). Starting and watching fetch jobs follows in
//! phase 4.

use crate::AppState;
use crate::error::ApiError;
use crate::repo::settings;
use crate::schemas::DefaultFetchConfig;
use crate::validation::Body;
use axum::extract::State;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::{Value, json};

const DEFAULT_CONFIG_KEY: &str = "default_fetch_config";

pub fn routes() -> Router<AppState> {
    Router::new().route("/api/fetch/default-config", get(get_default_config).put(set_default_config))
}

/// The saved selection (tenants, log types, hours), or `null` when none was saved: the UI then starts from all
/// tenants and all log types.
async fn get_default_config(State(state): State<AppState>) -> Result<Json<Value>, ApiError> {
    let stored = state.db.read(|conn| settings::get(conn, DEFAULT_CONFIG_KEY)).await?;
    match stored {
        None => Ok(Json(Value::Null)),
        Some(text) => serde_json::from_str(&text).map(Json).map_err(|e| {
            tracing::error!(target: "cpi", "the saved fetch form default is not JSON: {e}");
            ApiError::internal()
        }),
    }
}

async fn set_default_config(
    State(state): State<AppState>,
    Body(config): Body<DefaultFetchConfig>,
) -> Result<Json<Value>, ApiError> {
    let text = config.to_json();
    state.db.write(move |conn| settings::set(conn, DEFAULT_CONFIG_KEY, &text)).await?;
    Ok(Json(json!({ "ok": true })))
}

#[cfg(test)]
mod tests {
    use crate::test_support::{app, frontend, send};
    use axum::http::StatusCode;
    use serde_json::json;

    #[tokio::test]
    async fn the_default_of_the_fetch_form_is_saved_and_read() {
        let env = frontend();
        let app = app(&env, &[]).await;
        assert_eq!(send(&app, "GET", "/api/fetch/default-config", None).await, (StatusCode::OK, json!(null)));
        let saved = json!({"tenants": ["a", "b"], "log_types": ["http"], "hours": 6});
        assert_eq!(
            send(&app, "PUT", "/api/fetch/default-config", Some(saved.clone())).await,
            (StatusCode::OK, json!({"ok": true}))
        );
        assert_eq!(send(&app, "GET", "/api/fetch/default-config", None).await.1, saved);
        let again = json!({"tenants": ["all"], "log_types": ["trace", "http"], "hours": 0});
        send(&app, "PUT", "/api/fetch/default-config", Some(again.clone())).await;
        assert_eq!(send(&app, "GET", "/api/fetch/default-config", None).await.1, again);
    }

    #[tokio::test]
    async fn the_default_has_defaults_of_its_own_and_invalid_ones_are_refused() {
        let env = frontend();
        let app = app(&env, &[]).await;
        assert_eq!(send(&app, "PUT", "/api/fetch/default-config", Some(json!({}))).await.0, StatusCode::OK);
        let expected = json!({"tenants": ["all"], "log_types": ["trace", "http"], "hours": 24});
        assert_eq!(send(&app, "GET", "/api/fetch/default-config", None).await.1, expected);
        let (status, error) =
            send(&app, "PUT", "/api/fetch/default-config", Some(json!({"hours": -1, "tenants": []}))).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(error["detail"].as_array().unwrap().len(), 2);
        assert_eq!(
            send(&app, "GET", "/api/fetch/default-config", None).await.1,
            expected,
            "the saved one is unchanged"
        );
    }

    #[tokio::test]
    async fn a_stored_default_that_is_not_json_answers_500() {
        let env = frontend();
        let state = env.state(&[]).await;
        state.db.write(|c| crate::repo::settings::set(c, "default_fetch_config", "{broken")).await.unwrap();
        let app = crate::router(state);
        let (status, error) = send(&app, "GET", "/api/fetch/default-config", None).await;
        assert_eq!((status, error), (StatusCode::INTERNAL_SERVER_ERROR, json!({"detail": "Internal server error"})));
    }
}
