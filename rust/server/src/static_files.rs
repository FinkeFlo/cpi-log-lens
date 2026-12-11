//! The web UI: the files of the frontend directory, served at `/`. Everything that is not a file answers
//! 404 in the shape of the API.

use crate::error::ApiError;
use axum::Router;
use axum::extract::Request;
use axum::http::Method;
use axum::response::IntoResponse;
use std::convert::Infallible;
use std::path::Path;
use tower::ServiceExt;
use tower_http::services::ServeDir;

async fn not_found() -> impl IntoResponse {
    ApiError::not_found()
}

/// The fallback of the router: the UI if `frontend_dir` exists, otherwise only 404s.
pub fn serve_ui<S: Clone + Send + Sync + 'static>(router: Router<S>, frontend_dir: &Path) -> Router<S> {
    if frontend_dir.is_dir() {
        let files = ServeDir::new(frontend_dir).append_index_html_on_directories(true).fallback(tower::service_fn(
            |_request: Request| async { Ok::<_, Infallible>(not_found().await.into_response()) },
        ));
        // Files are only read, never written: any other method is not allowed, as in the Python backend.
        router.fallback_service(tower::service_fn(move |request: Request| {
            let files = files.clone();
            async move {
                if matches!(*request.method(), Method::GET | Method::HEAD) {
                    files.oneshot(request).await.map(IntoResponse::into_response)
                } else {
                    Ok::<_, Infallible>(ApiError::method_not_allowed().into_response())
                }
            }
        }))
    } else {
        tracing::warn!(target: "cpi", "frontend directory {} not found: serving the API only", frontend_dir.display());
        router.fallback(not_found)
    }
}
