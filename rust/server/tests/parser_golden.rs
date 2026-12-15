//! The log parser reads awkward files the way the app always has: line ends, invalid UTF-8, odd white space,
//! multi-line messages, a byte order mark, gzip. `golden/parser.json` holds the expected rows, unparsed lines and
//! batches (of 3) for each file below. They were recorded with the first implementation, whose imports fill the
//! databases users upgrade in place, and must not change by accident. All data is synthetic.

#![allow(clippy::unwrap_used, clippy::expect_used)] // a test file: a failed unwrap is a failed test

use cpi_log_lens_server::parsing::iter_log_batches;
use flate2::Compression;
use flate2::write::GzEncoder;
use serde_json::{Value, json};
use std::io::Write;

const BATCH_SIZE: usize = 3;

/// One trace line; the fields not set are the defaults below.
struct Line<'a> {
    ts: &'a str,
    level: &'a str,
    thread: &'a str,
    message: &'a str,
    node: &'a str,
}

impl Default for Line<'_> {
    fn default() -> Self {
        Self {
            ts: "2026-01-15 08:00:00",
            level: "INFO",
            thread: "Camel (Demo_Flow) thread 1 - x",
            message: "hello",
            node: "1",
        }
    }
}

impl Line<'_> {
    fn bytes(&self) -> Vec<u8> {
        let Line { ts, level, thread, message, node } = self;
        format!(
            "{ts}#+0000#{level}#com.example.Logger#anonymous#{thread}#cat#na#na#na#na#{message}#-#192.0.2.10#{node}"
        )
        .into_bytes()
    }
}

fn gzip(data: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

fn cat(parts: &[&[u8]]) -> Vec<u8> {
    parts.concat()
}

fn message(message: &str) -> Vec<u8> {
    Line { message, ..Line::default() }.bytes()
}

fn cases() -> Vec<(&'static str, Vec<u8>)> {
    let plain_lines: Vec<Vec<u8>> = (0..10)
        .map(|i| {
            let (ts, message) = (format!("2026-01-15 08:{i:02}:00"), format!("msg {i}"));
            Line { ts: &ts, message: &message, ..Line::default() }.bytes()
        })
        .collect();
    let plain = cat(&[&plain_lines.join(&b"\n"[..]), b"\n"]);
    let threads = [
        "Camel (Demo_Flow) thread 35 - timer://Demo_Flow",
        "scheduler-Demo_Poll_Worker-1",
        "1737238118820-Demo_Order_to_S4_Worker-3",
        "123-Demo_Plain",
        "http-nio-8080-exec-5",
        "  padded  ",
        "",
        "Camel ()",
        "scheduler-",
        "42-",
    ];
    let thread_lines: Vec<Vec<u8>> = threads.iter().map(|t| Line { thread: t, ..Line::default() }.bytes()).collect();
    // "caf" and a Latin-1 é (not UTF-8), then a line that is not UTF-8 at all
    let latin1_cafe: Vec<u8> = message("caf\u{1}").into_iter().map(|b| if b == 1 { 0xe9 } else { b }).collect();
    let odd_white_space =
        Line { level: "\u{1c}INFO\u{1f}", message: "\u{a0}msg\u{2003}", node: "\u{85}2", ..Line::default() };
    vec![
        ("plain", plain.clone()),
        ("no-final-newline", plain[..plain.len() - 1].to_vec()),
        ("crlf", cat(&[&plain_lines.join(&b"\r\n"[..]), b"\r\n"])),
        ("lone-cr", cat(&[&plain_lines.join(&b"\r"[..]), b"\r"])),
        ("mixed-line-ends", cat(&[&message("a"), b"\r\n", &message("b"), b"\r", &message("c"), b"\n"])),
        ("garbage-first", cat(&[b"garbage\n\n", &plain])),
        ("only-garbage", b"one\ntwo\n".to_vec()),
        ("continuations", cat(&[&message("boom"), b"\nat A.b(A.java:1)\n\n\tat C\n", &message("next"), b"\n"])),
        ("threads", cat(&[&thread_lines.join(&b"\n"[..]), b"\n"])),
        ("white-space", cat(&[&odd_white_space.bytes(), b"\n"])),
        ("invalid-utf8", cat(&[&latin1_cafe, b"\n\xff\xfe broken\n"])),
        ("unicode", cat(&[&message("Grüße 日本語 \u{1f600}"), b"\n"])),
        ("empty-fields", b"2026-01-15 08:00:00#+0000####anon####na#na#na#na##-##\n".to_vec()),
        ("hash-in-message", cat(&[&message("a#b#c"), b"\n"])),
        ("bom", cat(&[b"\xef\xbb\xbf", &plain])),
        ("gzip", gzip(&plain)),
        ("gzip-two-members", cat(&[&gzip(&plain[..200]), &gzip(&plain[200..])])),
        ("empty", Vec::new()),
    ]
}

#[test]
fn awkward_files_are_read_as_recorded() {
    let golden: Value = serde_json::from_str(include_str!("golden/parser.json")).unwrap();
    let golden = golden.as_object().unwrap();
    let cases = cases();
    let mut names: Vec<&str> = cases.iter().map(|(name, _)| *name).collect();
    names.sort_unstable();
    let mut recorded: Vec<&str> = golden.keys().map(String::as_str).collect();
    recorded.sort_unstable();
    assert_eq!(names, recorded, "every case has a recorded answer and every answer a case");
    let dir = tempfile::tempdir().unwrap();
    for (name, data) in cases {
        let path = dir.path().join(format!("{name}.log"));
        std::fs::write(&path, data).unwrap();
        let batches: Vec<Value> = iter_log_batches(&path, BATCH_SIZE)
            .unwrap()
            .map(|batch| {
                let batch = batch.unwrap();
                json!({
                    "rows": batch.rows.iter().map(|r| json!([
                        r.timestamp, r.level, r.logger, r.iflow, r.message, r.ip, r.node, r.raw_line
                    ])).collect::<Vec<_>>(),
                    "unparsed": batch.unparsed.iter().map(|u| json!([u.line_no, u.text])).collect::<Vec<_>>(),
                })
            })
            .collect();
        assert_eq!(json!({ "batches": batches }), golden[name], "{name}");
    }
}
