use crate::cpi::errors::{CpiError, classify_connect_error};
use flate2::Compression;
use flate2::write::GzEncoder;
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, utf8_percent_encode};
use reqwest::redirect::Policy;
use reqwest::{Client, Url};
use serde_json::Value;
use std::fmt;
use std::future::Future;
use std::io::Write;
use std::path::Path;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

const TARGET: &str = "cpi.client";

/// Answers worth retrying: rate limiting and transient server errors. Client errors (auth, not found, bad request)
/// would fail again.
const RETRY_STATUS: [u16; 5] = [429, 500, 502, 503, 504];

/// How many bytes are collected before they are compressed and written (one blocking step).
const WRITE_BLOCK: usize = 1 << 20;

/// Everything but letters, digits and `_.-~/` is escaped, like Python's `urllib.parse.quote`.
const QUOTE: &AsciiSet = &NON_ALPHANUMERIC.remove(b'_').remove(b'.').remove(b'-').remove(b'~').remove(b'/');

/// One entry of the LogFiles list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteLogFile {
    pub name: String,
    pub application: String,
    pub size: i64,
    pub last_modified_ms: i64,
}

impl RemoteLogFile {
    /// An entry of the OData answer. Missing or empty fields are empty or 0.
    pub fn from_odata(entry: &Value) -> Self {
        let text = |key: &str| entry.get(key).and_then(Value::as_str).unwrap_or("").to_owned();
        let size = match entry.get("Size") {
            Some(Value::Number(n)) => n.as_i64().unwrap_or(0),
            Some(Value::String(s)) => s.trim().parse().unwrap_or(0),
            _ => 0,
        };
        Self {
            name: text("Name"),
            application: text("Application"),
            size,
            last_modified_ms: epoch_ms(entry.get("LastModified").and_then(Value::as_str).unwrap_or("")),
        }
    }
}

/// Epoch milliseconds out of an OData `/Date(1786543619000)/`; 0 when there are no digits.
pub fn epoch_ms(date: &str) -> i64 {
    let digits: String = date.chars().skip_while(|c| !c.is_ascii_digit()).take_while(char::is_ascii_digit).collect();
    digits.parse().unwrap_or(0)
}

/// Timeouts and retries of a client. The downloads' defaults are generous: individual files have been observed
/// taking 30 to 90 s (the server decompresses a file before streaming it), and transient errors (timeouts, 5xx,
/// connection resets) should be retried instead of failing a whole fetch over one flaky request.
#[derive(Debug, Clone)]
pub struct ClientOptions {
    pub connect_timeout: Duration,
    /// How long a read may wait for the next bytes (not for the whole transfer).
    pub read_timeout: Duration,
    /// Attempts per request, the first one included.
    pub retries: u32,
    /// The wait before the second attempt; it doubles for each further one (2 s, 4 s, 8 s).
    pub retry_backoff: Duration,
    /// Whether the proxy settings of the system apply. Only the demo's own server on the loopback interface
    /// switches it off: a proxy has no business there.
    pub proxy: bool,
}

impl Default for ClientOptions {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(15),
            read_timeout: Duration::from_secs(180),
            retries: 3,
            retry_backoff: Duration::from_secs(2),
            proxy: true,
        }
    }
}

/// Client for one CPI tenant. One instance is used for a whole fetch of the tenant, so the token call, the file
/// list and every download share one connection pool.
pub struct CpiClient {
    pub api_url: String,
    pub oauth_url: String,
    credentials: (String, String),
    options: ClientOptions,
    token: Option<String>,
    http: Client,
    /// Only for the token request of the connection test, which must see a redirect instead of following it.
    http_plain: Client,
}

impl fmt::Debug for CpiClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never the secret or the token.
        f.debug_struct("CpiClient")
            .field("api_url", &self.api_url)
            .field("oauth_url", &self.oauth_url)
            .finish_non_exhaustive()
    }
}

fn build_http(options: &ClientOptions, redirect: Policy) -> Result<Client, CpiError> {
    let builder = Client::builder()
        .connect_timeout(options.connect_timeout)
        .read_timeout(options.read_timeout)
        .redirect(redirect)
        .pool_max_idle_per_host(20);
    let builder = if options.proxy { builder } else { builder.no_proxy() };
    builder.build().map_err(|e| CpiError::Internal(format!("HTTP client: {e}")))
}

/// What went wrong in a request, as the error the rest of the app knows. The URL is dropped from the text: it may
/// carry things that do not belong in a log.
fn classify(error: reqwest::Error) -> CpiError {
    let error = error.without_url();
    if error.is_timeout() {
        CpiError::Timeout
    } else if error.is_redirect() {
        CpiError::TooManyRedirects
    } else if error.is_builder() {
        CpiError::InvalidUrl
    } else if error.is_connect() {
        CpiError::Unreachable(classify_connect_error(&error))
    } else {
        let mut text = error.to_string();
        let mut source = std::error::Error::source(&error);
        while let Some(cause) = source {
            text.push_str(": ");
            text.push_str(&cause.to_string());
            source = cause.source();
        }
        CpiError::Transport(text)
    }
}

fn retryable(error: &CpiError) -> bool {
    match error {
        CpiError::Timeout | CpiError::Unreachable(_) | CpiError::Transport(_) => true,
        CpiError::Status(status) => RETRY_STATUS.contains(status),
        _ => false,
    }
}

fn check_status(response: &reqwest::Response) -> Result<(), CpiError> {
    let status = response.status();
    if status.is_success() { Ok(()) } else { Err(CpiError::Status(status.as_u16())) }
}

fn quote(text: &str) -> String {
    utf8_percent_encode(text, QUOTE).to_string()
}

impl CpiClient {
    pub fn new(
        api_url: &str,
        oauth_url: &str,
        client_id: &str,
        client_secret: &str,
        options: ClientOptions,
    ) -> Result<Self, CpiError> {
        Ok(Self {
            api_url: api_url.trim_end_matches('/').to_owned(),
            oauth_url: oauth_url.to_owned(),
            credentials: (client_id.to_owned(), client_secret.to_owned()),
            http: build_http(&options, Policy::limited(10))?,
            http_plain: build_http(&options, Policy::none())?,
            options,
            token: None,
        })
    }

    /// Requests a new OAuth token (client credentials); the following calls use it.
    pub async fn get_token(&mut self, follow_redirects: bool) -> Result<String, CpiError> {
        let mut url = Url::parse(&self.oauth_url).map_err(|_| CpiError::InvalidUrl)?;
        url.query_pairs_mut().append_pair("grant_type", "client_credentials");
        let http = if follow_redirects { &self.http } else { &self.http_plain };
        let (id, secret) = &self.credentials;
        let token = self
            .retry("get_token", || async {
                let response = http.post(url.clone()).basic_auth(id, Some(secret)).send().await.map_err(classify)?;
                check_status(&response)?;
                let body = response.bytes().await.map_err(classify)?;
                let answer: Value = serde_json::from_slice(&body)
                    .map_err(|e| CpiError::UnexpectedResponse(format!("the token answer is not JSON: {e}")))?;
                answer
                    .get("access_token")
                    .and_then(Value::as_str)
                    .map(str::to_owned)
                    .ok_or_else(|| CpiError::UnexpectedResponse("the token answer has no access_token".into()))
            })
            .await?;
        self.token = Some(token.clone());
        Ok(token)
    }

    fn token(&self) -> Result<&str, CpiError> {
        self.token.as_deref().ok_or_else(|| CpiError::Internal("get_token() must be called first".into()))
    }

    /// The log files of a type on the worker nodes.
    pub async fn list_files(&self, log_type: &str) -> Result<Vec<RemoteLogFile>, CpiError> {
        let token = self.token()?;
        let mut url = Url::parse(&format!("{}/api/v1/LogFiles", self.api_url)).map_err(|_| CpiError::InvalidUrl)?;
        url.query_pairs_mut().append_pair("$filter", &format!("LogFileType eq '{log_type}' and NodeScope eq 'worker'"));
        self.retry("list_remote_files", || async {
            let response = self
                .http
                .get(url.clone())
                .bearer_auth(token)
                .header("Accept", "application/json")
                .send()
                .await
                .map_err(classify)?;
            check_status(&response)?;
            let body = response.bytes().await.map_err(classify)?;
            let answer: Value = serde_json::from_slice(&body)
                .map_err(|e| CpiError::UnexpectedResponse(format!("the file list is not JSON: {e}")))?;
            let entries = answer.pointer("/d/results").and_then(Value::as_array);
            Ok(entries.map(|entries| entries.iter().map(RemoteLogFile::from_odata).collect()).unwrap_or_default())
        })
        .await
    }

    /// Streams a log file to `dest` as gzip, block by block, and returns the number of bytes received.
    ///
    /// CPI's LogFiles `$value` endpoint decompresses server-side before streaming, even though the name and
    /// Content-Type say `.gz`: the body is 30 to 40 times larger than the announced size. Holding it in memory and
    /// then compressing a second copy was the main reason fetches got the app killed. Here memory stays constant:
    /// each block is compressed in a worker thread and written to `<dest>.part`, which replaces `dest` only once
    /// the download is complete. A body that is gzip already is stored as it is.
    pub async fn download(&self, file: &RemoteLogFile, dest: &Path) -> Result<u64, CpiError> {
        let token = self.token()?;
        let url = Url::parse(&format!(
            "{}/api/v1/LogFiles(Name='{}',Application='{}')/$value",
            self.api_url,
            quote(&file.name),
            quote(&file.application)
        ))
        .map_err(|_| CpiError::InvalidUrl)?;
        let mut part_name = dest.file_name().unwrap_or_default().to_os_string();
        part_name.push(".part");
        let part = dest.with_file_name(part_name);
        self.retry(&format!("download_to_file({})", file.name), || async {
            let outcome = self.download_once(&url, token, dest, &part).await;
            if outcome.is_err() {
                let _ = tokio::fs::remove_file(&part).await;
            }
            outcome
        })
        .await
    }

    async fn download_once(&self, url: &Url, token: &str, dest: &Path, part: &Path) -> Result<u64, CpiError> {
        let local = |e: std::io::Error| CpiError::Local(e.to_string());
        let mut response = self.http.get(url.clone()).bearer_auth(token).send().await.map_err(classify)?;
        check_status(&response)?;
        let mut out = tokio::fs::File::create(part).await.map_err(local)?;
        let mut writer = BlockWriter::default();
        let mut received = 0_u64;
        while let Some(chunk) = response.chunk().await.map_err(classify)? {
            received += chunk.len() as u64;
            writer.buffer.extend_from_slice(&chunk);
            if writer.buffer.len() >= WRITE_BLOCK {
                out.write_all(&writer.flush(false).await.map_err(local)?).await.map_err(local)?;
            }
        }
        out.write_all(&writer.flush(true).await.map_err(local)?).await.map_err(local)?;
        out.flush().await.map_err(local)?;
        drop(out);
        tokio::fs::rename(part, dest).await.map_err(local)?;
        Ok(received)
    }

    /// Runs a CPI call, retrying transient failures with exponential backoff (`retries` attempts in all). Returns
    /// the last error if all attempts fail.
    async fn retry<T, F, Fut>(&self, what: &str, mut call: F) -> Result<T, CpiError>
    where
        F: FnMut() -> Fut,
        Fut: Future<Output = Result<T, CpiError>>,
    {
        let attempts = self.options.retries;
        let mut last = None;
        for attempt in 1..=attempts {
            match call().await {
                Ok(value) => return Ok(value),
                Err(error) if retryable(&error) => last = Some(error),
                Err(error) => return Err(error),
            }
            if attempt < attempts {
                let delay = self.options.retry_backoff.saturating_mul(2_u32.saturating_pow(attempt - 1));
                let reason = last.as_ref().map(ToString::to_string).unwrap_or_default();
                tracing::warn!(
                    target: TARGET,
                    "{what} failed ({reason}), retrying in {:.0}s (attempt {} of {attempts})",
                    delay.as_secs_f64(),
                    attempt + 1
                );
                tokio::time::sleep(delay).await;
            }
        }
        Err(last.unwrap_or_else(|| CpiError::Internal(format!("{what}: no attempt made (retries={attempts})"))))
    }
}

/// The encoder (`None` once finished) and the compressed bytes of a block.
type Compressed = (Option<GzEncoder<Vec<u8>>>, Vec<u8>);

/// Collects the body of a download and compresses it block by block unless it is gzip already.
#[derive(Default)]
struct BlockWriter {
    buffer: Vec<u8>,
    /// `None` until the first block shows whether the body is gzip.
    encoder: Option<Option<GzEncoder<Vec<u8>>>>,
}

impl BlockWriter {
    /// Takes what is collected and returns the bytes to write (all that is left when `last`).
    async fn flush(&mut self, last: bool) -> std::io::Result<Vec<u8>> {
        let block = std::mem::take(&mut self.buffer);
        let mut encoder = self.encoder.take().unwrap_or_else(|| {
            // Told apart by content, like the importer does.
            (!block.starts_with(&[0x1f, 0x8b])).then(|| GzEncoder::new(Vec::new(), Compression::new(6)))
        });
        let Some(mut gz) = encoder.take() else {
            self.encoder = Some(None);
            return Ok(block);
        };
        let (gz, bytes) = tokio::task::spawn_blocking(move || -> std::io::Result<Compressed> {
            gz.write_all(&block)?;
            if last {
                Ok((None, gz.finish()?))
            } else {
                let out = std::mem::take(gz.get_mut());
                Ok((Some(gz), out))
            }
        })
        .await
        .map_err(std::io::Error::other)??;
        self.encoder = Some(gz);
        Ok(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cpi::errors::Unreachable;
    use crate::cpi::fake::{FakeCpi, FakeFile};
    use flate2::read::GzDecoder;
    use serde_json::json;
    use std::io::Read;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn lines(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("2026-01-15 08:{i:02}:00#+0000#INFO#l#a#t#c#na#na#na#na#msg {i}#-#ip#1")).collect()
    }

    fn quick() -> ClientOptions {
        ClientOptions { retry_backoff: Duration::ZERO, ..ClientOptions::default() }
    }

    fn client(fake: &FakeCpi, options: ClientOptions) -> CpiClient {
        CpiClient::new(fake.url(), &fake.oauth_url(), "id", "secret", options).unwrap()
    }

    fn gunzip(bytes: &[u8]) -> Vec<u8> {
        let mut out = Vec::new();
        GzDecoder::new(bytes).read_to_end(&mut out).unwrap();
        out
    }

    fn files_in(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> =
            std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    }

    /// A server that answers the n-th request as `handler` says: bytes to send, nothing (`Some(vec![])` closes at once)
    /// or `None` to leave the request unanswered.
    async fn raw_server<F>(handler: F) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>)
    where
        F: Fn(usize, &str) -> Option<Vec<u8>> + Send + Sync + 'static,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let hits = Arc::new(AtomicUsize::new(0));
        let (counter, handler) = (Arc::clone(&hits), Arc::new(handler));
        let task = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else { return };
                let (counter, handler) = (Arc::clone(&counter), Arc::clone(&handler));
                tokio::spawn(async move {
                    let mut buffer = vec![0_u8; 8192];
                    let n = socket.read(&mut buffer).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buffer[..n]).into_owned();
                    let first = request.lines().next().unwrap_or("").to_owned();
                    let nth = counter.fetch_add(1, Ordering::SeqCst) + 1;
                    match handler(nth, &first) {
                        Some(bytes) => {
                            let _ = socket.write_all(&bytes).await;
                            let _ = socket.shutdown().await;
                        }
                        None => tokio::time::sleep(Duration::from_secs(60)).await,
                    }
                });
            }
        });
        (url, hits, task)
    }

    fn http(status: &str, extra: &str, body: &str) -> Vec<u8> {
        format!("HTTP/1.1 {status}\r\n{extra}content-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
            .into_bytes()
    }

    fn json_ok(body: &serde_json::Value) -> Vec<u8> {
        http("200 OK", "content-type: application/json\r\n", &body.to_string())
    }

    #[tokio::test]
    async fn token_list_and_download() {
        let fake = FakeCpi::start().await.unwrap();
        fake.add("a.log", FakeFile::lines(&lines(3)).last_modified_ms(1_786_543_619_000).application("app1"));
        fake.add("h.log", FakeFile::lines(&lines(1)).log_type("http"));
        let mut client = client(&fake, quick());
        assert_eq!(client.get_token(true).await.unwrap(), "fake-token");
        let content = fake.content("a.log").unwrap();
        let files = client.list_files("trace").await.unwrap();
        let expected = RemoteLogFile {
            name: "a.log".into(),
            application: "app1".into(),
            size: i64::try_from(content.len()).unwrap(),
            last_modified_ms: 1_786_543_619_000,
        };
        assert_eq!(files, [expected]);
        let dir = tempfile::tempdir().unwrap();
        let received = client.download(&files[0], &dir.path().join("a.log")).await.unwrap();
        assert_eq!(received, content.len() as u64);
        // Stored gzip-compressed, whatever the server sent, and no half-written file is left.
        assert_eq!(gunzip(&std::fs::read(dir.path().join("a.log")).unwrap()), content);
        assert_eq!(files_in(dir.path()), ["a.log"]);
        assert_eq!(fake.requests(), ["token", "list", "download a.log"]);
        assert_eq!(fake.api_authorization(), ["Bearer fake-token", "Bearer fake-token"]);
    }

    #[tokio::test]
    async fn gzip_bodies_are_stored_as_they_are() {
        use flate2::{Compression, write::GzEncoder};
        use std::io::Write;
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(b"already compressed\n").unwrap();
        let body = encoder.finish().unwrap();
        let fake = FakeCpi::start().await.unwrap();
        fake.add("g.log", FakeFile::new(body.clone()));
        let mut client = client(&fake, quick());
        client.get_token(true).await.unwrap();
        let files = client.list_files("trace").await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        client.download(&files[0], &dir.path().join("g.log")).await.unwrap();
        assert_eq!(std::fs::read(dir.path().join("g.log")).unwrap(), body);
    }

    #[tokio::test]
    async fn large_downloads_arrive_complete() {
        let fake = FakeCpi::start().await.unwrap();
        let big: Vec<u8> = (0..3_000_000_u32).map(|i| b'a' + u8::try_from(i % 26).unwrap()).collect();
        fake.add("big.log", FakeFile::new(big.clone()));
        let mut client = client(&fake, quick());
        client.get_token(true).await.unwrap();
        let files = client.list_files("trace").await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(client.download(&files[0], &dir.path().join("big.log")).await.unwrap(), 3_000_000);
        assert_eq!(gunzip(&std::fs::read(dir.path().join("big.log")).unwrap()), big);
    }

    #[tokio::test]
    async fn names_are_quoted_in_download_urls() {
        let fake = FakeCpi::start().await.unwrap();
        for name in ["odd name+1.log", "it#1 %41.log"] {
            fake.add(name, FakeFile::lines(&lines(1)).application("App/One"));
        }
        let mut client = client(&fake, quick());
        client.get_token(true).await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        for file in client.list_files("trace").await.unwrap() {
            client.download(&file, &dir.path().join("x.log")).await.unwrap();
            assert_eq!(fake.requests().last().unwrap(), &format!("download {}", file.name));
        }
        assert_eq!(fake.count("download odd name+1.log") + fake.count("download it#1 %41.log"), 2);
    }

    #[tokio::test]
    async fn calls_need_a_token_first() {
        let fake = FakeCpi::start().await.unwrap();
        let client = client(&fake, quick());
        assert!(matches!(client.list_files("trace").await, Err(CpiError::Internal(m)) if m.contains("get_token")));
        let file = RemoteLogFile { name: "a".into(), application: "b".into(), size: 0, last_modified_ms: 0 };
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(client.download(&file, &dir.path().join("a")).await, Err(CpiError::Internal(_))));
        assert!(fake.requests().is_empty());
    }

    #[tokio::test]
    async fn the_credentials_are_sent_as_basic_authentication() {
        let fake = FakeCpi::start().await.unwrap();
        fake.set_credentials("id", "secret");
        assert!(client(&fake, quick()).get_token(true).await.is_ok());
        let mut wrong = CpiClient::new(fake.url(), &fake.oauth_url(), "id", "other", quick()).unwrap();
        assert_eq!(wrong.get_token(true).await.unwrap_err(), CpiError::Status(401));
    }

    #[tokio::test]
    async fn a_rejected_token_request_is_not_retried() {
        let fake = FakeCpi::start().await.unwrap();
        fake.set_token_status(401);
        assert_eq!(client(&fake, quick()).get_token(true).await.unwrap_err(), CpiError::Status(401));
        assert_eq!(fake.requests(), ["token"]);
    }

    #[tokio::test]
    async fn server_errors_are_retried_up_to_three_times() {
        let fake = FakeCpi::start().await.unwrap();
        fake.add("a.log", FakeFile::lines(&lines(1)));
        fake.set_download_status("a.log", &[503, 429]);
        let mut client = client(&fake, quick());
        client.get_token(true).await.unwrap();
        let files = client.list_files("trace").await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        client.download(&files[0], &dir.path().join("a.log")).await.unwrap();
        assert_eq!(fake.count("download a.log"), 3);

        fake.set_list_status(500);
        assert_eq!(client.list_files("trace").await.unwrap_err(), CpiError::Status(500));
        assert_eq!(fake.count("list"), 1 + 3);
    }

    #[tokio::test]
    async fn the_attempts_per_request_can_be_limited() {
        let fake = FakeCpi::start().await.unwrap();
        fake.set_token_status(503);
        let mut client = client(&fake, ClientOptions { retries: 1, ..quick() });
        assert_eq!(client.get_token(true).await.unwrap_err(), CpiError::Status(503));
        assert_eq!(fake.requests(), ["token"]);
        let mut none =
            CpiClient::new(fake.url(), &fake.oauth_url(), "id", "s", ClientOptions { retries: 0, ..quick() }).unwrap();
        assert!(matches!(none.get_token(true).await, Err(CpiError::Internal(_))));
    }

    #[tokio::test]
    async fn the_waiting_time_between_attempts_doubles() {
        let fake = FakeCpi::start().await.unwrap();
        fake.set_token_status(503);
        let options = ClientOptions { retry_backoff: Duration::from_millis(60), ..ClientOptions::default() };
        let started = std::time::Instant::now();
        assert!(client(&fake, options).get_token(true).await.is_err());
        // 60 ms before the second attempt, 120 ms before the third.
        assert!(started.elapsed() >= Duration::from_millis(180), "{:?}", started.elapsed());
        assert_eq!(fake.count("token"), 3);
    }

    #[tokio::test]
    async fn a_failed_download_leaves_no_file() {
        let fake = FakeCpi::start().await.unwrap();
        fake.add("a.log", FakeFile::lines(&lines(1)));
        fake.set_download_status("a.log", &[404]);
        let mut client = client(&fake, quick());
        client.get_token(true).await.unwrap();
        let files = client.list_files("trace").await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(client.download(&files[0], &dir.path().join("a.log")).await.unwrap_err(), CpiError::Status(404));
        assert!(files_in(dir.path()).is_empty());
        assert_eq!(fake.count("download a.log"), 1);
    }

    #[tokio::test]
    async fn a_download_cut_off_midway_is_retried_and_leaves_no_part_file() {
        // The server announces 100 bytes and sends 10.
        let (url, hits, task) = raw_server(|n, line| {
            if line.contains("/oauth/token") {
                return Some(json_ok(&json!({ "access_token": "t" })));
            }
            let _ = n;
            Some(b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\nconnection: close\r\n\r\n0123456789".to_vec())
        })
        .await;
        let mut client = CpiClient::new(&url, &format!("{url}/oauth/token"), "id", "s", quick()).unwrap();
        client.get_token(true).await.unwrap();
        let file = RemoteLogFile { name: "a.log".into(), application: "x".into(), size: 100, last_modified_ms: 0 };
        let dir = tempfile::tempdir().unwrap();
        assert!(matches!(client.download(&file, &dir.path().join("a.log")).await, Err(CpiError::Transport(_))));
        assert!(files_in(dir.path()).is_empty());
        assert_eq!(hits.load(Ordering::SeqCst), 1 + 3);
        task.abort();
    }

    #[tokio::test]
    async fn a_download_into_a_missing_directory_is_a_local_error() {
        let fake = FakeCpi::start().await.unwrap();
        fake.add("a.log", FakeFile::lines(&lines(1)));
        let mut client = client(&fake, quick());
        client.get_token(true).await.unwrap();
        let files = client.list_files("trace").await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let outcome = client.download(&files[0], &dir.path().join("none/a.log")).await;
        assert!(matches!(outcome, Err(CpiError::Local(_))));
        assert_eq!(fake.count("download a.log"), 1);
    }

    #[tokio::test]
    async fn timeouts_and_connection_errors_are_retried() {
        let (url, hits, task) = raw_server(|n, _| match n {
            1 => None,             // no answer: a read timeout
            2 => Some(Vec::new()), // closed without an answer
            _ => Some(json_ok(&json!({ "access_token": "t" }))),
        })
        .await;
        let options = ClientOptions { read_timeout: Duration::from_millis(300), ..quick() };
        let mut client = CpiClient::new(&url, &format!("{url}/oauth/token"), "id", "s", options).unwrap();
        assert_eq!(client.get_token(true).await.unwrap(), "t");
        assert_eq!(hits.load(Ordering::SeqCst), 3);
        task.abort();
    }

    #[tokio::test]
    async fn a_timeout_is_reported_as_one() {
        let (url, _, task) = raw_server(|_, _| None).await;
        let options = ClientOptions { read_timeout: Duration::from_millis(100), retries: 1, ..quick() };
        let mut client = CpiClient::new(&url, &format!("{url}/oauth/token"), "id", "s", options).unwrap();
        assert_eq!(client.get_token(true).await.unwrap_err(), CpiError::Timeout);
        task.abort();
    }

    #[tokio::test]
    async fn a_refused_connection_is_reported_as_one() {
        let port = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.local_addr().unwrap().port()
        };
        let url = format!("http://127.0.0.1:{port}");
        let mut client =
            CpiClient::new(&url, &format!("{url}/oauth/token"), "id", "s", ClientOptions { retries: 1, ..quick() })
                .unwrap();
        assert_eq!(client.get_token(true).await.unwrap_err(), CpiError::Unreachable(Unreachable::Refused));
    }

    #[tokio::test]
    async fn a_secure_connection_to_a_server_that_does_not_speak_tls_is_a_tls_problem() {
        let (plain, _, task) =
            raw_server(|_, _| Some(b"HTTP/1.1 400 Bad Request\r\ncontent-length: 0\r\n\r\n".to_vec())).await;
        let url = plain.replace("http://", "https://");
        let mut client =
            CpiClient::new(&url, &format!("{url}/oauth/token"), "id", "s", ClientOptions { retries: 1, ..quick() })
                .unwrap();
        let error = client.get_token(true).await.unwrap_err();
        assert!(matches!(error, CpiError::Unreachable(Unreachable::Tls(_))), "{error:?}");
        task.abort();
    }

    #[tokio::test]
    async fn a_malformed_url_is_an_invalid_url() {
        let url = "https://[::1/oauth";
        let mut client = CpiClient::new(url, url, "id", "s", ClientOptions { retries: 1, ..quick() }).unwrap();
        assert_eq!(client.get_token(true).await.unwrap_err(), CpiError::InvalidUrl);
    }

    #[tokio::test]
    async fn redirects_of_the_token_request_are_followed_or_reported() {
        let (url, _, task) = raw_server(|_, line| {
            if line.contains("/moved") {
                Some(json_ok(&json!({ "access_token": "moved-token" })))
            } else {
                Some(http("302 Found", "location: /moved\r\n", ""))
            }
        })
        .await;
        let mut client = CpiClient::new(&url, &format!("{url}/oauth/token"), "id", "s", quick()).unwrap();
        assert_eq!(client.get_token(true).await.unwrap(), "moved-token");
        assert_eq!(client.get_token(false).await.unwrap_err(), CpiError::Status(302));
        task.abort();
    }

    #[tokio::test]
    async fn a_redirect_loop_is_reported() {
        let (url, _, task) = raw_server(|_, _| Some(http("302 Found", "location: /again\r\n", ""))).await;
        let mut client =
            CpiClient::new(&url, &format!("{url}/oauth/token"), "id", "s", ClientOptions { retries: 1, ..quick() })
                .unwrap();
        assert_eq!(client.get_token(true).await.unwrap_err(), CpiError::TooManyRedirects);
        task.abort();
    }

    #[tokio::test]
    async fn answers_that_are_not_what_the_api_sends_are_unexpected_responses() {
        let (url, _, task) = raw_server(|_, line| {
            if line.contains("/oauth/token") && line.contains("POST") {
                // The token request of the second client: JSON without a token.
                return Some(json_ok(&json!({ "token": "x" })));
            }
            Some(http("200 OK", "content-type: text/html\r\n", "<html>login</html>"))
        })
        .await;
        let mut client = CpiClient::new(&url, &format!("{url}/oauth/token"), "id", "s", quick()).unwrap();
        assert!(matches!(client.get_token(true).await, Err(CpiError::UnexpectedResponse(_))));
        let mut html = CpiClient::new(&url, &format!("{url}/login"), "id", "s", quick()).unwrap();
        assert!(matches!(html.get_token(true).await, Err(CpiError::UnexpectedResponse(_))));
        // A listing that is not OData JSON, with a token the fake lets through.
        let fake_token = CpiClient::new(&url, &format!("{url}/oauth/token"), "id", "s", quick()).unwrap();
        let _ = fake_token;
        task.abort();
    }

    #[tokio::test]
    async fn a_listing_that_is_not_the_logfiles_api_is_an_unexpected_response() {
        let (url, _, task) = raw_server(|_, line| {
            if line.starts_with("POST") {
                Some(json_ok(&json!({ "access_token": "t" })))
            } else {
                Some(http("200 OK", "content-type: text/html\r\n", "<html>hello</html>"))
            }
        })
        .await;
        let mut client = CpiClient::new(&url, &format!("{url}/oauth/token"), "id", "s", quick()).unwrap();
        client.get_token(true).await.unwrap();
        assert!(matches!(client.list_files("trace").await, Err(CpiError::UnexpectedResponse(_))));
        task.abort();
    }

    #[test]
    fn epoch_ms_reads_odata_dates() {
        assert_eq!(epoch_ms("/Date(1786543619000)/"), 1_786_543_619_000);
        assert_eq!(epoch_ms(""), 0);
        assert_eq!(epoch_ms("garbage"), 0);
    }

    #[test]
    fn list_entries_tolerate_missing_fields() {
        let empty = RemoteLogFile::from_odata(&json!({}));
        assert_eq!(
            empty,
            RemoteLogFile { name: String::new(), application: String::new(), size: 0, last_modified_ms: 0 }
        );
        let nulls = RemoteLogFile::from_odata(&json!({ "Name": null, "Size": null, "LastModified": null }));
        assert_eq!(nulls, empty);
        // CPI sends the size as a string in OData v2.
        let text = RemoteLogFile::from_odata(
            &json!({ "Name": "a", "Application": "b", "Size": "42", "LastModified": "/Date(5)/" }),
        );
        assert_eq!(text, RemoteLogFile { name: "a".into(), application: "b".into(), size: 42, last_modified_ms: 5 });
    }

    #[tokio::test]
    async fn the_sample_fake_lists_the_bundled_log() {
        let fake = FakeCpi::with_sample().await.unwrap();
        let mut client = client(&fake, quick());
        client.get_token(true).await.unwrap();
        let names: Vec<String> = client.list_files("trace").await.unwrap().into_iter().map(|f| f.name).collect();
        assert_eq!(names, fake.names());
        assert!(client.list_files("http").await.unwrap().is_empty());
    }
}
