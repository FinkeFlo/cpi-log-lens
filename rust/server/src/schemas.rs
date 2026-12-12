//! Request models (`backend/app/api/schemas.py`).

use crate::moment;
use crate::repo::schedules::Definition;
use crate::repo::tenants::Details;
use crate::validation::{Fields, Model, StringRule};
use regex::Regex;
use serde_json::Value;
use std::sync::LazyLock;

// The patterns are literals: a typo fails every test that parses a tenant, so `expect` cannot fail in production.
/// Tenant ids end up in URLs and directory names: lowercase letters, digits, `-` and `_` only.
#[allow(clippy::expect_used)]
static TENANT_ID: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z0-9][a-z0-9_-]{0,31}$").expect("a valid pattern"));
#[allow(clippy::expect_used)]
static HTTP_URL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^https?://\S+$").expect("a valid pattern"));

pub const LOG_TYPES: [&str; 2] = ["trace", "http"];
pub const MAX_HOURS: i64 = 24 * 365;
/// What the API shows instead of a stored client secret.
pub const SECRET_MASK: &str = "••••••••";

/// An empty or masked secret in a form means "keep the stored one": the edit form never pre-fills it.
pub fn is_blank_or_masked(secret: &str) -> bool {
    secret.is_empty() || secret.chars().all(|c| c == '•')
}

#[derive(Debug, Clone)]
pub struct TenantCreate {
    pub id: String,
    pub details: Details,
}

impl Model for TenantCreate {
    fn parse(fields: &mut Fields<'_>) -> Option<Self> {
        let id = fields.string("id", &StringRule::new(0, usize::MAX).pattern(&TENANT_ID));
        if id.as_deref() == Some("all") {
            fields.reject("id", "\"all\" is reserved", "all"); // "all" means every tenant
            return None;
        }
        let name = fields.string("name", &StringRule::new(1, 100));
        let api_url = fields.string("api_url", &StringRule::new(0, 500).pattern(&HTTP_URL));
        let oauth_url = fields.string("oauth_url", &StringRule::new(0, 500).pattern(&HTTP_URL));
        let client_id = fields.string("client_id", &StringRule::new(1, 500));
        let client_secret = fields.string("client_secret", &StringRule::new(0, 2000).secret()); // empty on update: keep
        Some(Self {
            id: id?,
            details: Details {
                name: name?,
                api_url: api_url?,
                oauth_url: oauth_url?,
                client_id: client_id?,
                client_secret: client_secret?,
            },
        })
    }
}

/// Connection details to test before they are saved. An empty or masked client secret means the stored secret of the
/// saved tenant `id`.
#[derive(Debug, Clone)]
pub struct ConnectionTest {
    pub id: Option<String>,
    pub api_url: String,
    pub oauth_url: String,
    pub client_id: String,
    pub client_secret: String,
}

impl Model for ConnectionTest {
    fn parse(fields: &mut Fields<'_>) -> Option<Self> {
        let id = fields.optional_string("id", &StringRule::new(0, usize::MAX).pattern(&TENANT_ID));
        let api_url = fields.string("api_url", &StringRule::new(0, 500).pattern(&HTTP_URL));
        let oauth_url = fields.string("oauth_url", &StringRule::new(0, 500).pattern(&HTTP_URL));
        let client_id = fields.string("client_id", &StringRule::new(1, 500));
        let client_secret = fields.string_or("client_secret", "", &StringRule::new(0, 2000).secret());
        Some(Self {
            id: id?,
            api_url: api_url?,
            oauth_url: oauth_url?,
            client_id: client_id?,
            client_secret: client_secret?,
        })
    }
}

/// The selection of the fetch form that is saved as the default.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DefaultFetchConfig {
    pub tenants: Vec<String>,
    pub log_types: Vec<String>,
    pub hours: i64,
}

impl Model for DefaultFetchConfig {
    fn parse(fields: &mut Fields<'_>) -> Option<Self> {
        let tenants = fields.list("tenants", &["all"], None);
        let log_types = fields.list("log_types", &LOG_TYPES, Some(&LOG_TYPES));
        let hours = fields.integer("hours", 24, 0, MAX_HOURS); // 0 = no filter
        Some(Self { tenants: tenants?, log_types: log_types?, hours: hours? })
    }
}

impl DefaultFetchConfig {
    /// As it is stored: compact JSON in the field order of the model.
    pub fn to_json(&self) -> String {
        let list = |items: &[String]| Value::from(items.to_vec()).to_string();
        format!(
            "{{\"tenants\":{},\"log_types\":{},\"hours\":{}}}",
            list(&self.tenants),
            list(&self.log_types),
            self.hours
        )
    }
}

/// The longest interval of a schedule: a week.
pub const MAX_INTERVAL_MINUTES: i64 = 7 * 24 * 60;

/// The body of a schedule: create and update take the same fields. A name is required; the rest has defaults.
impl Model for Definition {
    fn parse(fields: &mut Fields<'_>) -> Option<Self> {
        let name = fields.string("name", &StringRule::new(1, 100));
        let tenants = fields.list("tenants", &["all"], None);
        let log_types = fields.list("log_types", &["trace", "http"], Some(&LOG_TYPES));
        let hours = fields.integer("hours", 1, 0, MAX_HOURS); // the range every run fetches; 0 = all there is
        let interval_minutes = fields.integer("interval_minutes", 15, 5, MAX_INTERVAL_MINUTES);
        let enabled = fields.boolean("enabled", true);
        Some(Self {
            name: name?,
            tenants: tenants?,
            log_types: log_types?,
            hours: hours?,
            interval_minutes: interval_minutes?,
            enabled: enabled?,
        })
    }
}

const ANY_TEXT: StringRule<'static> = StringRule::new(0, usize::MAX);

/// A date or datetime field: absent or `null` is `None`; a value is normalized (see `moment::normalize_bound`).
fn date_bound(fields: &mut Fields<'_>, name: &str) -> Option<Option<String>> {
    let value = fields.optional_string(name, &ANY_TEXT)?;
    match value.as_deref().map(moment::normalize_bound) {
        None => Some(None),
        Some(Ok(normalized)) => Some(Some(normalized)),
        Some(Err(message)) => {
            fields.reject(name, message, value.as_deref().unwrap_or(""));
            None
        }
    }
}

/// The body of `POST /api/query`. Unknown fields are ignored.
#[derive(Debug, Clone)]
pub struct QueryRequest {
    pub tenant: Option<String>,
    pub level: Option<String>,
    pub iflow: Option<String>,
    pub grep: Option<String>,
    pub date_from: Option<String>,
    pub date_to: Option<String>,
    /// As asked; the endpoint keeps it between 1 and 200.
    pub limit: i64,
}

impl Model for QueryRequest {
    fn parse(fields: &mut Fields<'_>) -> Option<Self> {
        let tenant = fields.optional_string("tenant", &ANY_TEXT);
        let level = fields.optional_string("level", &ANY_TEXT);
        let iflow = fields.optional_string("iflow", &ANY_TEXT);
        let grep = fields.optional_string("grep", &ANY_TEXT);
        let date_from = date_bound(fields, "date_from");
        let date_to = date_bound(fields, "date_to");
        let limit = fields.integer("limit", 50, i64::MIN, i64::MAX);
        let (tenant, level, iflow, grep, date_from, date_to, limit) =
            (tenant?, level?, iflow?, grep?, date_from?, date_to?, limit?);
        if let Err(message) = moment::check_range(date_from.as_deref(), date_to.as_deref()) {
            fields.reject_model(message);
            return None;
        }
        Some(Self { tenant, level, iflow, grep, date_from, date_to, limit })
    }
}

/// The query string of `GET /api/logs`.
#[derive(Debug, Clone)]
pub struct LogsQuery {
    pub tenant: Option<String>,
    pub level: Option<String>,
    pub iflow: Option<String>,
    pub grep: Option<String>,
    pub date_from: Option<String>,
    pub date_to: Option<String>,
    pub page: Option<i64>,
    pub cursor: Option<String>,
    pub at: Option<String>,
    pub page_size: i64,
    pub count: bool,
}

impl Model for LogsQuery {
    fn parse(fields: &mut Fields<'_>) -> Option<Self> {
        let tenant = fields.optional_string("tenant", &ANY_TEXT);
        let level = fields.optional_string("level", &ANY_TEXT);
        let iflow = fields.optional_string("iflow", &ANY_TEXT);
        let grep = fields.optional_string("grep", &ANY_TEXT);
        let date_from = fields.optional_string("date_from", &ANY_TEXT);
        let date_to = fields.optional_string("date_to", &ANY_TEXT);
        let page = fields.optional_integer("page", 1, 1_000_000);
        // "o" + 22-character timestamp + "_" + 19 digits
        let cursor = fields.optional_string("cursor", &StringRule::new(0, 43));
        let at = fields.optional_string("at", &ANY_TEXT);
        let page_size = fields.integer("page_size", 100, 1, 500);
        let count = fields.boolean("count", true);
        Some(Self {
            tenant: tenant?,
            level: level?,
            iflow: iflow?,
            grep: grep?,
            date_from: date_from?,
            date_to: date_to?,
            page: page?,
            cursor: cursor?,
            at: at?,
            page_size: page_size?,
            count: count?,
        })
    }
}

/// The query string of `GET /api/fetch/runs`: how many runs to list.
#[derive(Debug, Clone, Copy)]
pub struct RunsQuery {
    pub limit: i64,
}

impl Model for RunsQuery {
    fn parse(fields: &mut Fields<'_>) -> Option<Self> {
        Some(Self { limit: fields.integer("limit", 20, 1, 200)? })
    }
}

/// The body of `POST /api/db/cleanup`: delete entries older than this many days, optionally of one tenant.
#[derive(Debug, Clone)]
pub struct CleanupRequest {
    pub older_than_days: i64,
    pub tenant: Option<String>,
}

impl Model for CleanupRequest {
    fn parse(fields: &mut Fields<'_>) -> Option<Self> {
        let older_than_days = fields.required_integer("older_than_days", 1, 36500);
        let tenant = fields.optional_string("tenant", &ANY_TEXT);
        Some(Self { older_than_days: older_than_days?, tenant: tenant? })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn parse<T: Model>(value: &Value) -> Result<T, Vec<Value>> {
        let mut fields = Fields::new(value.as_object().unwrap());
        match T::parse(&mut fields) {
            Some(model) if fields.errors.is_empty() => Ok(model),
            _ => Err(fields.errors),
        }
    }

    fn tenant(overrides: Value) -> Value {
        let mut body = json!({
            "id": "acme", "name": "Acme", "api_url": "https://acme.example.com",
            "oauth_url": "https://acme.example.com/oauth/token", "client_id": "c", "client_secret": "s",
        });
        body.as_object_mut().unwrap().extend(overrides.as_object().unwrap().clone());
        body
    }

    #[test]
    fn a_valid_tenant_is_read() {
        let model: TenantCreate = parse(&tenant(json!({}))).unwrap();
        assert_eq!((model.id.as_str(), model.details.name.as_str()), ("acme", "Acme"));
        assert!(parse::<TenantCreate>(&tenant(json!({"id": "0-prod_eu1", "client_secret": ""}))).is_ok());
        assert!(parse::<TenantCreate>(&tenant(json!({"id": "x".repeat(32)}))).is_ok());
    }

    #[test]
    fn invalid_tenants_name_the_field() {
        for (field, value) in [
            ("id", json!("Acme")),
            ("id", json!("has space")),
            ("id", json!("-lead")),
            ("id", json!("x".repeat(33))),
            ("id", json!("")),
            ("id", json!("all")),
            ("name", json!("")),
            ("name", json!("n".repeat(101))),
            ("api_url", json!("ftp://a.example")),
            ("api_url", json!("a.example")),
            ("api_url", json!("https://has space.example")),
            ("api_url", json!(format!("https://{}", "a".repeat(500)))),
            ("oauth_url", json!("not a url")),
            ("client_id", json!("")),
            ("client_secret", json!("s".repeat(2001))),
        ] {
            let errors = parse::<TenantCreate>(&tenant(json!({ field: value.clone() }))).unwrap_err();
            assert_eq!(errors.len(), 1, "{field}={value}: {errors:?}");
            assert_eq!(errors[0]["loc"], json!(["body", field]));
        }
        let errors = parse::<TenantCreate>(&json!({})).unwrap_err();
        assert_eq!(errors.len(), 6);
    }

    #[test]
    fn the_reserved_id_has_its_own_message() {
        let errors = parse::<TenantCreate>(&tenant(json!({"id": "all"}))).unwrap_err();
        assert_eq!(errors[0]["msg"], "Value error, \"all\" is reserved");
    }

    #[test]
    fn a_secret_that_is_empty_or_masked_means_keep_the_stored_one() {
        for secret in ["", "•", SECRET_MASK] {
            assert!(is_blank_or_masked(secret), "{secret:?}");
        }
        for secret in ["x", "•x", " "] {
            assert!(!is_blank_or_masked(secret), "{secret:?}");
        }
    }

    #[test]
    fn the_fetch_form_default_has_defaults_and_limits() {
        let config: DefaultFetchConfig = parse(&json!({})).unwrap();
        assert_eq!(config.to_json(), r#"{"tenants":["all"],"log_types":["trace","http"],"hours":24}"#);
        let config: DefaultFetchConfig =
            parse(&json!({"tenants": ["a", "b"], "log_types": ["http"], "hours": 0})).unwrap();
        assert_eq!(config.to_json(), r#"{"tenants":["a","b"],"log_types":["http"],"hours":0}"#);
        assert!(parse::<DefaultFetchConfig>(&json!({"hours": 24 * 365})).is_ok());
        for (body, field) in [
            (json!({"tenants": []}), "tenants"),
            (json!({"log_types": []}), "log_types"),
            (json!({"log_types": ["debug"]}), "log_types"),
            (json!({"hours": -1}), "hours"),
            (json!({"hours": 24 * 365 + 1}), "hours"),
        ] {
            let errors = parse::<DefaultFetchConfig>(&body).unwrap_err();
            assert!(errors.iter().all(|e| e["loc"][1] == field), "{body}: {errors:?}");
        }
    }

    #[test]
    fn a_schedule_has_defaults_and_limits() {
        let schedule: Definition = parse(&json!({"name": "nightly"})).unwrap();
        assert_eq!(
            schedule,
            Definition {
                name: "nightly".into(),
                tenants: vec!["all".into()],
                log_types: vec!["trace".into(), "http".into()],
                hours: 1,
                interval_minutes: 15,
                enabled: true,
            }
        );
        let schedule: Definition = parse(&json!({
            "name": "n", "tenants": ["a"], "log_types": ["http"], "hours": 0, "interval_minutes": 5, "enabled": false,
        }))
        .unwrap();
        assert_eq!(
            (schedule.tenants, schedule.log_types, schedule.hours, schedule.interval_minutes, schedule.enabled),
            (vec!["a".to_owned()], vec!["http".to_owned()], 0, 5, false)
        );
        let longest = json!({"name": "x".repeat(100), "hours": 24 * 365, "interval_minutes": 7 * 24 * 60});
        assert!(parse::<Definition>(&longest).is_ok());
    }

    #[test]
    fn an_invalid_schedule_names_the_field() {
        for (body, field) in [
            (json!({}), "name"),
            (json!({"name": ""}), "name"),
            (json!({"name": "n".repeat(101)}), "name"),
            (json!({"name": "x", "tenants": []}), "tenants"),
            (json!({"name": "x", "log_types": []}), "log_types"),
            (json!({"name": "x", "log_types": ["debug"]}), "log_types"),
            (json!({"name": "x", "hours": -1}), "hours"),
            (json!({"name": "x", "hours": 24 * 365 + 1}), "hours"),
            (json!({"name": "x", "interval_minutes": 4}), "interval_minutes"),
            (json!({"name": "x", "interval_minutes": 7 * 24 * 60 + 1}), "interval_minutes"),
            (json!({"name": "x", "interval_minutes": "often"}), "interval_minutes"),
            (json!({"name": "x", "enabled": "maybe"}), "enabled"),
        ] {
            let errors = parse::<Definition>(&body).unwrap_err();
            assert!(!errors.is_empty() && errors.iter().all(|e| e["loc"][1] == field), "{body}: {errors:?}");
        }
        let errors = parse::<Definition>(&json!({"name": "", "interval_minutes": 1})).unwrap_err();
        assert_eq!(errors.len(), 2, "every wrong field is reported: {errors:?}");
    }

    #[test]
    fn a_name_with_quotes_is_stored_as_valid_json() {
        let config = DefaultFetchConfig { tenants: vec!["a\"b".into()], log_types: vec!["trace".into()], hours: 1 };
        let parsed: Value = serde_json::from_str(&config.to_json()).unwrap();
        assert_eq!(parsed["tenants"], json!(["a\"b"]));
    }
}
