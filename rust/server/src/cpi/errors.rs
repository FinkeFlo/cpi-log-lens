//! Readable descriptions of failed CPI requests (`backend/app/cpi/errors.py`).
//!
//! The HTTP library reports failures with technical texts such as "dns error" or "invalid peer certificate". The
//! client turns them into a [`CpiError`]; [`describe`] turns that into one sentence about what failed and a hint
//! about what to check, for the connection test and the per-tenant errors of a fetch. Callers log the error itself.

use std::error::Error;
use std::fmt;

/// Which request failed: the OAuth token request (OAuth URL) or a call to the LogFiles API (API URL).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Token,
    Api,
}

impl Step {
    /// The name the API uses for the step: `token` or `api`.
    pub fn as_str(self) -> &'static str {
        match self {
            Step::Token => "token",
            Step::Api => "api",
        }
    }
}

/// Why a connection could not be made.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unreachable {
    /// The host name is unknown.
    UnknownHost,
    Refused,
    /// The certificate was not accepted, or the handshake failed; the text says why.
    Tls(String),
    Other,
}

/// A failed request of the CPI client.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CpiError {
    /// The server answered with this HTTP status.
    Status(u16),
    Timeout,
    Unreachable(Unreachable),
    InvalidUrl,
    TooManyRedirects,
    /// Another failure of the connection or of the transfer, e.g. a connection reset.
    Transport(String),
    /// The answer was not what the CPI API sends (e.g. a login page instead of JSON).
    UnexpectedResponse(String),
    /// A file could not be written on this machine.
    Local(String),
    /// A bug of the caller, e.g. a call before the token was requested.
    Internal(String),
}

impl fmt::Display for CpiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Status(status) => write!(f, "HTTP status {status}"),
            Self::Timeout => f.write_str("timeout"),
            Self::Unreachable(Unreachable::UnknownHost) => f.write_str("unknown host"),
            Self::Unreachable(Unreachable::Refused) => f.write_str("connection refused"),
            Self::Unreachable(Unreachable::Tls(reason)) => write!(f, "TLS error: {reason}"),
            Self::Unreachable(Unreachable::Other) => f.write_str("can't connect"),
            Self::InvalidUrl => f.write_str("invalid URL"),
            Self::TooManyRedirects => f.write_str("too many redirects"),
            Self::Transport(text) | Self::UnexpectedResponse(text) | Self::Local(text) | Self::Internal(text) => {
                f.write_str(text)
            }
        }
    }
}

impl Error for CpiError {}

/// Why a CPI request failed, for people.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CpiProblem {
    /// unreachable | timeout | tls | invalid_url | invalid_credentials | token_rejected | missing_role | not_found
    /// | redirect | rate_limited | server_error | unexpected_response | failed
    pub kind: &'static str,
    /// What failed, one sentence.
    pub message: String,
    /// What to check.
    pub hint: String,
    /// The HTTP status of the answer, if there was one.
    pub status: Option<u16>,
}

impl CpiProblem {
    fn new(kind: &'static str, message: impl Into<String>, hint: impl Into<String>) -> Self {
        Self { kind, message: message.into(), hint: hint.into(), status: None }
    }

    fn with_status(mut self, status: u16) -> Self {
        self.status = Some(status);
        self
    }

    pub fn text(&self) -> String {
        format!("{} {}", self.message, self.hint).trim().to_owned()
    }
}

fn field(step: Step) -> &'static str {
    match step {
        Step::Token => "OAuth URL",
        Step::Api => "API URL",
    }
}

fn server(step: Step) -> &'static str {
    match step {
        Step::Token => "The OAuth server",
        Step::Api => "The CPI API",
    }
}

fn use_url(step: Step) -> &'static str {
    match step {
        Step::Token => "Use the token URL from the service key (tokenurl), which usually ends with /oauth/token.",
        Step::Api => "Use the API URL from the service key (url), without a path.",
    }
}

/// The host name of a URL, or the URL itself if it has none or can't be parsed.
fn host(url: &str) -> String {
    reqwest::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_owned)).unwrap_or_else(|| url.to_owned())
}

/// Describes a failure of a request to `url` (the OAuth URL for the token step, the API URL for API calls).
pub fn describe(error: &CpiError, step: Step, url: &str) -> CpiProblem {
    let host = host(url);
    let field = field(step);
    match error {
        CpiError::InvalidUrl => {
            CpiProblem::new("invalid_url", format!("The {field} is not a valid URL."), use_url(step))
        }
        CpiError::Status(status) => describe_status(*status, step, &host),
        CpiError::Timeout => CpiProblem::new(
            "timeout",
            format!("{host} did not answer in time."),
            format!("Check the {field} and that this machine can reach it (proxy, firewall)."),
        ),
        CpiError::Unreachable(Unreachable::UnknownHost) => CpiProblem::new(
            "unreachable",
            format!("Can't reach {host}: the host name is unknown."),
            format!("Check the {field}."),
        ),
        CpiError::Unreachable(Unreachable::Refused) => CpiProblem::new(
            "unreachable",
            format!("Can't reach {host}: the connection was refused."),
            format!("Check the {field}, including the port."),
        ),
        CpiError::Unreachable(Unreachable::Tls(reason)) => CpiProblem::new(
            "tls",
            format!("The secure connection to {host} failed: {reason}."),
            format!("Check the {field}. A proxy that inspects HTTPS traffic can cause this."),
        ),
        CpiError::Unreachable(Unreachable::Other) => CpiProblem::new(
            "unreachable",
            format!("Can't connect to {host}."),
            format!("Check the {field} and that this machine can reach it (proxy, firewall)."),
        ),
        CpiError::TooManyRedirects => {
            CpiProblem::new("redirect", format!("The {field} redirects too often."), use_url(step))
        }
        CpiError::Transport(_) => CpiProblem::new(
            "unreachable",
            format!("The connection to {host} failed (transfer error)."),
            "Try again; if it keeps failing, check the network (proxy, firewall).",
        ),
        CpiError::UnexpectedResponse(_) => {
            let message = match step {
                Step::Token => "The OAuth URL did not return an access token.",
                Step::Api => "The API URL did not answer like the CPI LogFiles API.",
            };
            CpiProblem::new("unexpected_response", message, use_url(step))
        }
        CpiError::Local(_) | CpiError::Internal(_) => {
            CpiProblem::new("failed", "Unexpected error (local).", "The server log has the details.")
        }
    }
}

fn describe_status(status: u16, step: Step, host: &str) -> CpiProblem {
    let (server, field) = (server(step), field(step));
    let http = format!("(HTTP {status})");
    let problem = match (status, step) {
        (300..=399, _) => {
            CpiProblem::new("redirect", format!("The {field} redirects to another address {http}."), use_url(step))
        }
        (401, Step::Token) => CpiProblem::new(
            "invalid_credentials",
            format!("The OAuth server rejected the client ID or secret {http}."),
            "Copy the client ID and secret from the service key again.",
        ),
        (401, Step::Api) => CpiProblem::new(
            "token_rejected",
            format!("The CPI API did not accept the token {http}."),
            "Check that the API URL and the OAuth URL come from the same service key.",
        ),
        (403, Step::Api) => CpiProblem::new(
            "missing_role",
            format!("The credentials work, but they may not read log files {http}."),
            "Assign a role that allows reading log files to the service instance of this service key (see the SAP \
             documentation of the LogFiles API).",
        ),
        (404, Step::Token) => {
            CpiProblem::new("not_found", format!("The OAuth URL was not found {http}."), use_url(step))
        }
        (404, Step::Api) => {
            CpiProblem::new("not_found", format!("The API URL does not offer the LogFiles API {http}."), use_url(step))
        }
        (429, _) => CpiProblem::new(
            "rate_limited",
            format!("{host} is limiting requests {http}."),
            "Try again in a few minutes.",
        ),
        (500.., _) => {
            CpiProblem::new("server_error", format!("{server} had an internal error {http}."), "Try again later.")
        }
        _ => {
            let hint = match step {
                Step::Token => "Check the OAuth URL and the client ID.".to_owned(),
                Step::Api => format!("Check the {field}."),
            };
            CpiProblem::new("failed", format!("{server} refused the request {http}."), hint)
        }
    };
    problem.with_status(status)
}

/// The I/O errors of a chain, also those nested in each other: `io::Error::source` skips an inner I/O error, but a
/// refused connection or a TLS failure can sit one level down.
fn io_errors<'a>(chain: &[&'a (dyn Error + 'static)]) -> Vec<&'a std::io::Error> {
    let mut found = Vec::new();
    for error in chain {
        let mut current = error.downcast_ref::<std::io::Error>();
        while let Some(io) = current {
            found.push(io);
            current = io.get_ref().and_then(|inner| inner.downcast_ref::<std::io::Error>());
        }
    }
    found
}

/// What a failed connection was, from the chain of errors that led to it (`source()` of each). The HTTP library
/// wraps the socket, DNS and TLS errors; their texts are the only common ground.
pub fn classify_connect_error(error: &(dyn Error + 'static)) -> Unreachable {
    let mut chain = Vec::new();
    let mut next: Option<&(dyn Error + 'static)> = Some(error);
    while let Some(e) = next {
        chain.push(e);
        next = e.source();
    }
    let io_errors = io_errors(&chain);
    if io_errors.iter().any(|io| io.kind() == std::io::ErrorKind::ConnectionRefused) {
        return Unreachable::Refused;
    }
    let texts: Vec<String> = chain.iter().map(|e| e.to_string()).collect();
    let any = |needles: &[&str]| texts.iter().any(|t| needles.iter().any(|n| t.to_lowercase().contains(n)));
    if any(&[
        "dns error",
        "failed to lookup address",
        "name or service not known",
        "nodename nor servname",
        "no such host",
    ]) {
        return Unreachable::UnknownHost;
    }
    // The TLS layer reports its errors as `InvalidData` I/O errors that wrap them (the text then is the rustls one,
    // e.g. "invalid peer certificate: UnknownIssuer" or "received corrupt message of type InvalidContentType").
    let wrapped_tls = io_errors.iter().find(|io| io.kind() == std::io::ErrorKind::InvalidData).map(ToString::to_string);
    if let Some(reason) = wrapped_tls {
        return Unreachable::Tls(reason);
    }
    if let Some(reason) = texts.iter().find(|t| {
        let t = t.to_lowercase();
        t.contains("certificate") || t.contains("tls") || t.contains("handshake")
    }) {
        return Unreachable::Tls(reason.clone());
    }
    Unreachable::Other
}

#[cfg(test)]
mod tests {
    use super::*;

    const TOKEN_URL: &str = "https://auth.example.test/oauth/token";
    const API_URL: &str = "https://tenant.example.test";

    fn url(step: Step) -> &'static str {
        if step == Step::Token { TOKEN_URL } else { API_URL }
    }

    #[test]
    fn a_step_has_the_name_the_api_uses() {
        assert_eq!((Step::Token.as_str(), Step::Api.as_str()), ("token", "api"));
    }

    #[test]
    fn http_errors_are_described_by_status_and_step() {
        for (status, step, kind, words) in [
            (401, Step::Token, "invalid_credentials", "rejected the client ID or secret (HTTP 401)"),
            (400, Step::Token, "failed", "refused the request (HTTP 400)"),
            (404, Step::Token, "not_found", "OAuth URL was not found (HTTP 404)"),
            (503, Step::Token, "server_error", "OAuth server had an internal error (HTTP 503)"),
            (401, Step::Api, "token_rejected", "did not accept the token (HTTP 401)"),
            (403, Step::Api, "missing_role", "may not read log files (HTTP 403)"),
            (404, Step::Api, "not_found", "does not offer the LogFiles API (HTTP 404)"),
            (429, Step::Api, "rate_limited", "is limiting requests (HTTP 429)"),
            (500, Step::Api, "server_error", "CPI API had an internal error (HTTP 500)"),
            (302, Step::Token, "redirect", "redirects to another address (HTTP 302)"),
            (400, Step::Api, "failed", "The CPI API refused the request (HTTP 400)"),
            (403, Step::Token, "failed", "The OAuth server refused the request (HTTP 403)"),
        ] {
            let problem = describe(&CpiError::Status(status), step, url(step));
            assert_eq!(problem.kind, kind, "{status} {step:?}");
            assert!(problem.message.contains(words), "{status} {step:?}: {}", problem.message);
            assert!(!problem.hint.is_empty());
            assert_eq!(problem.status, Some(status));
        }
    }

    #[test]
    fn the_hints_say_what_to_check() {
        let hint = |status, step| describe(&CpiError::Status(status), step, url(step)).hint;
        assert!(hint(302, Step::Token).contains("tokenurl"));
        assert!(hint(302, Step::Api).contains("API URL from the service key"));
        assert_eq!(hint(400, Step::Token), "Check the OAuth URL and the client ID.");
        assert_eq!(hint(400, Step::Api), "Check the API URL.");
    }

    #[test]
    fn an_unknown_host_names_the_host_and_hides_the_technical_text() {
        let problem = describe(&CpiError::Unreachable(Unreachable::UnknownHost), Step::Token, TOKEN_URL);
        assert_eq!(problem.kind, "unreachable");
        assert_eq!(problem.message, "Can't reach auth.example.test: the host name is unknown.");
        assert_eq!(problem.hint, "Check the OAuth URL.");
        assert_eq!(problem.status, None);
    }

    #[test]
    fn a_refused_connection_and_other_connect_failures() {
        let refused = describe(&CpiError::Unreachable(Unreachable::Refused), Step::Api, API_URL);
        assert_eq!(refused.message, "Can't reach tenant.example.test: the connection was refused.");
        assert_eq!(refused.hint, "Check the API URL, including the port.");
        let other = describe(&CpiError::Unreachable(Unreachable::Other), Step::Api, API_URL);
        assert_eq!((other.kind, other.message.as_str()), ("unreachable", "Can't connect to tenant.example.test."));
    }

    #[test]
    fn an_untrusted_certificate_is_a_tls_problem() {
        let error = CpiError::Unreachable(Unreachable::Tls("self-signed certificate".into()));
        let problem = describe(&error, Step::Api, API_URL);
        assert_eq!(problem.kind, "tls");
        assert_eq!(problem.message, "The secure connection to tenant.example.test failed: self-signed certificate.");
        assert!(problem.hint.contains("proxy"));
    }

    #[test]
    fn a_timeout_names_the_field_to_check() {
        let problem = describe(&CpiError::Timeout, Step::Api, API_URL);
        assert_eq!(problem.kind, "timeout");
        assert_eq!(problem.message, "tenant.example.test did not answer in time.");
        assert!(problem.hint.contains("API URL"));
    }

    #[test]
    fn answers_that_are_not_the_expected_json() {
        for (step, message) in [
            (Step::Token, "The OAuth URL did not return an access token."),
            (Step::Api, "The API URL did not answer like the CPI LogFiles API."),
        ] {
            let problem = describe(&CpiError::UnexpectedResponse("<html>".into()), step, API_URL);
            assert_eq!((problem.kind, problem.message.as_str()), ("unexpected_response", message));
        }
    }

    #[test]
    fn invalid_urls_redirect_loops_transfer_errors_and_local_failures() {
        let problem = describe(&CpiError::InvalidUrl, Step::Token, TOKEN_URL);
        assert_eq!((problem.kind, problem.message.as_str()), ("invalid_url", "The OAuth URL is not a valid URL."));
        let problem = describe(&CpiError::TooManyRedirects, Step::Api, API_URL);
        assert_eq!((problem.kind, problem.message.as_str()), ("redirect", "The API URL redirects too often."));
        let problem = describe(&CpiError::Transport("connection reset".into()), Step::Api, API_URL);
        assert_eq!(problem.kind, "unreachable");
        assert!(problem.message.starts_with("The connection to tenant.example.test failed"));
        for error in [CpiError::Local("disk full".into()), CpiError::Internal("no token".into())] {
            let problem = describe(&error, Step::Api, API_URL);
            assert_eq!((problem.kind, problem.message.as_str()), ("failed", "Unexpected error (local)."));
        }
    }

    #[test]
    fn a_url_that_does_not_parse_is_named_as_it_is() {
        let url = "https://[::1/oauth";
        assert_eq!(describe(&CpiError::Timeout, Step::Api, url).message, format!("{url} did not answer in time."));
    }

    #[test]
    fn the_text_joins_message_and_hint() {
        let problem = describe(&CpiError::Status(429), Step::Api, API_URL);
        assert_eq!(problem.text(), "tenant.example.test is limiting requests (HTTP 429). Try again in a few minutes.");
        assert_eq!(CpiProblem::new("failed", "Only this.", "").text(), "Only this.");
    }

    #[derive(Debug)]
    struct Wrapped(String, Option<Box<dyn Error + Send + Sync>>);

    impl fmt::Display for Wrapped {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str(&self.0)
        }
    }

    impl Error for Wrapped {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            self.1.as_deref().map(|e| e as &(dyn Error + 'static))
        }
    }

    fn chain(texts: &[&str], last: Option<Box<dyn Error + Send + Sync>>) -> Wrapped {
        let mut inner = last;
        for text in texts.iter().rev() {
            inner = Some(Box::new(Wrapped((*text).to_owned(), inner)));
        }
        Wrapped(String::from("client error (Connect)"), inner)
    }

    #[test]
    fn connect_errors_are_told_apart_by_their_causes() {
        let refused =
            chain(&["tcp connect error"], Some(Box::new(std::io::Error::from(std::io::ErrorKind::ConnectionRefused))));
        assert_eq!(classify_connect_error(&refused), Unreachable::Refused);
        let dns = chain(
            &["dns error", "failed to lookup address information: nodename nor servname provided, or not known"],
            None,
        );
        assert_eq!(classify_connect_error(&dns), Unreachable::UnknownHost);
        let tls = chain(&["invalid peer certificate: UnknownIssuer"], None);
        assert_eq!(classify_connect_error(&tls), Unreachable::Tls("invalid peer certificate: UnknownIssuer".into()));
        let wrapped = chain(
            &[],
            Some(Box::new(std::io::Error::new(std::io::ErrorKind::InvalidData, "received corrupt message"))),
        );
        assert_eq!(classify_connect_error(&wrapped), Unreachable::Tls("received corrupt message".into()));
        let handshake = chain(&["received fatal alert: HandshakeFailure"], None);
        assert!(matches!(classify_connect_error(&handshake), Unreachable::Tls(_)));
        let other = chain(&["tcp connect error", "Network is unreachable (os error 51)"], None);
        assert_eq!(classify_connect_error(&other), Unreachable::Other);
    }

    #[test]
    fn the_error_texts_are_for_the_log() {
        assert_eq!(CpiError::Status(503).to_string(), "HTTP status 503");
        assert_eq!(CpiError::Unreachable(Unreachable::Tls("bad".into())).to_string(), "TLS error: bad");
        assert_eq!(CpiError::Unreachable(Unreachable::Refused).to_string(), "connection refused");
        assert_eq!(CpiError::Unreachable(Unreachable::UnknownHost).to_string(), "unknown host");
        assert_eq!(CpiError::Unreachable(Unreachable::Other).to_string(), "can't connect");
        assert_eq!(CpiError::Timeout.to_string(), "timeout");
        assert_eq!(CpiError::InvalidUrl.to_string(), "invalid URL");
        assert_eq!(CpiError::TooManyRedirects.to_string(), "too many redirects");
        assert_eq!(CpiError::Transport("reset".into()).to_string(), "reset");
    }
}
