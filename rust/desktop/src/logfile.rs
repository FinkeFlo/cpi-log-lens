//! The app's own log: a file in the operating system's log folder (a desktop app has no console), in the same
//! format as the headless server's stdout. It starts a new file when the old one is over 5 MB (one old file is kept).

use cpi_log_lens_server::config::{LogFormat, LogLevel};
use cpi_log_lens_server::logging;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tracing::Subscriber;

pub const FILE_NAME: &str = "cpi-log-lens.log";
pub const MAX_BYTES: u64 = 5 * 1024 * 1024;

/// Opens the log file in `dir` for appending, moving a file that has grown past `max_bytes` aside first.
pub fn open(dir: &Path, max_bytes: u64) -> io::Result<(Arc<File>, PathBuf)> {
    std::fs::create_dir_all(dir)?;
    let path = dir.join(FILE_NAME);
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > max_bytes) {
        let old = dir.join(format!("{FILE_NAME}.1"));
        let _ = std::fs::remove_file(&old); // renaming over a file fails on Windows
        std::fs::rename(&path, &old)?;
    }
    let file = OpenOptions::new().create(true).append(true).open(&path)?;
    Ok((Arc::new(file), path))
}

/// Writes to the file, and to standard error as far as there is one (`cargo run` in a terminal).
struct Tee(Arc<File>);

impl Write for Tee {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut file: &File = &self.0;
        let written = file.write(buf)?;
        let _ = io::stderr().write_all(&buf[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        let mut file: &File = &self.0;
        file.flush()
    }
}

/// The server's log format into `file`.
pub fn subscriber(file: Arc<File>, level: LogLevel, format: LogFormat) -> impl Subscriber + Send + Sync {
    logging::subscriber(level, format, move || Tee(Arc::clone(&file)))
}

/// Makes `file` the destination of the process's log. A second call (tests) leaves the first one in place.
pub fn install(file: Arc<File>, level: LogLevel, format: LogFormat) {
    let _ = tracing::subscriber::set_global_default(subscriber(file, level, format));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_folder_and_the_file_are_created() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("Logs").join("CPI Log Lens");
        let (_file, path) = open(&dir, MAX_BYTES).unwrap();
        assert_eq!(path, dir.join("cpi-log-lens.log"));
        assert!(path.is_file());
    }

    #[test]
    fn a_small_file_is_appended_to() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join(FILE_NAME), "earlier\n").unwrap();
        let (file, path) = open(root.path(), MAX_BYTES).unwrap();
        (&*file).write_all(b"later\n").unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), "earlier\nlater\n");
        assert!(!root.path().join("cpi-log-lens.log.1").exists());
    }

    #[test]
    fn a_file_over_the_limit_is_moved_aside_and_only_one_old_file_is_kept() {
        let root = tempfile::tempdir().unwrap();
        let (live, old) = (root.path().join(FILE_NAME), root.path().join("cpi-log-lens.log.1"));
        std::fs::write(&old, "ancient").unwrap();
        std::fs::write(&live, "0123456789").unwrap();
        let (_file, path) = open(root.path(), 5).unwrap();
        assert_eq!(std::fs::read_to_string(old).unwrap(), "0123456789");
        assert_eq!(std::fs::read_to_string(path).unwrap(), "");
    }

    #[test]
    fn a_folder_that_cannot_be_made_is_an_error() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("blocked"), "a file").unwrap();
        assert!(open(&root.path().join("blocked").join("logs"), MAX_BYTES).is_err());
    }

    #[test]
    fn events_are_written_in_the_servers_format() {
        let root = tempfile::tempdir().unwrap();
        let (file, path) = open(root.path(), MAX_BYTES).unwrap();
        let subscriber = subscriber(file, LogLevel::Info, LogFormat::Text);
        tracing::subscriber::with_default(subscriber, || {
            tracing::info!(target: "cpi", "listening on http://127.0.0.1:47831");
            tracing::debug!(target: "cpi", "below the level");
        });
        let text = std::fs::read_to_string(path).unwrap();
        assert!(text.contains("INFO") && text.contains("cpi: listening on http://127.0.0.1:47831"), "{text}");
        assert!(!text.contains("below the level"), "{text}");
    }

    #[test]
    fn json_lines_are_possible_too() {
        let root = tempfile::tempdir().unwrap();
        let (file, path) = open(root.path(), MAX_BYTES).unwrap();
        tracing::subscriber::with_default(subscriber(file, LogLevel::Info, LogFormat::Json), || {
            tracing::warn!(target: "cpi", "careful");
        });
        let line = std::fs::read_to_string(path).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(line.trim()).unwrap();
        assert_eq!((parsed["level"].as_str(), parsed["msg"].as_str()), (Some("warning"), Some("careful")));
    }
}
