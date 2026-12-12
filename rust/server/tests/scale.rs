//! Behaviour with a lot of data: memory while importing and the speed of the common queries. The Rust counterpart of
//! `backend/tests/test_scale.py`, with the same data and the same thresholds.
//!
//! Ignored by default (about 150 MB of data), CI runs it in the release build:
//!
//! ```text
//! cargo test --locked --release -p cpi-log-lens-server --test scale -- --ignored --nocapture
//! ```
//!
//! DuckDB gets a small memory limit, so importing a 150 MB file must not raise the process's peak memory by anything
//! like the file size: that catches a change that reads a file whole. The time limits are 20 to 100 times what a
//! healthy build needs, so a slow CI machine does not trip them but a query that starts scanning everything does.
//! `SCALE_ROWS` changes the data size (default 1000000). The peak memory is read from `VmHWM` in
//! `/proc/self/status`; where that does not exist (macOS, Windows) the memory check is skipped and says so.

#![allow(clippy::unwrap_used, clippy::expect_used)] // a test file: a failed unwrap is a failed test

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use cpi_log_lens_server::config::Settings;
use cpi_log_lens_server::services::importer::{LogFile, import_log_file};
use cpi_log_lens_server::{AppState, router};
use http_body_util::BodyExt;
use serde_json::Value;
use std::collections::HashMap;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::time::{Duration, Instant};
use time::{Date, Month, PrimitiveDateTime, Time};
use tower::ServiceExt;

const IFLOWS: i64 = 50;
const NEEDLE_EVERY: i64 = 5000;
/// Peak memory growth while importing, in MB (the limit of the Python test).
const MAX_GROWTH_MB: f64 = 450.0;

/// A trace file of `rows` synthetic entries: 5 % errors, 50 IFlows, a rare word every 5000 rows, one row per second
/// from 2026-01-15 (1000000 rows span about 11.5 days).
fn write_large_log(path: &Path, rows: i64) {
    let start = PrimitiveDateTime::new(Date::from_calendar_date(2026, Month::January, 15).unwrap(), Time::MIDNIGHT);
    let mut out = BufWriter::new(std::fs::File::create(path).unwrap());
    for i in 0..rows {
        let at = start + time::Duration::seconds(i);
        let level = if i % 20 == 0 { "ERROR" } else { "INFO" };
        let needle = if i % NEEDLE_EVERY == 0 { " needle" } else { "" };
        writeln!(
            out,
            "{:04}-{:02}-{:02} {:02}:{:02}:{:02}#+0000#{level}#com.example.Logger#anonymous#1-Scale_Flow_{}_Worker-1\
             #com.example.category#na#na#na#na#processing step {i}{needle}#-#192.0.2.10#1",
            at.year(),
            u8::from(at.month()),
            at.day(),
            at.hour(),
            at.minute(),
            at.second(),
            i % IFLOWS
        )
        .unwrap();
    }
    out.flush().unwrap();
}

/// The peak resident memory in MB from the text of `/proc/self/status` (`VmHWM:\t  123456 kB`).
fn parse_peak_mb(status: &str) -> Option<f64> {
    let line = status.lines().find_map(|line| line.strip_prefix("VmHWM:"))?;
    let kib: f64 = line.trim().strip_suffix("kB")?.trim().parse().ok()?;
    Some(kib / 1024.0)
}

/// The highest resident memory of this process so far in MB, or `None` where it cannot be read.
fn peak_rss_mb() -> Option<f64> {
    parse_peak_mb(&std::fs::read_to_string("/proc/self/status").ok()?)
}

#[test]
fn the_peak_memory_is_read_from_the_status_file() {
    let status = "Name:\tscale\nVmPeak:\t 9999999 kB\nVmHWM:\t  204800 kB\nVmRSS:\t   10240 kB\n";
    assert_eq!(parse_peak_mb(status), Some(200.0));
    assert_eq!(parse_peak_mb("Name:\tscale\n"), None);
    assert_eq!(parse_peak_mb("VmHWM:\t lots kB\n"), None);
}

/// One GET that must answer 200 within `budget`; returns the JSON body.
async fn timed(app: &Router, path: &str, query: &str, budget: Duration) -> Value {
    let uri = format!("{path}?{query}");
    let started = Instant::now();
    let request = Request::builder().uri(&uri).header(header::HOST, "localhost").body(Body::empty()).unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let elapsed = started.elapsed();
    println!("  {uri}: {} ms", elapsed.as_millis());
    assert_eq!(status, StatusCode::OK, "{uri}: {}", String::from_utf8_lossy(&bytes));
    assert!(elapsed < budget, "{uri} took {:.1} s (budget {} s)", elapsed.as_secs_f64(), budget.as_secs());
    serde_json::from_slice(&bytes).unwrap()
}

fn items(answer: &Value) -> &Vec<Value> {
    let items = answer["items"].as_array().unwrap();
    assert!(!items.is_empty(), "the page has entries: {answer}");
    items
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "scale test: about 150 MB of data, CI runs it in the release build with --ignored"]
async fn import_memory_is_bounded_and_queries_stay_fast() {
    let rows: i64 = std::env::var("SCALE_ROWS").ok().map_or(1_000_000, |v| v.parse().unwrap());
    let work = tempfile::tempdir().unwrap();
    let source = work.path().join("large.log");
    write_large_log(&source, rows);
    let size = i64::try_from(std::fs::metadata(&source).unwrap().len()).unwrap();
    #[allow(clippy::cast_precision_loss)]
    let size_mb = size as f64 / (1024.0 * 1024.0);

    // A DuckDB that may use only a little memory, as in a small container.
    let env = HashMap::from([
        ("DB_PATH", work.path().join("data/scale.duckdb").display().to_string()),
        ("LOGS_DIR", work.path().join("logs").display().to_string()),
        ("TENANTS_CONFIG", work.path().join("none.jsonc").display().to_string()),
        ("DUCKDB_MEMORY_LIMIT", "256MB".to_owned()),
        ("DUCKDB_CHECKPOINT_THRESHOLD", "64MB".to_owned()),
    ]);
    let settings = Settings::from_lookup(|name| env.get(name).cloned()).unwrap();
    let state = AppState::start(settings).await.unwrap();
    let app = router(state.clone());

    let rss_before = peak_rss_mb();
    let started = Instant::now();
    let file = LogFile {
        tenant: "scale".to_owned(),
        log_type: "trace".to_owned(),
        filename: "large.log".to_owned(),
        path: source.clone(),
    };
    let inserted = import_log_file(&state.db, &state.stats, file, 0, size).await.unwrap();
    let import_seconds = started.elapsed().as_secs_f64();
    println!("\n  import: {rows} rows, {size_mb:.0} MB file, {import_seconds:.1} s");
    assert_eq!(inserted, rows);
    assert!(import_seconds < 60.0, "importing took {import_seconds:.1} s (budget 60 s)");
    match (rss_before, peak_rss_mb()) {
        (Some(before), Some(after)) => {
            let growth = after - before;
            println!("  peak memory {after:.0} MB, +{growth:.0} MB while importing");
            // The file is read in batches: memory must not grow with the file size.
            assert!(growth < MAX_GROWTH_MB, "importing a {size_mb:.0} MB file raised peak memory by {growth:.0} MB");
        }
        _ if cfg!(target_os = "linux") => panic!("the peak memory cannot be read from /proc/self/status"),
        _ => println!("  peak memory: not measured here (no /proc/self/status)"),
    }

    let (one_s, two_s) = (Duration::from_secs(1), Duration::from_secs(2));
    let span = "date_from=2026-01-15&date_to=2026-02-15";
    let first = timed(&app, "/api/logs", &format!("tenant=scale&{span}"), one_s).await;
    items(&first);

    let errors = timed(&app, "/api/logs", &format!("level=ERROR&{span}"), one_s).await;
    assert!(items(&errors).iter().all(|item| item["level"] == "ERROR"));

    let one_flow = timed(&app, "/api/logs", &format!("iflow=Scale_Flow_7&{span}"), one_s).await;
    assert!(items(&one_flow).iter().all(|item| item["iflow"] == "Scale_Flow_7"));

    let needle = timed(&app, "/api/logs", &format!("grep=needle&{span}"), two_s).await;
    assert!(items(&needle).iter().all(|item| item["message"].as_str().unwrap().contains("needle")));

    // Walk five pages with the cursors: each page costs about the same, none scans from the start.
    let mut page = first;
    for _ in 0..5 {
        let cursor = page["older_cursor"].as_str().expect("there are more pages").to_owned();
        page = timed(&app, "/api/logs", &format!("tenant=scale&cursor={cursor}&{span}"), one_s).await;
        items(&page);
    }

    let stats = timed(&app, "/api/stats", "", two_s).await;
    assert_eq!(stats["total"], rows);
    state.db.close(Duration::from_secs(30)).await;
}
