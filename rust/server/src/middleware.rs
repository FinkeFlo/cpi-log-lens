//! Network guards and the request log (`backend/app/api/middleware.py`).
//!
//! Safe defaults for an app on the user's machine without login:
//! - Only requests addressed to an allowed host name are served. This blocks DNS rebinding, where a web page
//!   re-points its own domain at 127.0.0.1.
//! - No CORS by default: the UI is served from the same origin, so other pages cannot read API responses.
//!   `CORS_ORIGINS` opts specific origins in.
//! - Writes coming from another origin are refused, because a page can still send simple cross-site requests.
//!
//! Order, outermost first: request log, cross-origin writes, CORS, allowed hosts.

use crate::config::Settings;
use crate::error::ApiError;
use axum::extract::{Request, State};
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use std::sync::Arc;
use std::time::Instant;
use tower_http::cors::{AllowOrigin, Any, CorsLayer};
use tracing::Level;

/// The host name of a `Host` header, without port: `localhost:8080` gives `localhost`, `[::1]:80` gives `::1`.
fn host_name(host: &str) -> &str {
    if let Some(rest) = host.strip_prefix('[') {
        return rest.split(']').next().unwrap_or(rest);
    }
    host.split(':').next().unwrap_or(host)
}

fn host_allowed(allowed: &[String], host: &str) -> bool {
    let name = host_name(host).to_ascii_lowercase();
    allowed.iter().any(|pattern| {
        let pattern = pattern.to_ascii_lowercase();
        match pattern.strip_prefix('*') {
            Some("") => true,                       // "*": every host
            Some(suffix) => name.ends_with(suffix), // "*.example.com": every subdomain
            None => pattern == name,
        }
    })
}

/// Requests for another host name are answered with 400 `Invalid host header`.
pub async fn allowed_hosts(State(settings): State<Arc<Settings>>, request: Request, next: Next) -> Response {
    let host = request.headers().get(header::HOST).and_then(|v| v.to_str().ok()).unwrap_or("");
    if host_allowed(&settings.allowed_hosts, host) {
        next.run(request).await
    } else {
        (StatusCode::BAD_REQUEST, "Invalid host header").into_response()
    }
}

/// CORS for the configured origins; `None` when there are none.
pub fn cors(settings: &Settings) -> Option<CorsLayer> {
    if settings.cors_origins.is_empty() {
        return None;
    }
    let origins: Vec<HeaderValue> =
        settings.cors_origins.iter().filter_map(|o| HeaderValue::from_str(o).ok()).collect();
    Some(CorsLayer::new().allow_origin(AllowOrigin::list(origins)).allow_methods(Any).allow_headers(Any))
}

/// The `host[:port]` of an origin such as `https://ui.example.com:8443`; empty when it has none (`null`).
fn origin_authority(origin: &str) -> &str {
    let Some((_, rest)) = origin.split_once("://") else {
        return "";
    };
    rest.split(['/', '?', '#']).next().unwrap_or("")
}

/// Browsers attach an `Origin` header to cross-site POST/PUT/DELETE requests, including plain form posts that
/// need no preflight. Such a request from any page other than this app's own origin is refused, so a web page
/// open in the same browser cannot create tenants, start fetches or clear the database. Requests without
/// `Origin` (curl, scripts, LLM tools) are not affected.
pub async fn reject_cross_origin_writes(
    State(settings): State<Arc<Settings>>,
    request: Request,
    next: Next,
) -> Response {
    if !matches!(*request.method(), Method::GET | Method::HEAD | Method::OPTIONS) {
        let origin = request.headers().get(header::ORIGIN).and_then(|v| v.to_str().ok()).filter(|o| !o.is_empty());
        let host = request.headers().get(header::HOST).and_then(|v| v.to_str().ok());
        if let Some(origin) = origin
            && !settings.cors_origins.iter().any(|allowed| allowed == origin)
            && Some(origin_authority(origin)) != host
        {
            return ApiError::forbidden("cross-origin request refused").into_response();
        }
    }
    next.run(request).await
}

/// Logs every request with its duration (instead of an access log) and keeps browsers from caching the
/// frontend scripts.
pub async fn request_log_and_no_cache_js(request: Request, next: Next) -> Response {
    let started = Instant::now();
    let method = request.method().to_string();
    let path = request.uri().path().to_owned();
    let mut response = next.run(request).await;
    let dur_ms = started.elapsed().as_secs_f64() * 1000.0;
    let status = response.status().as_u16();

    let level = if dur_ms > 1000.0 || status >= 500 {
        Level::WARN
    } else if path == "/healthz" || path == "/readyz" {
        Level::DEBUG
    } else {
        Level::INFO
    };
    let message = format!("{method} {path} {status} {dur_ms:.0}ms");
    let dur_ms = (dur_ms * 10.0).round() / 10.0;
    let (method, path, status) = (method.as_str(), path.as_str(), u64::from(status));
    match level {
        Level::WARN => tracing::warn!(target: "cpi", method, path, status, dur_ms, "{message}"),
        Level::DEBUG => tracing::debug!(target: "cpi", method, path, status, dur_ms, "{message}"),
        _ => tracing::info!(target: "cpi", method, path, status, dur_ms, "{message}"),
    }

    if path.ends_with(".js") {
        let headers = response.headers_mut();
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache, no-store, must-revalidate"));
        headers.insert(header::PRAGMA, HeaderValue::from_static("no-cache"));
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hosts(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn the_port_is_not_part_of_the_host_name() {
        assert_eq!(host_name("localhost"), "localhost");
        assert_eq!(host_name("localhost:8080"), "localhost");
        assert_eq!(host_name("127.0.0.1:1"), "127.0.0.1");
        assert_eq!(host_name("[::1]:8080"), "::1");
        assert_eq!(host_name("[::1]"), "::1");
        assert_eq!(host_name(""), "");
    }

    #[test]
    fn hosts_are_matched_exactly_or_by_pattern() {
        let local = hosts(&["localhost", "127.0.0.1"]);
        assert!(host_allowed(&local, "localhost:8080"));
        assert!(host_allowed(&local, "LOCALHOST"));
        assert!(!host_allowed(&local, "evil.example"));
        assert!(!host_allowed(&local, "localhost.evil.example"));
        assert!(!host_allowed(&local, "")); // no Host header
        assert!(host_allowed(&hosts(&["*"]), "anything.example"));
        assert!(host_allowed(&hosts(&["*"]), ""));
        let wildcard = hosts(&["*.example.com"]);
        assert!(host_allowed(&wildcard, "logs.example.com"));
        assert!(!host_allowed(&wildcard, "example.org"));
        assert!(!host_allowed(&[], "localhost"));
    }

    #[test]
    fn an_origin_has_the_authority_of_its_url() {
        assert_eq!(origin_authority("http://127.0.0.1:8080"), "127.0.0.1:8080");
        assert_eq!(origin_authority("https://ui.example.com"), "ui.example.com");
        assert_eq!(origin_authority("https://ui.example.com/path?x"), "ui.example.com");
        assert_eq!(origin_authority("null"), "");
        assert_eq!(origin_authority(""), "");
    }
}
