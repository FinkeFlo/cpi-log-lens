//! Database backups into `BACKUP_DIR`, by default `backups` next to the database file (`backend/app/services/backup.py`).

use crate::AppState;
use crate::db::backup_to;
use crate::error::ApiError;
use crate::moment;
use axum::http::StatusCode;
use serde_json::{Value, json};
use std::path::Path;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

fn failed(action: &str, error: impl std::fmt::Display) -> ApiError {
    tracing::error!(target: "cpi.db", "backup: cannot {action}: {error}");
    ApiError::internal()
}

fn size_of(path: &Path) -> u64 {
    std::fs::metadata(path).map_or(0, |m| m.len())
}

/// Copies the database into a new file while the app keeps running. Holds the database writer for the duration, so
/// imports wait; reads continue.
pub async fn create_backup(state: &AppState) -> Result<Value, ApiError> {
    let settings = &state.settings;
    let directory = settings.backup_dir();
    std::fs::create_dir_all(&directory).map_err(|e| failed("create the backup directory", e))?;
    let wal = settings
        .db_path
        .with_file_name(format!("{}.wal", settings.db_path.file_name().and_then(|n| n.to_str()).unwrap_or("")));
    let needed = size_of(&settings.db_path) + size_of(&wal);
    let free = fs4::available_space(&directory).map_err(|e| failed("read the free disk space", e))?;
    if (free as f64) < needed as f64 * 1.1 {
        let detail =
            format!("Not enough free disk space in {}: {needed} bytes needed, {free} free.", directory.display());
        return Err(ApiError::new(StatusCode::INSUFFICIENT_STORAGE, detail));
    }
    let stem = settings.db_path.file_stem().and_then(|n| n.to_str()).unwrap_or("cpi");
    let stamp = moment::now();
    let name = format!(
        "{stem}-{:04}{:02}{:02}-{:02}{:02}{:02}.duckdb",
        stamp.year(),
        u8::from(stamp.month()),
        stamp.day(),
        stamp.hour(),
        stamp.minute(),
        stamp.second()
    );
    let destination = directory.join(name);
    let target = destination.clone();
    let started = Instant::now();
    state.db.write(move |conn| backup_to(conn, &target)).await?;
    let seconds = started.elapsed().as_secs_f64();
    let size = size_of(&destination);
    tracing::info!(target: "cpi.db", "backup written to {} ({:.1} MB) in {seconds:.1}s", destination.display(), size as f64 / 1e6);
    Ok(json!({
        "path": destination.display().to_string(),
        "size_bytes": size,
        "duration_s": (seconds * 10.0).round() / 10.0,
    }))
}

/// Backup files in the backup directory, newest first.
pub fn list_backups(settings: &crate::config::Settings) -> Vec<Value> {
    let Ok(entries) = std::fs::read_dir(settings.backup_dir()) else { return Vec::new() };
    let mut files: Vec<(SystemTime, String, u64)> = entries
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_owned();
            let meta = entry.metadata().ok().filter(|m| m.is_file())?;
            (name.ends_with(".duckdb")).then(|| (meta.modified().unwrap_or(UNIX_EPOCH), name, meta.len()))
        })
        .collect();
    files.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    files
        .into_iter()
        .map(|(modified, name, size)| {
            let seconds = modified.duration_since(UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(0));
            let created = moment::from_micros(seconds * 1_000_000).map(moment::iso_t).unwrap_or_default();
            json!({ "name": name, "size_bytes": size, "created_at": format!("{created}+00:00") })
        })
        .collect()
}
