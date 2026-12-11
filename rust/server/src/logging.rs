//! Logging: one stdout stream, as text or JSON lines (`LOG_LEVEL`, `LOG_FORMAT`), in the shape of the Python
//! backend (`backend/app/logging_config.py`).
//!
//! Text: `2026-12-11 06:39:05,186 INFO    cpi: GET /api/x 200 3ms`
//! JSON: `{"ts":"2026-12-11T06:39:05.186+00:00","level":"info","logger":"cpi","msg":"…","method":"GET",…}`;
//! the extra fields of an event are added to the object. Times are UTC (the Python app logs local time).
//! The `logger` is the tracing target.

use crate::config::{LogFormat, LogLevel};
use std::collections::BTreeMap;
use std::fmt::{self, Write as _};
use time::OffsetDateTime;
use time::macros::format_description;
use tracing::field::{Field, Visit};
use tracing::level_filters::LevelFilter;
use tracing::{Event, Level, Subscriber};
use tracing_subscriber::fmt::format::Writer;
use tracing_subscriber::fmt::{FmtContext, FormatEvent, FormatFields, MakeWriter};
use tracing_subscriber::registry::LookupSpan;

/// Installs the global subscriber writing to stdout. A second call (tests) leaves the first one in place.
pub fn init(level: LogLevel, format: LogFormat) {
    let subscriber = subscriber(level, format, std::io::stdout);
    let _ = tracing::subscriber::set_global_default(subscriber);
}

/// A subscriber writing to `writer`; `init` uses stdout, tests a buffer.
pub fn subscriber<W>(level: LogLevel, format: LogFormat, writer: W) -> impl Subscriber + Send + Sync
where
    W: for<'a> MakeWriter<'a> + Send + Sync + 'static,
{
    tracing_subscriber::fmt()
        .with_max_level(filter(level))
        .event_format(Formatter { format })
        .with_writer(writer)
        .finish()
}

fn filter(level: LogLevel) -> LevelFilter {
    match level {
        LogLevel::Debug => LevelFilter::DEBUG,
        LogLevel::Info => LevelFilter::INFO,
        LogLevel::Warning => LevelFilter::WARN,
        LogLevel::Error => LevelFilter::ERROR,
        LogLevel::Critical => LevelFilter::OFF, // nothing in the app is critical
    }
}

struct Formatter {
    format: LogFormat,
}

/// The message and the other fields of an event.
#[derive(Default)]
struct Fields {
    message: String,
    extra: BTreeMap<&'static str, serde_json::Value>,
}

impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.message, "{value:?}");
        } else {
            self.extra.insert(field.name(), serde_json::Value::String(format!("{value:?}")));
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message.push_str(value);
        } else {
            self.extra.insert(field.name(), value.into());
        }
    }

    fn record_u64(&mut self, field: &Field, value: u64) {
        self.extra.insert(field.name(), value.into());
    }

    fn record_i64(&mut self, field: &Field, value: i64) {
        self.extra.insert(field.name(), value.into());
    }

    fn record_f64(&mut self, field: &Field, value: f64) {
        self.extra
            .insert(field.name(), serde_json::Number::from_f64(value).map_or(serde_json::Value::Null, Into::into));
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        self.extra.insert(field.name(), value.into());
    }
}

/// Python's level names: WARNING, not WARN; TRACE counts as DEBUG.
fn level_name(level: Level) -> &'static str {
    match level {
        Level::ERROR => "ERROR",
        Level::WARN => "WARNING",
        Level::INFO => "INFO",
        Level::DEBUG | Level::TRACE => "DEBUG",
    }
}

impl<S, N> FormatEvent<S, N> for Formatter
where
    S: Subscriber + for<'a> LookupSpan<'a>,
    N: for<'a> FormatFields<'a> + 'static,
{
    fn format_event(&self, _ctx: &FmtContext<'_, S, N>, mut writer: Writer<'_>, event: &Event<'_>) -> fmt::Result {
        let mut fields = Fields::default();
        event.record(&mut fields);
        let meta = event.metadata();
        let now = OffsetDateTime::now_utc();
        match self.format {
            LogFormat::Text => {
                let ts = now
                    .format(format_description!("[year]-[month]-[day] [hour]:[minute]:[second],[subsecond digits:3]"))
                    .map_err(|_| fmt::Error)?;
                writeln!(writer, "{ts} {:<7} {}: {}", level_name(*meta.level()), meta.target(), fields.message)
            }
            LogFormat::Json => {
                let ts = now
                    .format(format_description!(
                        "[year]-[month]-[day]T[hour]:[minute]:[second].[subsecond digits:3]+00:00"
                    ))
                    .map_err(|_| fmt::Error)?;
                let mut object = serde_json::Map::new();
                object.insert("ts".into(), ts.into());
                object.insert("level".into(), level_name(*meta.level()).to_ascii_lowercase().into());
                object.insert("logger".into(), meta.target().into());
                object.insert("msg".into(), fields.message.into());
                for (name, value) in fields.extra {
                    object.insert(name.to_owned(), value);
                }
                writeln!(writer, "{}", serde_json::Value::Object(object))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Default)]
    struct Buffer(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for Buffer {
        fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(data);
            Ok(data.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> MakeWriter<'a> for Buffer {
        type Writer = Buffer;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    fn logged(level: LogLevel, format: LogFormat, emit: impl FnOnce()) -> String {
        let buffer = Buffer::default();
        tracing::subscriber::with_default(subscriber(level, format, buffer.clone()), emit);
        let bytes = buffer.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap()
    }

    #[test]
    fn text_lines_look_like_the_python_ones() {
        let out = logged(LogLevel::Info, LogFormat::Text, || tracing::info!(target: "cpi", "GET /x 200 3ms"));
        let re_ts = out.split(' ').take(2).collect::<Vec<_>>().join(" ");
        assert_eq!(re_ts.len(), "2026-12-11 06:39:05,186".len(), "{out}");
        assert!(out.contains(" INFO    cpi: GET /x 200 3ms\n"), "{out}");
        let warn = logged(LogLevel::Info, LogFormat::Text, || tracing::warn!(target: "cpi", "slow"));
        assert!(warn.contains(" WARNING cpi: slow\n"), "{warn}");
    }

    #[test]
    fn json_lines_have_the_standard_keys_and_the_extra_fields() {
        let out = logged(LogLevel::Info, LogFormat::Json, || {
            tracing::warn!(target: "cpi", method = "GET", path = "/x", status = 404_u64, dur_ms = 1.5_f64, ok = false, delta = -3_i64, "GET /x 404");
        });
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(v["level"], "warning");
        assert_eq!(v["logger"], "cpi");
        assert_eq!(v["msg"], "GET /x 404");
        assert_eq!((v["method"].as_str(), v["path"].as_str()), (Some("GET"), Some("/x")));
        assert_eq!((v["status"].as_u64(), v["dur_ms"].as_f64()), (Some(404), Some(1.5)));
        assert_eq!((v["ok"].as_bool(), v["delta"].as_i64()), (Some(false), Some(-3)));
        let ts = v["ts"].as_str().unwrap();
        assert!(ts.ends_with("+00:00") && ts.len() == "2026-12-11T06:39:05.186+00:00".len(), "{ts}");
    }

    #[test]
    fn debug_formatted_values_and_non_finite_numbers_are_kept_as_text_or_null() {
        let out = logged(LogLevel::Debug, LogFormat::Json, || {
            tracing::debug!(target: "cpi", items = ?vec![1, 2], lag = f64::NAN, "details");
        });
        let v: serde_json::Value = serde_json::from_str(out.trim()).unwrap();
        assert_eq!(v["level"], "debug");
        assert_eq!(v["items"], "[1, 2]");
        assert!(v["lag"].is_null());
    }

    #[test]
    fn the_level_filters() {
        let emit = || {
            tracing::debug!("d");
            tracing::info!("i");
            tracing::warn!("w");
            tracing::error!("e");
            tracing::trace!("t");
        };
        assert_eq!(logged(LogLevel::Debug, LogFormat::Text, emit).lines().count(), 4); // trace is below debug
        assert_eq!(logged(LogLevel::Info, LogFormat::Text, emit).lines().count(), 3);
        assert_eq!(logged(LogLevel::Warning, LogFormat::Text, emit).lines().count(), 2);
        assert_eq!(logged(LogLevel::Error, LogFormat::Text, emit).lines().count(), 1);
        assert_eq!(logged(LogLevel::Critical, LogFormat::Text, emit).lines().count(), 0);
    }

    #[test]
    fn init_can_be_called_twice() {
        init(LogLevel::Error, LogFormat::Text);
        init(LogLevel::Error, LogFormat::Json);
    }
}
