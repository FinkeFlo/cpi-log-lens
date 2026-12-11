//! Request validation that answers like FastAPI and pydantic (`backend/app/api/schemas.py`): a 422 whose
//! `detail` lists every invalid field as `{type, loc, msg, input, ctx}`. The UI shows `loc` and `msg`.
//!
//! A model describes its fields with [`Fields`]; [`Body`] is the extractor that reads the JSON body, validates it and
//! hands the model to the handler, so a handler never runs on invalid input.

use crate::error::ApiError;
use axum::body::Bytes;
use axum::extract::{FromRequest, FromRequestParts, Request};
use axum::http::header;
use regex::Regex;
use serde_json::{Map, Number, Value, json};

/// A request body that validates itself.
pub trait Model: Sized {
    /// Reads the fields, recording what is wrong in `fields`. `None` when anything is.
    fn parse(fields: &mut Fields<'_>) -> Option<Self>;
}

/// The JSON body of a request as a validated model.
#[derive(Debug)]
pub struct Body<T>(pub T);

impl<S, T> FromRequest<S> for Body<T>
where
    S: Send + Sync,
    T: Model,
{
    type Rejection = ApiError;

    async fn from_request(request: Request, state: &S) -> Result<Self, ApiError> {
        let is_json = request
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.split(';').next().unwrap_or("").trim().to_ascii_lowercase())
            .is_some_and(|essence| essence == "application/json" || essence.ends_with("+json"));
        let bytes = Bytes::from_request(request, state).await.map_err(|e| ApiError::new(e.status(), e.body_text()))?;
        let object = read_object(&bytes, is_json).map_err(ApiError::validation)?;
        let mut fields = Fields::new(&object);
        let model = T::parse(&mut fields);
        match (model, fields.errors.is_empty()) {
            (Some(model), true) => Ok(Self(model)),
            _ => Err(ApiError::validation(fields.errors)),
        }
    }
}

/// The query string of a request as a validated model.
#[derive(Debug)]
pub struct Params<T>(pub T);

impl<S, T> FromRequestParts<S> for Params<T>
where
    S: Send + Sync,
    T: Model,
{
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut axum::http::request::Parts, state: &S) -> Result<Self, ApiError> {
        let axum::extract::Query(pairs) =
            axum::extract::Query::<std::collections::HashMap<String, String>>::from_request_parts(parts, state)
                .await
                .map_err(|e| ApiError::new(e.status(), e.body_text()))?;
        let object: Map<String, Value> = pairs.into_iter().map(|(name, text)| (name, Value::String(text))).collect();
        let mut fields = Fields::query(&object);
        match (T::parse(&mut fields), fields.errors.is_empty()) {
            (Some(model), true) => Ok(Self(model)),
            _ => Err(ApiError::validation(fields.errors)),
        }
    }
}

/// A path parameter that has to be an integer. Python's integers have no limit, so a number beyond a database id is
/// still an integer (`None`: nothing can have it).
pub fn path_integer(name: &str, text: &str) -> Result<Option<i64>, ApiError> {
    text.parse::<i128>().map(|number| i64::try_from(number).ok()).map_err(|_| {
        let msg = "Input should be a valid integer, unable to parse string as an integer";
        ApiError::validation(vec![error("int_parsing", vec![json!("path"), json!(name)], msg, json!(text))])
    })
}

const NOT_AN_OBJECT: &str = "Input should be a valid dictionary or object to extract fields from";

fn error(kind: &str, loc: Vec<Value>, msg: impl Into<String>, input: Value) -> Value {
    json!({ "type": kind, "loc": loc, "msg": msg.into(), "input": input })
}

/// The JSON object of a body, or the errors of what it is instead.
fn read_object(bytes: &[u8], is_json: bool) -> Result<Map<String, Value>, Vec<Value>> {
    if bytes.is_empty() {
        return Err(vec![error("missing", vec![json!("body")], "Field required", Value::Null)]);
    }
    let value = if is_json {
        serde_json::from_slice::<Value>(bytes).map_err(|e| {
            let offset =
                bytes.split(|b| *b == b'\n').take(e.line().saturating_sub(1)).map(|line| line.len() + 1).sum::<usize>()
                    + e.column().saturating_sub(1);
            let mut found = error("json_invalid", vec![json!("body"), json!(offset)], "JSON decode error", json!({}));
            found["ctx"] = json!({ "error": e.to_string() });
            vec![found]
        })?
    } else {
        Value::String(String::from_utf8_lossy(bytes).into_owned())
    };
    match value {
        Value::Object(object) => Ok(object),
        other => Err(vec![error("model_attributes_type", vec![json!("body")], NOT_AN_OBJECT, other)]),
    }
}

/// How a string field is checked.
#[derive(Debug)]
pub struct StringRule<'a> {
    pub min_len: usize,
    pub max_len: usize,
    pub pattern: Option<&'a Regex>,
    /// A secret is never echoed in an error.
    pub secret: bool,
}

impl<'a> StringRule<'a> {
    pub const fn new(min_len: usize, max_len: usize) -> Self {
        Self { min_len, max_len, pattern: None, secret: false }
    }

    pub const fn pattern(self, pattern: &'a Regex) -> Self {
        Self { pattern: Some(pattern), ..self }
    }

    pub const fn secret(self) -> Self {
        Self { secret: true, ..self }
    }
}

/// The fields of one JSON object, and the errors found while reading them.
#[derive(Debug)]
pub struct Fields<'a> {
    object: &'a Map<String, Value>,
    /// Where the fields come from, the first element of an error's `loc`: `body` or `query`.
    source: &'static str,
    pub errors: Vec<Value>,
}

impl<'a> Fields<'a> {
    /// The fields of a JSON body.
    pub fn new(object: &'a Map<String, Value>) -> Self {
        Self { object, source: "body", errors: Vec::new() }
    }

    /// The parameters of a query string (all values are strings).
    pub fn query(object: &'a Map<String, Value>) -> Self {
        Self { object, source: "query", errors: Vec::new() }
    }

    fn fail(&mut self, kind: &str, loc: Vec<Value>, msg: impl Into<String>, input: Value, ctx: Option<Value>) {
        let mut found = error(kind, loc, msg, input);
        if let Some(ctx) = ctx {
            found["ctx"] = ctx;
        }
        self.errors.push(found);
    }

    fn at(&self, name: &str) -> Vec<Value> {
        vec![json!(self.source), json!(name)]
    }

    /// A required string.
    pub fn string(&mut self, name: &str, rule: &StringRule<'_>) -> Option<String> {
        let Some(value) = self.object.get(name) else {
            let loc = self.at(name);
            self.fail("missing", loc, "Field required", Value::Object(self.object.clone()), None);
            return None;
        };
        let shown = if rule.secret { Value::Null } else { value.clone() };
        let Some(text) = value.as_str() else {
            self.fail("string_type", self.at(name), "Input should be a valid string", shown, None);
            return None;
        };
        let length = text.chars().count();
        if length < rule.min_len {
            let plural = if rule.min_len == 1 { "" } else { "s" };
            let msg = format!("String should have at least {} character{plural}", rule.min_len);
            self.fail("string_too_short", self.at(name), msg, shown, Some(json!({ "min_length": rule.min_len })));
        } else if length > rule.max_len {
            let msg = format!("String should have at most {} characters", rule.max_len);
            self.fail("string_too_long", self.at(name), msg, shown, Some(json!({ "max_length": rule.max_len })));
        } else if let Some(pattern) = rule.pattern.filter(|p| !p.is_match(text)) {
            let msg = format!("String should match pattern '{}'", pattern.as_str());
            self.fail(
                "string_pattern_mismatch",
                self.at(name),
                msg,
                shown,
                Some(json!({ "pattern": pattern.as_str() })),
            );
        } else {
            return Some(text.to_owned());
        }
        None
    }

    /// A string that has a default and is not required.
    pub fn string_or(&mut self, name: &str, default: &str, rule: &StringRule<'_>) -> Option<String> {
        if self.object.contains_key(name) { self.string(name, rule) } else { Some(default.to_owned()) }
    }

    /// An optional string: absent or `null` is `None`.
    pub fn optional_string(&mut self, name: &str, rule: &StringRule<'_>) -> Option<Option<String>> {
        match self.object.get(name) {
            None | Some(Value::Null) => Some(None),
            Some(_) => self.string(name, rule).map(Some),
        }
    }

    /// A list of strings with at least one item; `allowed` limits the items to a set of values.
    pub fn list(&mut self, name: &str, default: &[&str], allowed: Option<&[&str]>) -> Option<Vec<String>> {
        let Some(value) = self.object.get(name) else {
            return Some(default.iter().map(|s| (*s).to_owned()).collect());
        };
        let Some(items) = value.as_array() else {
            self.fail("list_type", self.at(name), "Input should be a valid list", value.clone(), None);
            return None;
        };
        let mut out = Vec::new();
        let mut valid = true;
        for (index, item) in items.iter().enumerate() {
            let loc = vec![json!(self.source), json!(name), json!(index)];
            match (item.as_str(), allowed) {
                (Some(text), None) => out.push(text.to_owned()),
                (Some(text), Some(allowed)) if allowed.contains(&text) => out.push(text.to_owned()),
                (_, Some(allowed)) => {
                    let expected = match allowed {
                        [] => String::new(),
                        [only] => format!("'{only}'"),
                        [head @ .., last] => {
                            format!(
                                "{} or '{last}'",
                                head.iter().map(|a| format!("'{a}'")).collect::<Vec<_>>().join(", ")
                            )
                        }
                    };
                    let msg = format!("Input should be {expected}");
                    self.fail("literal_error", loc, msg, item.clone(), Some(json!({ "expected": expected })));
                    valid = false;
                }
                (None, None) => {
                    self.fail("string_type", loc, "Input should be a valid string", item.clone(), None);
                    valid = false;
                }
            }
        }
        if valid && out.is_empty() {
            let msg = "List should have at least 1 item after validation, not 0";
            let ctx = json!({ "field_type": "List", "min_length": 1, "actual_length": 0 });
            self.fail("too_short", self.at(name), msg, value.clone(), Some(ctx));
            return None;
        }
        valid.then_some(out)
    }

    /// An integer in `min..=max`. Like pydantic, a whole number written as a float, a digit string or a bool is
    /// accepted.
    pub fn integer(&mut self, name: &str, default: i64, min: i64, max: i64) -> Option<i64> {
        let Some(value) = self.object.get(name) else { return Some(default) };
        let number = match value {
            Value::Number(n) => match whole_number(n) {
                Some(whole) => whole,
                None => {
                    let (kind, msg) = if n.is_f64() {
                        ("int_from_float", "Input should be a valid integer, got a number with a fractional part")
                    } else {
                        ("int_parsing", "Input should be a valid integer, unable to parse string as an integer")
                    };
                    self.fail(kind, self.at(name), msg, value.clone(), None);
                    return None;
                }
            },
            Value::String(text) => match text.trim().parse::<i64>() {
                Ok(parsed) => parsed,
                Err(_) => {
                    let msg = "Input should be a valid integer, unable to parse string as an integer";
                    self.fail("int_parsing", self.at(name), msg, value.clone(), None);
                    return None;
                }
            },
            Value::Bool(flag) => i64::from(*flag),
            other => {
                self.fail("int_type", self.at(name), "Input should be a valid integer", other.clone(), None);
                return None;
            }
        };
        if number < min {
            let msg = format!("Input should be greater than or equal to {min}");
            self.fail("greater_than_equal", self.at(name), msg, value.clone(), Some(json!({ "ge": min })));
            None
        } else if number > max {
            let msg = format!("Input should be less than or equal to {max}");
            self.fail("less_than_equal", self.at(name), msg, value.clone(), Some(json!({ "le": max })));
            None
        } else {
            Some(number)
        }
    }

    /// A required integer in `min..=max`.
    pub fn required_integer(&mut self, name: &str, min: i64, max: i64) -> Option<i64> {
        if self.object.contains_key(name) {
            return self.integer(name, 0, min, max);
        }
        let loc = self.at(name);
        self.fail("missing", loc, "Field required", Value::Object(self.object.clone()), None);
        None
    }

    /// An integer that may be absent.
    pub fn optional_integer(&mut self, name: &str, min: i64, max: i64) -> Option<Option<i64>> {
        if self.object.contains_key(name) { self.integer(name, 0, min, max).map(Some) } else { Some(None) }
    }

    /// A boolean (`true`, `false`, or for a query `1`, `yes`, `on`, ...).
    pub fn boolean(&mut self, name: &str, default: bool) -> Option<bool> {
        let Some(value) = self.object.get(name) else { return Some(default) };
        let parsed = match value {
            Value::Bool(flag) => Some(*flag),
            Value::String(text) => parse_bool(text),
            Value::Number(n) => match n.as_i64() {
                Some(0) => Some(false),
                Some(1) => Some(true),
                _ => None,
            },
            _ => None,
        };
        if parsed.is_none() {
            let msg = "Input should be a valid boolean, unable to interpret input";
            self.fail("bool_parsing", self.at(name), msg, value.clone(), None);
        }
        parsed
    }

    /// A rule that concerns the model as a whole, not one field.
    pub fn reject_model(&mut self, msg: &str) {
        let input = Value::Object(self.object.clone());
        let msg = format!("Value error, {msg}");
        self.fail("value_error", vec![json!(self.source)], msg, input, Some(json!({ "error": {} })));
    }

    /// A rule of the model that the fields cannot express.
    pub fn reject(&mut self, name: &str, msg: &str, input: &str) {
        let msg = format!("Value error, {msg}");
        self.fail("value_error", self.at(name), msg, json!(input), Some(json!({ "error": {} })));
    }
}

fn whole_number(n: &Number) -> Option<i64> {
    n.as_i64().or_else(|| {
        n.as_f64().filter(|f| f.fract() == 0.0 && f.abs() < 9.0e15).map(|f| {
            // Whole and well inside the range of i64: the conversion is exact.
            #[allow(clippy::cast_possible_truncation)]
            let whole = f as i64;
            whole
        })
    })
}

/// A boolean the way pydantic reads text (`1`, `true`, `yes`, `on`, `t`, `y` and their opposites).
fn parse_bool(text: &str) -> Option<bool> {
    match text.to_ascii_lowercase().as_str() {
        "1" | "true" | "t" | "yes" | "y" | "on" => Some(true),
        "0" | "false" | "f" | "no" | "n" | "off" => Some(false),
        _ => None,
    }
}

/// A boolean query parameter.
pub fn query_bool(name: &str, text: &str) -> Result<bool, ApiError> {
    parse_bool(text).ok_or_else(|| {
        ApiError::validation(vec![error(
            "bool_parsing",
            vec![json!("query"), json!(name)],
            "Input should be a valid boolean, unable to interpret input",
            json!(text),
        )])
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::LazyLock;

    static LOWER: LazyLock<Regex> = LazyLock::new(|| Regex::new("^[a-z]+$").unwrap());

    struct Sample {
        name: String,
        secret: String,
        tags: Vec<String>,
        kinds: Vec<String>,
        hours: i64,
        nick: Option<String>,
    }

    impl Model for Sample {
        fn parse(f: &mut Fields<'_>) -> Option<Self> {
            let name = f.string("name", &StringRule::new(1, 5).pattern(&LOWER));
            let secret = f.string("secret", &StringRule::new(0, 4).secret());
            let tags = f.list("tags", &["all"], None);
            let kinds = f.list("kinds", &["a"], Some(&["a", "b"]));
            let hours = f.integer("hours", 24, 0, 100);
            let nick = f.optional_string("nick", &StringRule::new(1, 3));
            Some(Self { name: name?, secret: secret?, tags: tags?, kinds: kinds?, hours: hours?, nick: nick? })
        }
    }

    fn parse(value: &Value) -> Result<Sample, Vec<Value>> {
        let object = value.as_object().unwrap();
        let mut fields = Fields::new(object);
        match Sample::parse(&mut fields) {
            Some(sample) if fields.errors.is_empty() => Ok(sample),
            _ => Err(fields.errors),
        }
    }

    fn only_error(value: Value) -> Value {
        let mut errors = parse(&value).err().expect("expected an error");
        assert_eq!(errors.len(), 1, "{errors:?}");
        errors.remove(0)
    }

    #[test]
    fn defaults_apply_to_what_is_absent() {
        let sample = parse(&json!({"name": "ab", "secret": ""})).unwrap();
        assert_eq!((sample.name.as_str(), sample.secret.as_str()), ("ab", ""));
        assert_eq!(
            (sample.tags, sample.kinds, sample.hours, sample.nick),
            (vec!["all".into()], vec!["a".into()], 24, None)
        );
    }

    #[test]
    fn every_field_is_checked_and_all_errors_are_reported() {
        let errors = parse(&json!({})).err().unwrap();
        let fields: Vec<_> = errors.iter().map(|e| e["loc"][1].as_str().unwrap().to_owned()).collect();
        assert_eq!(fields, ["name", "secret"]);
        assert!(errors.iter().all(|e| e["type"] == "missing" && e["msg"] == "Field required"));
        let errors = parse(&json!({"name": "", "secret": "x", "hours": -1, "tags": []})).err().unwrap();
        assert_eq!(errors.len(), 3);
    }

    #[test]
    fn strings_are_checked_for_type_length_and_pattern() {
        let e = only_error(json!({"name": 5, "secret": ""}));
        assert_eq!(
            (e["type"].as_str(), e["msg"].as_str()),
            (Some("string_type"), Some("Input should be a valid string"))
        );
        assert_eq!(e["loc"], json!(["body", "name"]));
        assert_eq!(e["input"], json!(5));
        let e = only_error(json!({"name": "", "secret": ""}));
        assert_eq!(
            (e["type"].as_str(), e["msg"].as_str()),
            (Some("string_too_short"), Some("String should have at least 1 character"))
        );
        let e = only_error(json!({"name": "abcdef", "secret": ""}));
        assert_eq!(
            (e["type"].as_str(), e["msg"].as_str()),
            (Some("string_too_long"), Some("String should have at most 5 characters"))
        );
        let e = only_error(json!({"name": "AB", "secret": ""}));
        assert_eq!(e["type"], "string_pattern_mismatch");
        assert_eq!(e["msg"], "String should match pattern '^[a-z]+$'");
        // a length counts characters, not bytes
        assert!(parse(&json!({"name": "abcde", "secret": "ääää"})).is_ok());
    }

    #[test]
    fn a_secret_is_never_echoed() {
        let e = only_error(json!({"name": "ab", "secret": "much too long"}));
        assert_eq!(e["type"], "string_too_long");
        assert_eq!(e["input"], Value::Null);
        assert!(!e.to_string().contains("much too long"));
    }

    #[test]
    fn lists_are_checked_for_type_items_and_length() {
        let e = only_error(json!({"name": "ab", "secret": "", "tags": "a"}));
        assert_eq!(e["type"], "list_type");
        let e = only_error(json!({"name": "ab", "secret": "", "tags": [1]}));
        assert_eq!((e["type"].as_str(), e["loc"].clone()), (Some("string_type"), json!(["body", "tags", 0])));
        let e = only_error(json!({"name": "ab", "secret": "", "tags": []}));
        assert_eq!(e["type"], "too_short");
        assert_eq!(e["msg"], "List should have at least 1 item after validation, not 0");
        let e = only_error(json!({"name": "ab", "secret": "", "kinds": ["a", "x"]}));
        assert_eq!(
            (e["type"].as_str(), e["msg"].as_str()),
            (Some("literal_error"), Some("Input should be 'a' or 'b'"))
        );
        assert_eq!(e["loc"], json!(["body", "kinds", 1]));
        let sample = parse(&json!({"name": "ab", "secret": "", "tags": ["x", "y"], "kinds": ["b"]})).unwrap();
        assert_eq!((sample.tags, sample.kinds), (vec!["x".to_owned(), "y".to_owned()], vec!["b".to_owned()]));
    }

    #[test]
    fn a_single_allowed_value_reads_naturally() {
        let object = json!({"k": ["z"]});
        let mut fields = Fields::new(object.as_object().unwrap());
        assert!(fields.list("k", &["a"], Some(&["a"])).is_none());
        assert_eq!(fields.errors[0]["msg"], "Input should be 'a'");
    }

    #[test]
    fn integers_are_read_like_pydantic_does() {
        let hours = |value: Value| parse(&json!({"name": "ab", "secret": "", "hours": value})).map(|s| s.hours);
        assert_eq!(hours(json!(7)).unwrap(), 7);
        assert_eq!(hours(json!(7.0)).unwrap(), 7);
        assert_eq!(hours(json!("7")).unwrap(), 7);
        assert_eq!(hours(json!(true)).unwrap(), 1);
        let kind = |value: Value| hours(value).unwrap_err()[0]["type"].as_str().unwrap().to_owned();
        assert_eq!(kind(json!(1.5)), "int_from_float");
        assert_eq!(kind(json!("x")), "int_parsing");
        assert_eq!(kind(json!(u64::MAX)), "int_parsing");
        assert_eq!(kind(json!(null)), "int_type");
        assert_eq!(kind(json!([1])), "int_type");
        assert_eq!(kind(json!(-1)), "greater_than_equal");
        assert_eq!(kind(json!(101)), "less_than_equal");
        let e = hours(json!(-1)).unwrap_err().remove(0);
        assert_eq!(
            (e["msg"].as_str(), e["ctx"].clone()),
            (Some("Input should be greater than or equal to 0"), json!({"ge": 0}))
        );
    }

    #[test]
    fn an_optional_string_may_be_absent_or_null() {
        for value in [json!({"name": "ab", "secret": ""}), json!({"name": "ab", "secret": "", "nick": null})] {
            assert_eq!(parse(&value).unwrap().nick, None);
        }
        assert_eq!(parse(&json!({"name": "ab", "secret": "", "nick": "x"})).unwrap().nick.as_deref(), Some("x"));
        assert_eq!(only_error(json!({"name": "ab", "secret": "", "nick": ""}))["type"], "string_too_short");
    }

    #[test]
    fn a_rule_of_the_model_is_a_value_error() {
        let object = json!({});
        let mut fields = Fields::new(object.as_object().unwrap());
        fields.reject("id", "\"all\" is reserved", "all");
        assert_eq!(fields.errors[0]["msg"], "Value error, \"all\" is reserved");
        assert_eq!(fields.errors[0]["type"], "value_error");
    }

    #[test]
    fn a_body_that_is_no_object_is_described() {
        let kinds = |bytes: &[u8], is_json: bool| -> Vec<(String, Value)> {
            read_object(bytes, is_json)
                .unwrap_err()
                .iter()
                .map(|e| (e["type"].as_str().unwrap().to_owned(), e["loc"].clone()))
                .collect()
        };
        assert_eq!(kinds(b"", true), [("missing".to_owned(), json!(["body"]))]);
        assert_eq!(kinds(b"[1]", true), [("model_attributes_type".to_owned(), json!(["body"]))]);
        assert_eq!(kinds(b"{}", false), [("model_attributes_type".to_owned(), json!(["body"]))]); // not declared as JSON
        // the position of the error is where the parser noticed it: on the second line for a second-line mistake
        let position = |bytes: &[u8]| read_object(bytes, true).unwrap_err()[0]["loc"][1].as_u64().unwrap();
        assert_eq!(kinds(b"not json", true)[0].0, "json_invalid");
        assert!(position(b"not json") <= 1);
        assert!((9..=12).contains(&position(b"{\n  \"a\": x}")));
        assert_eq!(read_object(b"{\"a\": 1}", true).unwrap()["a"], json!(1));
    }

    #[test]
    fn query_booleans_follow_pydantic() {
        for text in ["1", "true", "TRUE", "t", "yes", "Y", "on"] {
            assert!(query_bool("purge", text).unwrap(), "{text}");
        }
        for text in ["0", "false", "f", "no", "N", "off"] {
            assert!(!query_bool("purge", text).unwrap(), "{text}");
        }
        for text in ["", "maybe", "2"] {
            assert_eq!(
                query_bool("purge", text).unwrap_err().status(),
                axum::http::StatusCode::UNPROCESSABLE_ENTITY,
                "{text}"
            );
        }
    }
}
