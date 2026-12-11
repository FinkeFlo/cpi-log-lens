//! Spike: parse CPI trace lines like the Python importer, import them with the Arrow appender.
use duckdb::arrow::array::{ArrayRef, StringArray, TimestampMicrosecondArray};
use duckdb::arrow::datatypes::{DataType, Field, Schema, TimeUnit};
use duckdb::arrow::record_batch::RecordBatch;
use duckdb::{Config, Connection};
use regex::Regex;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::sync::Arc;

pub const BATCH: usize = 20_000;

pub fn config(memory: &str, checkpoint: &str) -> duckdb::Result<Config> {
    Config::default()
        .with("memory_limit", memory)?
        .with("threads", "4")?
        .with("checkpoint_threshold", checkpoint)?
        .with("storage_compatibility_version", "v1.5.0")
}

#[cfg(unix)]
pub fn peak_rss_mb() -> f64 {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) };
    let raw = ru.ru_maxrss as f64;
    if cfg!(target_os = "macos") { raw / 1_048_576.0 } else { raw / 1024.0 }
}

#[cfg(not(unix))]
pub fn peak_rss_mb() -> f64 {
    0.0 // not measured on Windows in the spike
}

pub struct Row {
    pub ts: i64, // micros since epoch (UTC, naive)
    pub level: String,
    pub logger: String,
    pub iflow: String,
    pub message: String,
    pub ip: String,
    pub node: String,
    pub raw: String,
}

pub struct Parser {
    line_re: Regex,
    iflow_re: Regex,
}

impl Parser {
    pub fn new() -> Self {
        Parser {
            line_re: Regex::new(
                r"^(\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2})#[^#]*#([^#]*)#([^#]*)#[^#]*#([^#]*)#[^#]*#[^#]*#[^#]*#[^#]*#[^#]*#(.*?)#-#([^#]*)#([^\n]*)$",
            )
            .unwrap(),
            iflow_re: Regex::new(r"Camel \(([^)]+)\)|(?:scheduler-|\d+-)(.+?)(?:_Worker.*)?$").unwrap(),
        }
    }

    fn iflow(&self, thread: &str) -> String {
        let thread = thread.trim();
        match self.iflow_re.captures(thread) {
            Some(c) if c.get(0).map(|m| m.start()) == Some(0) => c
                .get(1)
                .or(c.get(2))
                .map(|m| m.as_str().trim().to_string())
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| thread.to_string()),
            _ => thread.to_string(),
        }
    }

    /// Parses a file in batches; `sink` gets each batch. Continuation lines join the previous row.
    pub fn parse_file(&self, path: &Path, mut sink: impl FnMut(Vec<Row>) -> duckdb::Result<()>) -> duckdb::Result<usize> {
        let file = std::fs::File::open(path).unwrap();
        let mut reader = BufReader::new(file);
        let (mut batch, mut current, mut total) = (Vec::with_capacity(BATCH), None::<Row>, 0usize);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            if reader.read_until(b'\n', &mut buf).unwrap() == 0 {
                break;
            }
            let text = String::from_utf8_lossy(&buf);
            let raw = text.trim_end_matches('\n');
            match self.line_re.captures(raw) {
                None => {
                    if let Some(cur) = current.as_mut() {
                        cur.message.push('\n');
                        cur.message.push_str(raw);
                        cur.raw.push('\n');
                        cur.raw.push_str(raw);
                    }
                }
                Some(c) => {
                    if let Some(done) = current.take() {
                        batch.push(done);
                        total += 1;
                        if batch.len() >= BATCH {
                            sink(std::mem::replace(&mut batch, Vec::with_capacity(BATCH)))?;
                        }
                    }
                    current = Some(Row {
                        ts: micros(&c[1]),
                        level: c[2].trim().into(),
                        logger: c[3].trim().into(),
                        iflow: self.iflow(&c[4]),
                        message: c[5].trim().into(),
                        ip: c[6].trim().into(),
                        node: c[7].trim().into(),
                        raw: raw.into(),
                    });
                }
            }
        }
        if let Some(done) = current.take() {
            batch.push(done);
            total += 1;
        }
        if !batch.is_empty() {
            sink(batch)?;
        }
        Ok(total)
    }
}

fn micros(s: &str) -> i64 {
    // "YYYY-MM-DD HH:MM:SS" -> micros since the epoch (civil-from-days, no time zone)
    let n = |a: usize, b: usize| s[a..b].parse::<i64>().unwrap();
    let (y, m, d) = (n(0, 4), n(5, 7), n(8, 10));
    let (y2, m2) = if m <= 2 { (y - 1, m + 9) } else { (y, m - 3) };
    let era = y2.div_euclid(400);
    let yoe = y2 - era * 400;
    let doy = (153 * m2 + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    (days * 86_400 + n(11, 13) * 3600 + n(14, 16) * 60 + n(17, 19)) * 1_000_000
}

pub fn batch_to_arrow(tenant: &str, log_type: &str, filename: &str, rows: &[Row]) -> RecordBatch {
    let strs = |f: &dyn Fn(&Row) -> &str| -> ArrayRef { Arc::new(StringArray::from_iter_values(rows.iter().map(f))) };
    let constant = |v: &str| -> ArrayRef { Arc::new(StringArray::from_iter_values(std::iter::repeat_n(v, rows.len()))) };
    let fields = vec![
        Field::new("tenant", DataType::Utf8, false),
        Field::new("log_type", DataType::Utf8, false),
        Field::new("filename", DataType::Utf8, false),
        Field::new("timestamp", DataType::Timestamp(TimeUnit::Microsecond, None), false),
        Field::new("level", DataType::Utf8, true),
        Field::new("logger", DataType::Utf8, true),
        Field::new("iflow", DataType::Utf8, true),
        Field::new("message", DataType::Utf8, true),
        Field::new("ip", DataType::Utf8, true),
        Field::new("node", DataType::Utf8, true),
        Field::new("raw_line", DataType::Utf8, true),
    ];
    let cols: Vec<ArrayRef> = vec![
        constant(tenant),
        constant(log_type),
        constant(filename),
        Arc::new(TimestampMicrosecondArray::from_iter_values(rows.iter().map(|r| r.ts))),
        strs(&|r| &r.level),
        strs(&|r| &r.logger),
        strs(&|r| &r.iflow),
        strs(&|r| &r.message),
        strs(&|r| &r.ip),
        strs(&|r| &r.node),
        strs(&|r| &r.raw),
    ];
    RecordBatch::try_new(Arc::new(Schema::new(fields)), cols).unwrap()
}

pub const APPEND_COLUMNS: [&str; 11] =
    ["tenant", "log_type", "filename", "timestamp", "level", "logger", "iflow", "message", "ip", "node", "raw_line"];

/// Import `path` into `logs` in batches; each batch commits together with the file offset.
pub fn import_file(conn: &Connection, parser: &Parser, tenant: &str, log_type: &str, path: &Path) -> duckdb::Result<usize> {
    let filename = path.file_name().unwrap().to_string_lossy().to_string();
    let mut total = 0usize;
    let inserted = parser.parse_file(path, |rows| {
        conn.execute_batch("BEGIN")?;
        let r = (|| {
            let batch = batch_to_arrow(tenant, log_type, &filename, &rows);
            let mut app = conn.appender_with_columns("logs", &APPEND_COLUMNS)?;
            app.append_record_batch(batch)?;
            app.flush()?;
            total += rows.len();
            conn.execute(
                "INSERT INTO file_imports (tenant, log_type, filename, lines, size) VALUES (?, ?, ?, ?, 0) \
                 ON CONFLICT (tenant, log_type, filename) DO UPDATE SET lines = excluded.lines",
                duckdb::params![tenant, log_type, filename, total as i64],
            )?;
            Ok(())
        })();
        match r {
            Ok(()) => conn.execute_batch("COMMIT"),
            Err(e) => {
                let _ = conn.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    })?;
    Ok(inserted)
}

pub mod server;
