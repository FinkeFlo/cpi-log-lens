//! Where the desktop app keeps its files: one folder per user for the data (database, downloaded CPI log files,
//! backups, the optional tenant seed file) and the folder the operating system keeps logs in for the app's own log.
//!
//! macOS: `~/Library/Application Support/CPI Log Lens/` and `~/Library/Logs/CPI Log Lens/`.
//! Windows: `%APPDATA%\CPI Log Lens\` and `%LOCALAPPDATA%\CPI Log Lens\logs\`.

use std::io;
use std::path::{Path, PathBuf};

pub const APP_NAME: &str = "CPI Log Lens";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    MacOs,
    Windows,
    Other,
}

impl Os {
    pub const fn current() -> Self {
        if cfg!(target_os = "macos") {
            Os::MacOs
        } else if cfg!(windows) {
            Os::Windows
        } else {
            Os::Other
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folders {
    data: PathBuf,
    log: PathBuf,
    webview: PathBuf,
}

impl Folders {
    /// From the folders the system names: the per-user data folder (`Application Support`, roaming `AppData`), the
    /// machine-local one (`%LOCALAPPDATA%`) and the home folder.
    pub fn resolve(os: Os, data_dir: &Path, local_data_dir: &Path, home_dir: &Path) -> Self {
        let data = data_dir.join(APP_NAME);
        let (log, webview) = match os {
            Os::MacOs => (home_dir.join("Library").join("Logs").join(APP_NAME), data.join("webview")),
            // The web view profile is a cache of many files: it does not belong in the roaming profile.
            Os::Windows => {
                let local = local_data_dir.join(APP_NAME);
                (local.join("logs"), local.join("webview"))
            }
            Os::Other => (data.join("app-logs"), data.join("webview")),
        };
        Self { data, log, webview }
    }

    /// The data folder: what "Open data folder" shows.
    pub fn data(&self) -> &Path {
        &self.data
    }

    /// The app's own log (not the CPI log files).
    pub fn log(&self) -> &Path {
        &self.log
    }

    /// Where the web view keeps its storage (`localStorage`: theme, fetch selection) where the platform lets us say
    /// so; macOS decides itself by the bundle identifier.
    pub fn webview(&self) -> &Path {
        &self.webview
    }

    /// The same file name as the Docker image: a database can be copied over with `docker cp`.
    pub fn db_path(&self) -> PathBuf {
        self.data.join("cpi_logs.duckdb")
    }

    /// The CPI log files that were downloaded.
    pub fn cpi_logs(&self) -> PathBuf {
        self.data.join("logs")
    }

    pub fn backups(&self) -> PathBuf {
        self.data.join("backups")
    }

    /// The optional tenant seed file: it is not there unless the user creates it (the tenants live in the database).
    pub fn tenants_config(&self) -> PathBuf {
        self.data.join("tenants.jsonc")
    }

    /// Creates the data folder and the log folder.
    pub fn create(&self) -> io::Result<()> {
        std::fs::create_dir_all(&self.data)?;
        std::fs::create_dir_all(&self.log)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(path: &str) -> PathBuf {
        PathBuf::from(path)
    }

    #[test]
    fn macos_uses_application_support_and_the_library_logs_folder() {
        let folders = Folders::resolve(
            Os::MacOs,
            &p("/Users/me/Library/Application Support"),
            &p("/Users/me/Library/Application Support"),
            &p("/Users/me"),
        );
        assert_eq!(folders.data(), p("/Users/me/Library/Application Support/CPI Log Lens"));
        assert_eq!(folders.log(), p("/Users/me/Library/Logs/CPI Log Lens"));
        assert_eq!(folders.db_path(), p("/Users/me/Library/Application Support/CPI Log Lens/cpi_logs.duckdb"));
        assert_eq!(folders.cpi_logs(), p("/Users/me/Library/Application Support/CPI Log Lens/logs"));
        assert_eq!(folders.backups(), p("/Users/me/Library/Application Support/CPI Log Lens/backups"));
        assert_eq!(folders.tenants_config(), p("/Users/me/Library/Application Support/CPI Log Lens/tenants.jsonc"));
        assert_eq!(folders.webview(), p("/Users/me/Library/Application Support/CPI Log Lens/webview"));
    }

    #[test]
    fn windows_keeps_data_in_the_roaming_folder_and_the_rest_local() {
        let folders = Folders::resolve(
            Os::Windows,
            &p("C:/Users/me/AppData/Roaming"),
            &p("C:/Users/me/AppData/Local"),
            &p("C:/Users/me"),
        );
        assert_eq!(folders.data(), p("C:/Users/me/AppData/Roaming/CPI Log Lens"));
        assert_eq!(folders.db_path(), p("C:/Users/me/AppData/Roaming/CPI Log Lens/cpi_logs.duckdb"));
        assert_eq!(folders.log(), p("C:/Users/me/AppData/Local/CPI Log Lens/logs"));
        assert_eq!(folders.webview(), p("C:/Users/me/AppData/Local/CPI Log Lens/webview"));
    }

    #[test]
    fn other_systems_keep_everything_in_one_place() {
        let folders = Folders::resolve(Os::Other, &p("/home/me/.local/share"), &p("/ignored"), &p("/ignored"));
        assert_eq!(folders.data(), p("/home/me/.local/share/CPI Log Lens"));
        assert_eq!(folders.log(), p("/home/me/.local/share/CPI Log Lens/app-logs"));
    }

    #[test]
    fn create_makes_the_data_and_log_folders_and_can_run_twice() {
        let root = tempfile::tempdir().unwrap();
        let folders = Folders::resolve(Os::MacOs, &root.path().join("data"), root.path(), &root.path().join("home"));
        folders.create().unwrap();
        folders.create().unwrap();
        assert!(folders.data().is_dir());
        assert!(folders.log().is_dir());
    }

    #[test]
    fn create_reports_a_folder_it_cannot_make() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("data"), "a file").unwrap();
        let folders = Folders::resolve(Os::MacOs, &root.path().join("data"), root.path(), root.path());
        assert!(folders.create().is_err());
    }
}
