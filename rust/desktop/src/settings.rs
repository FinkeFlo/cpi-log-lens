//! The settings of the desktop app: the same variables as the headless server (`cpi_log_lens_server::config`), with
//! defaults that point into the user's folders instead of the container's. An environment variable that is set (and
//! not empty) always wins, so `DB_PATH=... cpi-log-lens-desktop` works as it does for `cpi-log-lens serve`.

use crate::folders::Folders;
use cpi_log_lens_server::config::{ConfigError, Settings};
use std::path::{Path, PathBuf};

/// A variable's value: the environment first, then the desktop default.
pub fn lookup<'a>(
    env: impl Fn(&str) -> Option<String> + 'a,
    folders: &'a Folders,
    frontend_dir: &'a Path,
) -> impl Fn(&str) -> Option<String> + 'a {
    move |name| env(name).filter(|value| !value.is_empty()).or_else(|| default(name, folders, frontend_dir))
}

fn default(name: &str, folders: &Folders, frontend_dir: &Path) -> Option<String> {
    let path = match name {
        "DB_PATH" => folders.db_path(),
        "LOGS_DIR" => folders.cpi_logs(),
        "BACKUP_DIR" => folders.backups(),
        "TENANTS_CONFIG" => folders.tenants_config(),
        "FRONTEND_DIR" => frontend_dir.to_path_buf(),
        _ => return None,
    };
    Some(path.to_string_lossy().into_owned())
}

/// The settings as the environment and the desktop defaults give them; an invalid value names its variable.
pub fn settings(
    env: impl Fn(&str) -> Option<String>,
    folders: &Folders,
    frontend_dir: &Path,
) -> Result<Settings, ConfigError> {
    Settings::from_lookup(lookup(env, folders, frontend_dir))
}

/// The directory with the UI files: `frontend` in the resources of the app bundle, or the `frontend` directory of
/// the repository (`checkout`, for `cargo run`). A development build prefers the checkout: the build copies the
/// UI next to the binary, and that copy would hide every later change (and the stylesheet built after it).
pub fn resolve_frontend(
    resource_dir: Option<&Path>,
    checkout: &Path,
    prefer_checkout: bool,
) -> Result<PathBuf, String> {
    let bundled = resource_dir.map(|dir| dir.join("frontend"));
    let mut candidates: Vec<&Path> = bundled.iter().map(PathBuf::as_path).chain([checkout]).collect();
    if prefer_checkout {
        candidates.reverse();
    }
    candidates.iter().find(|dir| dir.join("index.html").is_file()).map(|dir| dir.to_path_buf()).ok_or_else(|| {
        let searched: Vec<String> = candidates.iter().map(|dir| dir.display().to_string()).collect();
        format!(
            "The UI files are missing (no index.html in {}). Set FRONTEND_DIR to the frontend directory.",
            searched.join(" or ")
        )
    })
}

/// The stylesheet is built (`scripts/build-css.sh`), not part of the repository: without it the UI is unstyled.
pub fn stylesheet_missing(frontend_dir: &Path) -> bool {
    !frontend_dir.join("tailwind.css").is_file()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::folders::Os;
    use cpi_log_lens_server::config::{LogFormat, LogLevel, SeedMode};
    use std::collections::HashMap;

    fn folders() -> Folders {
        Folders::resolve(Os::MacOs, Path::new("/u/Library/Application Support"), Path::new("/u/l"), Path::new("/u"))
    }

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        move |name| map.get(name).cloned()
    }

    #[test]
    fn the_defaults_point_into_the_data_folder() {
        let settings = settings(env(&[]), &folders(), Path::new("/app/frontend")).unwrap();
        let data = Path::new("/u/Library/Application Support/CPI Log Lens");
        assert_eq!(settings.db_path, data.join("cpi_logs.duckdb"));
        assert_eq!(settings.logs_dir, data.join("logs"));
        assert_eq!(settings.backup_dir(), data.join("backups"));
        assert_eq!(settings.tenants_config, data.join("tenants.jsonc"));
        assert_eq!(settings.frontend_dir, Path::new("/app/frontend"));
    }

    #[test]
    fn everything_else_is_as_for_the_headless_server() {
        let settings = settings(env(&[]), &folders(), Path::new("/app/frontend")).unwrap();
        assert_eq!(settings.allowed_hosts, ["localhost", "127.0.0.1"]);
        assert_eq!(settings.tenants_seed_mode, SeedMode::Create);
        assert!(!settings.mock);
        assert_eq!(settings.log_level, LogLevel::Info);
        assert_eq!(settings.log_format, LogFormat::Text);
        assert_eq!(settings.fetch_concurrency, 4);
        assert_eq!(settings.retention_days, 0);
    }

    #[test]
    fn variables_that_are_set_win_over_the_desktop_defaults() {
        let given = env(&[
            ("DB_PATH", "/elsewhere/x.duckdb"),
            ("LOGS_DIR", "/elsewhere/logs"),
            ("BACKUP_DIR", "/elsewhere/backups"),
            ("TENANTS_CONFIG", "/elsewhere/tenants.jsonc"),
            ("FRONTEND_DIR", "/elsewhere/ui"),
            ("MOCK", "true"),
            ("LOG_LEVEL", "debug"),
        ]);
        let settings = settings(given, &folders(), Path::new("/app/frontend")).unwrap();
        assert_eq!(settings.db_path, Path::new("/elsewhere/x.duckdb"));
        assert_eq!(settings.logs_dir, Path::new("/elsewhere/logs"));
        assert_eq!(settings.backup_dir(), Path::new("/elsewhere/backups"));
        assert_eq!(settings.tenants_config, Path::new("/elsewhere/tenants.jsonc"));
        assert_eq!(settings.frontend_dir, Path::new("/elsewhere/ui"));
        assert!(settings.mock);
        assert_eq!(settings.log_level, LogLevel::Debug);
    }

    #[test]
    fn an_empty_variable_counts_as_unset() {
        // an app started from the Finder has no working directory to fall back to: it must never get a relative path
        let settings =
            settings(env(&[("DB_PATH", ""), ("LOGS_DIR", "")]), &folders(), Path::new("/app/frontend")).unwrap();
        assert_eq!(settings.db_path, folders().db_path());
        assert_eq!(settings.logs_dir, folders().cpi_logs());
    }

    #[test]
    fn an_invalid_value_stops_the_start_naming_the_variable() {
        let error = settings(env(&[("FETCH_CONCURRENCY", "many")]), &folders(), Path::new("/f")).unwrap_err();
        assert!(error.to_string().contains("FETCH_CONCURRENCY"), "{error}");
    }

    #[test]
    fn the_bundled_ui_is_preferred_over_the_checkout() {
        let root = tempfile::tempdir().unwrap();
        let (bundle, checkout) = (root.path().join("Resources"), root.path().join("frontend"));
        for dir in [bundle.join("frontend"), checkout.clone()] {
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("index.html"), "x").unwrap();
        }
        assert_eq!(resolve_frontend(Some(&bundle), &checkout, false).unwrap(), bundle.join("frontend"));
        // a development build wants the live files of the checkout instead
        assert_eq!(resolve_frontend(Some(&bundle), &checkout, true).unwrap(), checkout);
    }

    #[test]
    fn without_a_bundle_the_checkout_is_used() {
        let root = tempfile::tempdir().unwrap();
        let checkout = root.path().join("frontend");
        std::fs::create_dir_all(&checkout).unwrap();
        std::fs::write(checkout.join("index.html"), "x").unwrap();
        for prefer_checkout in [false, true] {
            assert_eq!(resolve_frontend(None, &checkout, prefer_checkout).unwrap(), checkout);
            // a resource folder without the UI (an unbundled run) falls through to the checkout
            assert_eq!(
                resolve_frontend(Some(&root.path().join("nope")), &checkout, prefer_checkout).unwrap(),
                checkout
            );
        }
    }

    #[test]
    fn missing_ui_files_are_reported_with_the_places_searched() {
        let root = tempfile::tempdir().unwrap();
        let message = resolve_frontend(Some(root.path()), &root.path().join("frontend"), false).unwrap_err();
        assert!(message.contains("index.html") && message.contains("FRONTEND_DIR"), "{message}");
        assert!(message.contains(&root.path().join("frontend").display().to_string()), "{message}");
    }

    #[test]
    fn a_missing_stylesheet_is_noticed() {
        let root = tempfile::tempdir().unwrap();
        assert!(stylesheet_missing(root.path()));
        std::fs::write(root.path().join("tailwind.css"), "x").unwrap();
        assert!(!stylesheet_missing(root.path()));
    }
}
