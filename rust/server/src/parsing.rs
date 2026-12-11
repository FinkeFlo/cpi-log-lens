//! Parser for CPI trace and HTTP log files (`backend/app/parsing/cpi_log.py`).
//!
//! A line has 15 `#`-separated fields:
//! `Timestamp # Timezone # Level # Logger # User # Thread # Category # … # Message # - # IP # Node`

use flate2::read::MultiGzDecoder;
use regex::Regex;
use std::fmt;
use std::fs::File;
use std::io::{self, BufRead, BufReader};
use std::path::Path;
use std::sync::LazyLock;

/// One parsed log entry. The columns `tenant`, `log_type` and `filename` are the same for the whole file and are
/// added where the rows are stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row {
    pub timestamp: String,
    pub level: String,
    pub logger: String,
    pub iflow: String,
    pub message: String,
    pub ip: String,
    pub node: String,
    pub raw_line: String,
}

/// A line that matched no pattern and had no row before it to continue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnparsedLine {
    pub line_no: i64,
    pub text: String,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Batch {
    pub rows: Vec<Row>,
    pub unparsed: Vec<UnparsedLine>,
}

// Literals: a typo fails every test that parses a line.
#[allow(clippy::expect_used)]
static LINE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"^(\d{4}-\d{2}-\d{2} \d{2}:\d{2}:\d{2})#[^#]*#([^#]*)#([^#]*)#[^#]*#([^#]*)#[^#]*#[^#]*#[^#]*#[^#]*#[^#]*#(.*?)#-#([^#]*)#([^\n]*)$",
    )
    .expect("a valid pattern")
});
#[allow(clippy::expect_used)]
static IFLOW: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(?:Camel \(([^)]+)\)|(?:scheduler-|\d+-)(.+?)(?:_Worker.*)?$)").expect("a valid pattern")
});

/// What Python's `str.strip()` removes: Unicode white space plus the separators U+001C to U+001F.
fn strip(text: &str) -> &str {
    text.trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
}

/// The IFlow name from the thread field, e.g. `Camel (X) thread 3 - …`, `scheduler-X_Worker-1`, `123-X_Worker-2`.
pub fn extract_iflow(thread: &str) -> String {
    let thread = strip(thread);
    let found = IFLOW.captures(thread).and_then(|c| c.get(1).or_else(|| c.get(2)));
    strip(found.map_or(thread, |m| m.as_str())).to_owned()
}

/// Lines the way Python reads a text file (universal newlines): `\n`, `\r\n` and a lone `\r` end a line, bytes that
/// are not UTF-8 become U+FFFD.
struct Lines {
    reader: Box<dyn BufRead + Send>,
}

impl Lines {
    fn next_line(&mut self) -> io::Result<Option<String>> {
        let mut bytes = Vec::new();
        loop {
            let buffer = self.reader.fill_buf()?;
            if buffer.is_empty() {
                return Ok((!bytes.is_empty()).then(|| String::from_utf8_lossy(&bytes).into_owned()));
            }
            match buffer.iter().position(|b| matches!(b, b'\n' | b'\r')) {
                None => {
                    bytes.extend_from_slice(buffer);
                    let used = buffer.len();
                    self.reader.consume(used);
                }
                Some(at) => {
                    let carriage_return = buffer[at] == b'\r';
                    bytes.extend_from_slice(&buffer[..at]);
                    self.reader.consume(at + 1);
                    // "\r\n" is one line end.
                    if carriage_return && self.reader.fill_buf()?.first() == Some(&b'\n') {
                        self.reader.consume(1);
                    }
                    return Ok(Some(String::from_utf8_lossy(&bytes).into_owned()));
                }
            }
        }
    }
}

/// The rows of a log file, batch by batch (see [`iter_log_batches`]).
pub struct LogBatches {
    lines: Lines,
    batch_size: usize,
    line_no: i64,
    current: Option<Row>,
    batch: Vec<Row>,
    unparsed: Vec<UnparsedLine>,
    done: bool,
}

impl fmt::Debug for LogBatches {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LogBatches").field("line_no", &self.line_no).field("done", &self.done).finish_non_exhaustive()
    }
}

impl LogBatches {
    fn row(captures: &regex::Captures<'_>, raw: &str) -> Row {
        let field = |i: usize| captures.get(i).map_or("", |m| m.as_str());
        Row {
            timestamp: field(1).to_owned(),
            level: strip(field(2)).to_owned(),
            logger: strip(field(3)).to_owned(),
            iflow: extract_iflow(field(4)),
            message: strip(field(5)).to_owned(),
            ip: strip(field(6)).to_owned(),
            node: strip(field(7)).to_owned(),
            raw_line: raw.to_owned(),
        }
    }

    fn take(&mut self) -> Batch {
        Batch { rows: std::mem::take(&mut self.batch), unparsed: std::mem::take(&mut self.unparsed) }
    }
}

impl Iterator for LogBatches {
    type Item = io::Result<Batch>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }
        loop {
            let raw = match self.lines.next_line() {
                Ok(Some(raw)) => raw,
                Ok(None) => {
                    self.done = true;
                    self.batch.extend(self.current.take());
                    return (!self.batch.is_empty() || !self.unparsed.is_empty()).then(|| Ok(self.take()));
                }
                Err(error) => {
                    self.done = true;
                    return Some(Err(error));
                }
            };
            self.line_no += 1;
            let Some(captures) = LINE.captures(&raw) else {
                match &mut self.current {
                    // A continuation (e.g. a stack trace) belongs to the row before it.
                    Some(row) => {
                        for text in [&mut row.message, &mut row.raw_line] {
                            text.push('\n');
                            text.push_str(&raw);
                        }
                    }
                    None => self.unparsed.push(UnparsedLine { line_no: self.line_no, text: raw }),
                }
                continue;
            };
            // A row is only handed out once the next one starts, so continuations that span a batch boundary
            // stay attached to their row.
            let previous = self.current.replace(Self::row(&captures, &raw));
            if let Some(previous) = previous {
                self.batch.push(previous);
                if self.batch.len() >= self.batch_size {
                    return Some(Ok(self.take()));
                }
            }
        }
    }
}

/// Parses a CPI log file (plain or gzip, told apart by content) into rows, in batches of `batch_size`.
///
/// A line that does not match (e.g. the stack trace of a multi-line message) is appended to the message and the raw
/// line of the row before it; one with no row before it is kept as an unparsed line, so nothing is dropped. Memory
/// stays bounded by one batch however large the file is.
///
/// The offset of the incremental import counts *rows* after merging, not physical lines (see the importer).
pub fn iter_log_batches(path: &Path, batch_size: usize) -> io::Result<LogBatches> {
    let mut file = BufReader::with_capacity(1 << 16, File::open(path)?);
    let reader: Box<dyn BufRead + Send> = if file.fill_buf()?.starts_with(&[0x1f, 0x8b]) {
        Box::new(BufReader::with_capacity(1 << 16, MultiGzDecoder::new(file)))
    } else {
        Box::new(file)
    };
    Ok(LogBatches {
        lines: Lines { reader },
        batch_size,
        line_no: 0,
        current: None,
        batch: Vec::new(),
        unparsed: Vec::new(),
        done: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write;

    #[allow(clippy::too_many_arguments)]
    fn line(ts: &str, level: &str, logger: &str, thread: &str, message: &str, ip: &str, node: &str) -> String {
        format!(
            "{ts}#+0000#{level}#{logger}#anonymous#{thread}#com.example.category#na#na#na#na#{message}#-#{ip}#{node}"
        )
    }

    fn simple(ts: &str, message: &str) -> String {
        line(
            ts,
            "INFO",
            "com.example.Logger",
            "Camel (Demo_Flow) thread 1 - timer://Demo_Flow",
            message,
            "192.0.2.10",
            "1",
        )
    }

    /// `n` parsable lines, one minute apart, with the messages `msg 0` …
    fn numbered(n: usize) -> Vec<String> {
        (0..n).map(|i| simple(&format!("2026-01-15 08:{:02}:00", i % 60), &format!("msg {i}"))).collect()
    }

    fn write(dir: &Path, name: &str, lines: &[String], gz: bool) -> std::path::PathBuf {
        let data = format!("{}\n", lines.join("\n")).into_bytes();
        let path = dir.join(name);
        std::fs::write(&path, if gz { gzip(&data) } else { data }).unwrap();
        path
    }

    fn gzip(data: &[u8]) -> Vec<u8> {
        let mut encoder = GzEncoder::new(Vec::new(), Compression::default());
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    fn parse(path: &Path, batch_size: usize) -> (Vec<Batch>, Vec<Row>, Vec<UnparsedLine>) {
        let batches: Vec<Batch> = iter_log_batches(path, batch_size).unwrap().map(Result::unwrap).collect();
        let rows = batches.iter().flat_map(|b| b.rows.clone()).collect();
        let unparsed = batches.iter().flat_map(|b| b.unparsed.clone()).collect();
        (batches, rows, unparsed)
    }

    fn messages(rows: &[Row]) -> Vec<&str> {
        rows.iter().map(|r| r.message.as_str()).collect()
    }

    #[test]
    fn a_valid_line_yields_all_fields_trimmed() {
        let raw = line(
            "2026-01-15 08:00:20",
            " WARN ",
            " com.example.Worker ",
            "1746228855278-Demo_Order_to_S4_Worker-1",
            " order 42 failed ",
            " 198.51.100.25 ",
            " 6",
        );
        let dir = tempfile::tempdir().unwrap();
        let (_, rows, unparsed) = parse(&write(dir.path(), "a.log", std::slice::from_ref(&raw), false), 20000);
        assert!(unparsed.is_empty());
        assert_eq!(
            rows,
            [Row {
                timestamp: "2026-01-15 08:00:20".into(),
                level: "WARN".into(),
                logger: "com.example.Worker".into(),
                iflow: "Demo_Order_to_S4".into(),
                message: "order 42 failed".into(),
                ip: "198.51.100.25".into(),
                node: "6".into(),
                raw_line: raw,
            }]
        );
    }

    #[test]
    fn the_iflow_is_extracted_from_the_thread_name() {
        for (thread, iflow) in [
            ("Camel (Demo_Flow) thread 35 - timer://Demo_Flow", "Demo_Flow"),
            ("scheduler-Demo_Poll_Worker-1", "Demo_Poll"),
            ("1737238118820-Demo_Order_to_S4_Worker-3", "Demo_Order_to_S4"),
            ("123-Demo_Plain", "Demo_Plain"),
            ("http-nio-8080-exec-5", "http-nio-8080-exec-5"),
            ("  padded  ", "padded"),
            ("", ""),
        ] {
            assert_eq!(extract_iflow(thread), iflow, "thread {thread:?}");
        }
    }

    #[test]
    fn continuation_lines_are_appended_to_the_message_and_the_raw_line() {
        let (first, second) = (simple("2026-01-15 08:00:00", "boom"), simple("2026-01-15 08:00:01", "next"));
        let trace = ["java.lang.RuntimeException: x".to_owned(), "\tat com.example.A.b(A.java:1)".to_owned()];
        let lines = [vec![first.clone()], trace.to_vec(), vec![second]].concat();
        let dir = tempfile::tempdir().unwrap();
        let (_, rows, unparsed) = parse(&write(dir.path(), "a.log", &lines, false), 20000);
        assert!(unparsed.is_empty());
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].message, format!("boom\n{}", trace.join("\n")));
        assert_eq!(rows[0].raw_line, format!("{first}\n{}", trace.join("\n")));
        assert_eq!(rows[1].message, "next");
    }

    #[test]
    fn unparsable_lines_before_the_first_row_are_returned_with_line_numbers() {
        let lines =
            ["garbage one".to_owned(), String::new(), "garbage three".to_owned(), simple("2026-01-15 08:00:00", "ok")];
        let dir = tempfile::tempdir().unwrap();
        let (_, rows, unparsed) = parse(&write(dir.path(), "a.log", &lines, false), 20000);
        assert_eq!(messages(&rows), ["ok"]);
        let numbered: Vec<(i64, &str)> = unparsed.iter().map(|u| (u.line_no, u.text.as_str())).collect();
        assert_eq!(numbered, [(1, "garbage one"), (2, ""), (3, "garbage three")]);
    }

    #[test]
    fn continuations_spanning_a_batch_boundary_stay_attached() {
        let lines = [
            simple("2026-01-15 08:00:00", "a"),
            simple("2026-01-15 08:00:01", "b"),
            "  continuation of b".to_owned(),
            "  more of b".to_owned(),
            simple("2026-01-15 08:00:02", "c"),
        ];
        let dir = tempfile::tempdir().unwrap();
        let (batches, rows, _) = parse(&write(dir.path(), "a.log", &lines, false), 2);
        // A row is only emitted once the next row starts, so "b" keeps both continuation lines.
        assert_eq!(batches.iter().map(|b| b.rows.len()).collect::<Vec<_>>(), [2, 1]);
        assert_eq!(messages(&rows), ["a", "b\n  continuation of b\n  more of b", "c"]);
    }

    #[test]
    fn batches_have_the_requested_size() {
        let dir = tempfile::tempdir().unwrap();
        let (batches, rows, _) = parse(&write(dir.path(), "a.log", &numbered(5), false), 2);
        assert_eq!(batches.iter().map(|b| b.rows.len()).collect::<Vec<_>>(), [2, 2, 1]);
        assert_eq!(messages(&rows), ["msg 0", "msg 1", "msg 2", "msg 3", "msg 4"]);
    }

    #[test]
    fn gzip_is_detected_by_content_not_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let (_, rows, _) = parse(&write(dir.path(), "plain-name.log", &numbered(3), true), 20000);
        assert_eq!(messages(&rows), ["msg 0", "msg 1", "msg 2"]);
    }

    #[test]
    fn concatenated_gzip_members_are_read_to_the_end() {
        let dir = tempfile::tempdir().unwrap();
        let lines = numbered(4);
        let mut data = gzip(format!("{}\n", lines[..2].join("\n")).as_bytes());
        data.extend(gzip(format!("{}\n", lines[2..].join("\n")).as_bytes()));
        let path = dir.path().join("two.log");
        std::fs::write(&path, data).unwrap();
        let (_, rows, _) = parse(&path, 20000);
        assert_eq!(messages(&rows), ["msg 0", "msg 1", "msg 2", "msg 3"]);
    }

    #[test]
    fn a_truncated_gzip_fails_instead_of_returning_partial_data() {
        let dir = tempfile::tempdir().unwrap();
        let data = gzip(format!("{}\n", numbered(2000).join("\n")).as_bytes());
        let path = dir.path().join("cut.log");
        std::fs::write(&path, &data[..data.len() / 2]).unwrap();
        let outcome: io::Result<Vec<Batch>> = iter_log_batches(&path, 20000).unwrap().collect();
        assert_eq!(outcome.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn invalid_utf8_is_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.log");
        let mut bytes = simple("2026-01-15 08:00:00", "caf@").into_bytes();
        let at = bytes.iter().position(|b| *b == b'@').unwrap();
        bytes[at] = 0xe9; // "é" in Latin-1, not valid UTF-8
        bytes.push(b'\n');
        std::fs::write(&path, bytes).unwrap();
        let (_, rows, _) = parse(&path, 20000);
        assert_eq!(rows[0].message, "caf\u{fffd}");
    }

    #[test]
    fn an_empty_file_yields_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.log");
        std::fs::write(&path, b"").unwrap();
        let (batches, rows, unparsed) = parse(&path, 20000);
        assert!(batches.is_empty() && rows.is_empty() && unparsed.is_empty());
    }

    #[test]
    fn a_missing_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let error = iter_log_batches(&dir.path().join("none.log"), 20000).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn all_kinds_of_line_ends_split_lines_and_a_missing_last_one_is_fine() {
        // Python reads text files with universal newlines: \n, \r\n and a lone \r all end a line.
        let (a, b, c) = (
            simple("2026-01-15 08:00:00", "a"),
            simple("2026-01-15 08:00:01", "b"),
            simple("2026-01-15 08:00:02", "c"),
        );
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("mixed.log");
        std::fs::write(&path, format!("{a}\r\n{b}\r{c}")).unwrap();
        let (_, rows, _) = parse(&path, 20000);
        assert_eq!(messages(&rows), ["a", "b", "c"]);
        assert_eq!(rows[0].raw_line, a);
    }

    #[test]
    fn blank_lines_in_the_middle_are_continuations_of_the_row_before() {
        let lines = [simple("2026-01-15 08:00:00", "a"), String::new(), "tail".to_owned()];
        let dir = tempfile::tempdir().unwrap();
        let (_, rows, _) = parse(&write(dir.path(), "a.log", &lines, false), 20000);
        assert_eq!(messages(&rows), ["a\n\ntail"]);
    }

    #[test]
    fn fields_are_trimmed_like_python_strips_them() {
        // Python's str.strip() also removes the separator characters U+001C..U+001F.
        let raw = line("2026-01-15 08:00:00", "\u{1c}INFO\u{1f}", "L", "t", "\u{a0}msg\u{2003}", "1.1.1.1", "\u{85}2");
        let dir = tempfile::tempdir().unwrap();
        let (_, rows, _) = parse(&write(dir.path(), "a.log", &[raw], false), 20000);
        assert_eq!((rows[0].level.as_str(), rows[0].message.as_str(), rows[0].node.as_str()), ("INFO", "msg", "2"));
    }
}
