//! An in-process fake of the CPI OAuth token endpoint and the LogFiles OData API (`backend/app/cpi/fake.py`).
//!
//! It serves the bundled sample log for the demo tenant and MOCK mode, and any files a test adds, on a loopback
//! port, so the real client runs end to end. Like the real API, `$value` streams the file decompressed. Status
//! codes and a delay can be injected to exercise retries and errors.

use axum::Router;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use base64::Engine;
use regex::Regex;
use serde_json::json;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::io;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::task::JoinHandle;

/// The bundled synthetic sample log (see `backend/mock/generate_sample.py`).
const SAMPLE_NAME: &str = "trace_sample.log";
const SAMPLE: &[u8] = include_bytes!("../../../../backend/mock/trace_sample.log");

// Literals: a typo fails every test that lists files.
#[allow(clippy::expect_used)]
static LOG_TYPE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"LogFileType eq '([^']*)'").expect("a valid pattern"));
#[allow(clippy::expect_used)]
static DOWNLOAD: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^LogFiles\(Name='([^']*)',Application='([^']*)'\)/\$value$").expect("a valid pattern")
});

#[derive(Debug, Clone)]
pub struct FakeFile {
    pub content: Vec<u8>,
    pub log_type: String,
    pub application: String,
    /// The announced size; defaults to the length of the content.
    pub size: Option<i64>,
    /// Default: the time of the listing.
    pub last_modified_ms: Option<i64>,
}

impl FakeFile {
    pub fn new(content: impl Into<Vec<u8>>) -> Self {
        Self {
            content: content.into(),
            log_type: "trace".into(),
            application: "sample".into(),
            size: None,
            last_modified_ms: None,
        }
    }

    pub fn lines(lines: &[String]) -> Self {
        Self::new(format!("{}\n", lines.join("\n")))
    }

    pub fn log_type(mut self, log_type: &str) -> Self {
        self.log_type = log_type.to_owned();
        self
    }

    pub fn application(mut self, application: &str) -> Self {
        self.application = application.to_owned();
        self
    }

    pub fn last_modified_ms(mut self, ms: i64) -> Self {
        self.last_modified_ms = Some(ms);
        self
    }
}

#[derive(Debug)]
struct FakeState {
    files: BTreeMap<String, FakeFile>,
    token_status: u16,
    /// Client ID and secret the token endpoint accepts (401 for others); `None`: any.
    credentials: Option<(String, String)>,
    list_status: u16,
    /// Answers the token endpoint with this body (status 200) instead of a token, e.g. a login page.
    token_body: Option<String>,
    /// Answers the file list with this body (status 200) instead of the OData list.
    list_body: Option<String>,
    /// File name -> status per download attempt (200 once the list is used up).
    download_status: HashMap<String, VecDeque<u16>>,
    download_delay: Duration,
    /// "token", "list" and "download <name>", in the order received.
    requests: Vec<String>,
    /// The `Authorization` header of every API call.
    api_authorization: Vec<String>,
    /// Downloads waiting or being served right now, and the most there were at once.
    downloads_now: usize,
    downloads_peak: usize,
}

type Shared = Arc<Mutex<FakeState>>;

fn locked(state: &Shared) -> MutexGuard<'_, FakeState> {
    state.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A running fake. The server stops when it is dropped.
#[derive(Debug)]
pub struct FakeCpi {
    state: Shared,
    url: String,
    task: JoinHandle<()>,
}

impl Drop for FakeCpi {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl FakeCpi {
    /// Starts an empty fake on a free loopback port.
    pub async fn start() -> io::Result<FakeCpi> {
        let state: Shared = Arc::new(Mutex::new(FakeState {
            files: BTreeMap::new(),
            token_status: 200,
            credentials: None,
            list_status: 200,
            token_body: None,
            list_body: None,
            download_status: HashMap::new(),
            download_delay: Duration::ZERO,
            requests: Vec::new(),
            api_authorization: Vec::new(),
            downloads_now: 0,
            downloads_peak: 0,
        }));
        let app = Router::new()
            .route("/oauth/token", post(token))
            .route("/api/v1/{*rest}", get(odata))
            .with_state(Arc::clone(&state));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let url = format!("http://{}", listener.local_addr()?);
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Ok(FakeCpi { state, url, task })
    }

    /// A fake with the bundled sample log, as a trace log file.
    pub async fn with_sample() -> io::Result<FakeCpi> {
        let fake = Self::start().await?;
        fake.add(SAMPLE_NAME, FakeFile::new(SAMPLE));
        Ok(fake)
    }

    /// The base URL (no path) of the API; the token endpoint is `<url>/oauth/token`.
    pub fn url(&self) -> &str {
        &self.url
    }

    pub fn oauth_url(&self) -> String {
        format!("{}/oauth/token", self.url)
    }

    pub fn add(&self, name: &str, file: FakeFile) {
        locked(&self.state).files.insert(name.to_owned(), file);
    }

    pub fn names(&self) -> Vec<String> {
        locked(&self.state).files.keys().cloned().collect()
    }

    pub fn content(&self, name: &str) -> Option<Vec<u8>> {
        locked(&self.state).files.get(name).map(|f| f.content.clone())
    }

    pub fn set_token_status(&self, status: u16) {
        locked(&self.state).token_status = status;
    }

    pub fn set_list_status(&self, status: u16) {
        locked(&self.state).list_status = status;
    }

    /// The token endpoint answers with this text instead of a token (status 200).
    pub fn set_token_body(&self, body: &str) {
        locked(&self.state).token_body = Some(body.to_owned());
    }

    /// The file list answers with this text instead of the OData list (status 200).
    pub fn set_list_body(&self, body: &str) {
        locked(&self.state).list_body = Some(body.to_owned());
    }

    pub fn set_credentials(&self, id: &str, secret: &str) {
        locked(&self.state).credentials = Some((id.to_owned(), secret.to_owned()));
    }

    /// The statuses of the next download attempts of a file, in order.
    pub fn set_download_status(&self, name: &str, statuses: &[u16]) {
        locked(&self.state).download_status.insert(name.to_owned(), statuses.iter().copied().collect());
    }

    pub fn set_download_delay(&self, delay: Duration) {
        locked(&self.state).download_delay = delay;
    }

    pub fn requests(&self) -> Vec<String> {
        locked(&self.state).requests.clone()
    }

    pub fn count(&self, request: &str) -> usize {
        locked(&self.state).requests.iter().filter(|r| *r == request).count()
    }

    pub fn api_authorization(&self) -> Vec<String> {
        locked(&self.state).api_authorization.clone()
    }

    /// The most downloads that were under way at the same moment.
    pub fn most_parallel_downloads(&self) -> usize {
        locked(&self.state).downloads_peak
    }
}

fn answer(status: u16) -> Response {
    let status = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    (status, axum::Json(json!({ "error": "boom" }))).into_response()
}

async fn token(State(state): State<Shared>, headers: HeaderMap) -> Response {
    let mut state = locked(&state);
    state.requests.push("token".to_owned());
    if state.token_status != 200 {
        return answer(state.token_status);
    }
    if let Some((id, secret)) = &state.credentials {
        let expected = format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{id}:{secret}")));
        if headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) != Some(expected.as_str()) {
            return answer(401);
        }
    }
    if let Some(body) = &state.token_body {
        return body.clone().into_response();
    }
    axum::Json(json!({ "access_token": "fake-token", "expires_in": 3600 })).into_response()
}

async fn odata(
    State(state): State<Shared>,
    Path(rest): Path<String>,
    Query(query): Query<HashMap<String, String>>,
    headers: HeaderMap,
) -> Response {
    let authorization = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).unwrap_or("").to_owned();
    locked(&state).api_authorization.push(authorization);
    if rest == "LogFiles" {
        return list(&state, query.get("$filter").map_or("", String::as_str));
    }
    let Some(found) = DOWNLOAD.captures(&rest) else { return answer(404) };
    let name = found[1].to_owned();
    let delay = {
        let mut state = locked(&state);
        state.requests.push(format!("download {name}"));
        state.downloads_now += 1;
        state.downloads_peak = state.downloads_peak.max(state.downloads_now);
        state.download_delay
    };
    tokio::time::sleep(delay).await;
    let mut state = locked(&state);
    state.downloads_now -= 1;
    match state.download_status.get_mut(&name).and_then(VecDeque::pop_front) {
        Some(status) if status != 200 => return answer(status),
        _ => {}
    }
    match state.files.get(&name) {
        Some(file) => ([(header::CONTENT_TYPE, "application/octet-stream")], file.content.clone()).into_response(),
        None => answer(404),
    }
}

fn list(state: &Shared, filter: &str) -> Response {
    let mut state = locked(state);
    state.requests.push("list".to_owned());
    if state.list_status != 200 {
        return answer(state.list_status);
    }
    if let Some(body) = &state.list_body {
        return body.clone().into_response();
    }
    let log_type = LOG_TYPE.captures(filter).map(|c| c[1].to_owned());
    let now_ms = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(0));
    let results: Vec<_> = state
        .files
        .iter()
        .filter(|(_, f)| log_type.as_ref().is_none_or(|t| *t == f.log_type))
        .map(|(name, f)| {
            json!({
                "Name": name,
                "Application": f.application,
                "LogFileType": f.log_type,
                "NodeScope": "worker",
                "Size": f.size.unwrap_or_else(|| i64::try_from(f.content.len()).unwrap_or(i64::MAX)),
                "LastModified": format!("/Date({})/", f.last_modified_ms.unwrap_or(now_ms)),
            })
        })
        .collect();
    axum::Json(json!({ "d": { "results": results } })).into_response()
}
