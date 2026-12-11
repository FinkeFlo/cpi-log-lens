//! The Rust parser reads log files like the Python one (the reference): same rows, same unparsed lines, same batches,
//! for line ends, invalid UTF-8, odd white space, multi-line messages and gzip. `scripts/parser-differential.py`
//! writes the files and the Python answers; this test parses the files again. It only runs when
//! `CPI_PARSER_DIFF_DIR` is set (CI does, see rust.yml):
//!
//! ```text
//! (cd backend && PYTHONPATH=. uv run python ../scripts/parser-differential.py make "$DIR")
//! CPI_PARSER_DIFF_DIR="$DIR" cargo test -p cpi-log-lens-server --test python_parser
//! ```

#![allow(clippy::unwrap_used, clippy::expect_used)] // a test file: a failed unwrap is a failed test

use cpi_log_lens_server::parsing::iter_log_batches;
use serde_json::{Value, json};
use std::path::PathBuf;

const BATCH_SIZE: usize = 3;

#[test]
fn the_rust_parser_reads_like_the_python_parser() {
    let Some(dir) = std::env::var_os("CPI_PARSER_DIFF_DIR").map(PathBuf::from) else {
        eprintln!("CPI_PARSER_DIFF_DIR is not set: skipped");
        return;
    };
    let answers: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("answers.json")).unwrap()).unwrap();
    let answers = answers.as_object().unwrap();
    assert!(answers.len() >= 15, "only {} files", answers.len());
    for (name, expected) in answers {
        let batches: Vec<Value> = iter_log_batches(&dir.join(format!("{name}.log")), BATCH_SIZE)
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
        assert_eq!(json!({ "batches": batches }), *expected, "{name}");
    }
}
