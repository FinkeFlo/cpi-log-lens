//! Configuration: every setting comes from an environment variable of the same name in upper case
//! (`db_path` from `DB_PATH`); all of them are optional. The names, defaults and limits are those of the
//! Python backend (`backend/app/config.py`) and of the table in the README.
//!
//! Invalid values stop the start with a message naming the variable (all invalid variables are listed).
//! Empty variables count as unset.

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

/// How tenants from the seed file are applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SeedMode {
    /// Only add missing tenants; changes made in the UI stay.
    Create,
    /// The file overwrites stored tenants.
    Sync,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LogLevel {
    Debug,
    Info,
    Warning,
    Error,
    Critical,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFormat {
    Text,
    Json,
}

#[derive(Debug, Clone)]
pub struct Settings {
    // Storage
    pub db_path: PathBuf,
    pub logs_dir: PathBuf,
    /// Where backups are written; `None`: "backups" next to the database.
    pub backup_dir: Option<PathBuf>,
    pub db_storage_upgrade: bool,
    // Tenants
    pub tenants_config: PathBuf,
    pub tenants_seed_mode: SeedMode,
    // Fetching
    pub mock: bool,
    pub fetch_concurrency: u32,
    pub retention_days: u32,
    pub retention_check_hours: f64,
    // Network
    pub allowed_hosts: Vec<String>,
    pub cors_origins: Vec<String>,
    // Database engine
    pub duckdb_memory_limit: String,
    pub duckdb_threads: u32,
    pub duckdb_temp_dir: String,
    pub duckdb_checkpoint_threshold: String,
    pub query_timeout_s: f64,
    pub pool_acquire_timeout_s: f64,
    pub write_lock_timeout_s: f64,
    pub stats_cache_seconds: f64,
    // Operations
    /// Read so that a configuration written for the Python backend stays valid; nothing uses it (the Rust server has
    /// no watchdog, see the README).
    pub watchdog_stall_seconds: f64,
    pub log_level: LogLevel,
    pub log_format: LogFormat,
    pub frontend_dir: PathBuf,
    pub app_version: String,
}

/// Settings from a list of variables, for tests of other modules.
#[cfg(test)]
pub(crate) fn settings_for_tests(pairs: &[(&str, &str)]) -> Settings {
    let map: std::collections::HashMap<String, String> =
        pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
    Settings::from_lookup(|name| map.get(name).cloned()).expect("valid test settings")
}

/// All invalid variables, one per line, each starting with the variable's name.
#[derive(Debug, thiserror::Error)]
#[error("invalid configuration:\n{}", .problems.iter().map(|p| format!("  {p}")).collect::<Vec<_>>().join("\n"))]
pub struct ConfigError {
    pub problems: Vec<String>,
}

impl Settings {
    /// Reads the process environment.
    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_lookup(|name| std::env::var(name).ok())
    }

    /// Reads settings through `lookup` (the environment, or a map in tests).
    pub fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Result<Self, ConfigError> {
        let mut env = Reader { lookup: &lookup, problems: Vec::new() };
        let settings = Settings {
            db_path: env.path("DB_PATH", "cpi_logs.duckdb"),
            logs_dir: env.path("LOGS_DIR", "logs"),
            backup_dir: env.optional_path("BACKUP_DIR"),
            db_storage_upgrade: env.boolean("DB_STORAGE_UPGRADE", false),
            tenants_config: env.path("TENANTS_CONFIG", "/config/tenants.jsonc"),
            tenants_seed_mode: env.choice(
                "TENANTS_SEED_MODE",
                SeedMode::Create,
                &[("create", SeedMode::Create), ("sync", SeedMode::Sync)],
            ),
            mock: env.boolean("MOCK", false),
            fetch_concurrency: env.integer("FETCH_CONCURRENCY", 4, 1, Some(32)),
            retention_days: env.integer("RETENTION_DAYS", 0, 0, None),
            retention_check_hours: env.number("RETENTION_CHECK_HOURS", 24.0, Bound::Above(0.0)),
            allowed_hosts: env.list("ALLOWED_HOSTS", &["localhost", "127.0.0.1"]),
            cors_origins: env.list("CORS_ORIGINS", &[]),
            duckdb_memory_limit: env.string("DUCKDB_MEMORY_LIMIT", "1.5GB"),
            duckdb_threads: env.integer("DUCKDB_THREADS", 4, 1, None),
            duckdb_temp_dir: env.string("DUCKDB_TEMP_DIR", ""),
            duckdb_checkpoint_threshold: env.string("DUCKDB_CHECKPOINT_THRESHOLD", "512MB"),
            query_timeout_s: env.number("QUERY_TIMEOUT_S", 30.0, Bound::Above(0.0)),
            pool_acquire_timeout_s: env.number("POOL_ACQUIRE_TIMEOUT_S", 10.0, Bound::Above(0.0)),
            write_lock_timeout_s: env.number("WRITE_LOCK_TIMEOUT_S", 120.0, Bound::Above(0.0)),
            stats_cache_seconds: env.number("STATS_CACHE_SECONDS", 30.0, Bound::AtLeast(0.0)),
            watchdog_stall_seconds: env.number("WATCHDOG_STALL_SECONDS", 120.0, Bound::AtLeast(0.0)),
            log_level: env.choice(
                "LOG_LEVEL",
                LogLevel::Info,
                &[
                    ("debug", LogLevel::Debug),
                    ("info", LogLevel::Info),
                    ("warning", LogLevel::Warning),
                    ("error", LogLevel::Error),
                    ("critical", LogLevel::Critical),
                ],
            ),
            log_format: env.choice(
                "LOG_FORMAT",
                LogFormat::Text,
                &[("text", LogFormat::Text), ("json", LogFormat::Json)],
            ),
            frontend_dir: env.path("FRONTEND_DIR", "frontend"),
            app_version: env.string("APP_VERSION", "dev"),
        };
        if env.problems.is_empty() { Ok(settings) } else { Err(ConfigError { problems: env.problems }) }
    }

    /// Where backups go: `BACKUP_DIR`, or "backups" next to the database file.
    pub fn backup_dir(&self) -> PathBuf {
        self.backup_dir
            .clone()
            .unwrap_or_else(|| self.db_path.parent().map_or_else(|| PathBuf::from("backups"), |p| p.join("backups")))
    }
}

enum Bound {
    /// value > limit
    Above(f64),
    /// value >= limit
    AtLeast(f64),
}

impl fmt::Display for Bound {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Bound::Above(limit) => write!(f, "greater than {limit}"),
            Bound::AtLeast(limit) => write!(f, "at least {limit}"),
        }
    }
}

struct Reader<'a> {
    lookup: &'a dyn Fn(&str) -> Option<String>,
    problems: Vec<String>,
}

impl Reader<'_> {
    /// The variable's value; empty counts as unset.
    fn raw(&self, name: &str) -> Option<String> {
        (self.lookup)(name).filter(|v| !v.is_empty())
    }

    fn problem(&mut self, name: &str, message: impl fmt::Display) {
        self.problems.push(format!("{name}: {message}"));
    }

    fn string(&mut self, name: &str, default: &str) -> String {
        self.raw(name).unwrap_or_else(|| default.to_owned())
    }

    fn path(&mut self, name: &str, default: &str) -> PathBuf {
        PathBuf::from(self.string(name, default))
    }

    fn optional_path(&mut self, name: &str) -> Option<PathBuf> {
        self.raw(name).map(PathBuf::from)
    }

    fn boolean(&mut self, name: &str, default: bool) -> bool {
        let Some(value) = self.raw(name) else {
            return default;
        };
        match value.trim().to_ascii_lowercase().as_str() {
            "1" | "true" | "t" | "yes" | "y" | "on" => true,
            "0" | "false" | "f" | "no" | "n" | "off" => false,
            _ => {
                self.problem(name, format!("{value:?} is not a boolean (use true or false)"));
                default
            }
        }
    }

    fn integer<T>(&mut self, name: &str, default: T, min: T, max: Option<T>) -> T
    where
        T: FromStr + PartialOrd + Copy + fmt::Display,
    {
        let Some(value) = self.raw(name) else {
            return default;
        };
        match value.trim().parse::<T>() {
            Ok(n) if n >= min && max.is_none_or(|m| n <= m) => n,
            Ok(n) => {
                let range = max.map_or_else(|| format!("at least {min}"), |m| format!("between {min} and {m}"));
                self.problem(name, format!("{n} is out of range (must be {range})"));
                default
            }
            Err(_) => {
                self.problem(name, format!("{value:?} is not a whole number"));
                default
            }
        }
    }

    fn number(&mut self, name: &str, default: f64, bound: Bound) -> f64 {
        let Some(value) = self.raw(name) else {
            return default;
        };
        match value.trim().parse::<f64>() {
            Ok(n) if n.is_finite() && Self::within(n, &bound) => n,
            Ok(n) => {
                self.problem(name, format!("{n} is not allowed (must be {bound})"));
                default
            }
            Err(_) => {
                self.problem(name, format!("{value:?} is not a number"));
                default
            }
        }
    }

    fn within(n: f64, bound: &Bound) -> bool {
        match bound {
            Bound::Above(limit) => n > *limit,
            Bound::AtLeast(limit) => n >= *limit,
        }
    }

    /// A comma-separated list; blanks around items and empty items are dropped.
    fn list(&mut self, name: &str, default: &[&str]) -> Vec<String> {
        match self.raw(name) {
            None => default.iter().map(|s| (*s).to_owned()).collect(),
            Some(value) => value.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_owned).collect(),
        }
    }

    /// One of a fixed set of words, case-insensitive.
    fn choice<T: Copy>(&mut self, name: &str, default: T, options: &[(&str, T)]) -> T {
        let Some(value) = self.raw(name) else {
            return default;
        };
        let word = value.trim().to_ascii_lowercase();
        if let Some((_, found)) = options.iter().find(|(label, _)| *label == word) {
            return *found;
        }
        let allowed = options.iter().map(|(label, _)| *label).collect::<Vec<_>>().join(", ");
        self.problem(name, format!("{value:?} is not one of: {allowed}"));
        default
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn settings(pairs: &[(&str, &str)]) -> Result<Settings, ConfigError> {
        let map: HashMap<String, String> = pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        Settings::from_lookup(|name| map.get(name).cloned())
    }

    fn problems(pairs: &[(&str, &str)]) -> Vec<String> {
        settings(pairs).expect_err("the settings should be invalid").problems
    }

    #[test]
    fn defaults_are_those_of_the_python_backend() {
        let s = settings(&[]).unwrap();
        assert_eq!(s.db_path, PathBuf::from("cpi_logs.duckdb"));
        assert_eq!(s.logs_dir, PathBuf::from("logs"));
        assert_eq!(s.backup_dir, None);
        assert_eq!(s.tenants_config, PathBuf::from("/config/tenants.jsonc"));
        assert_eq!(s.tenants_seed_mode, SeedMode::Create);
        assert!(!s.mock && !s.db_storage_upgrade);
        assert_eq!((s.fetch_concurrency, s.retention_days), (4, 0));
        assert_eq!((s.retention_check_hours, s.stats_cache_seconds), (24.0, 30.0));
        assert_eq!(s.allowed_hosts, ["localhost", "127.0.0.1"]);
        assert!(s.cors_origins.is_empty());
        assert_eq!((s.duckdb_memory_limit.as_str(), s.duckdb_threads), ("1.5GB", 4));
        assert_eq!((s.duckdb_temp_dir.as_str(), s.duckdb_checkpoint_threshold.as_str()), ("", "512MB"));
        assert_eq!((s.query_timeout_s, s.pool_acquire_timeout_s, s.write_lock_timeout_s), (30.0, 10.0, 120.0));
        assert_eq!(s.watchdog_stall_seconds, 120.0);
        assert_eq!((s.log_level, s.log_format), (LogLevel::Info, LogFormat::Text));
        assert_eq!((s.frontend_dir, s.app_version), (PathBuf::from("frontend"), "dev".to_owned()));
    }

    #[test]
    fn values_are_read() {
        let s = settings(&[
            ("DB_PATH", "/data/x.duckdb"),
            ("BACKUP_DIR", "/backups"),
            ("MOCK", "TRUE"),
            ("FETCH_CONCURRENCY", " 8 "),
            ("RETENTION_DAYS", "30"),
            ("QUERY_TIMEOUT_S", "2.5"),
            ("ALLOWED_HOSTS", " a.example , ,b.example,"),
            ("CORS_ORIGINS", "https://ui.example.com"),
            ("TENANTS_SEED_MODE", "Sync"),
            ("LOG_LEVEL", "WARNING"),
            ("LOG_FORMAT", "Json"),
            ("APP_VERSION", "1.2.3"),
        ])
        .unwrap();
        assert_eq!(s.db_path, PathBuf::from("/data/x.duckdb"));
        assert_eq!(s.backup_dir(), PathBuf::from("/backups"));
        assert!(s.mock);
        assert_eq!((s.fetch_concurrency, s.retention_days, s.query_timeout_s), (8, 30, 2.5));
        assert_eq!(s.allowed_hosts, ["a.example", "b.example"]);
        assert_eq!(s.cors_origins, ["https://ui.example.com"]);
        assert_eq!(s.tenants_seed_mode, SeedMode::Sync);
        assert_eq!((s.log_level, s.log_format), (LogLevel::Warning, LogFormat::Json));
        assert_eq!(s.app_version, "1.2.3");
    }

    #[test]
    fn the_backup_directory_defaults_to_one_next_to_the_database() {
        let s = settings(&[("DB_PATH", "/data/cpi.duckdb")]).unwrap();
        assert_eq!(s.backup_dir(), PathBuf::from("/data/backups"));
        let s = settings(&[("DB_PATH", "/")]).unwrap();
        assert_eq!(s.backup_dir(), PathBuf::from("backups"));
    }

    #[test]
    fn empty_values_count_as_unset() {
        let s = settings(&[("FETCH_CONCURRENCY", ""), ("LOG_LEVEL", ""), ("BACKUP_DIR", ""), ("ALLOWED_HOSTS", "")])
            .unwrap();
        assert_eq!(s.fetch_concurrency, 4);
        assert_eq!(s.log_level, LogLevel::Info);
        assert_eq!(s.backup_dir, None);
        assert_eq!(s.allowed_hosts, ["localhost", "127.0.0.1"]);
    }

    #[test]
    fn an_explicitly_empty_list_is_empty() {
        let s = settings(&[("CORS_ORIGINS", " , ")]).unwrap();
        assert!(s.cors_origins.is_empty());
    }

    #[test]
    fn boolean_words() {
        for word in ["1", "true", "T", "Yes", "y", "ON"] {
            assert!(settings(&[("MOCK", word)]).unwrap().mock, "{word}");
        }
        for word in ["0", "false", "F", "No", "n", "OFF"] {
            assert!(!settings(&[("MOCK", word)]).unwrap().mock, "{word}");
        }
    }

    #[test]
    fn invalid_values_name_the_variable() {
        let cases = [
            ("FETCH_CONCURRENCY", "0", "out of range"),
            ("FETCH_CONCURRENCY", "33", "between 1 and 32"),
            ("FETCH_CONCURRENCY", "many", "not a whole number"),
            ("RETENTION_DAYS", "-1", "not a whole number"),
            ("DUCKDB_THREADS", "0", "at least 1"),
            ("RETENTION_CHECK_HOURS", "0", "greater than 0"),
            ("QUERY_TIMEOUT_S", "0", "greater than 0"),
            ("STATS_CACHE_SECONDS", "-1", "at least 0"),
            ("QUERY_TIMEOUT_S", "soon", "not a number"),
            ("QUERY_TIMEOUT_S", "inf", "not allowed"),
            ("LOG_LEVEL", "loud", "debug, info, warning, error, critical"),
            ("LOG_FORMAT", "xml", "text, json"),
            ("TENANTS_SEED_MODE", "merge", "create, sync"),
            ("MOCK", "maybe", "not a boolean"),
        ];
        for (name, value, expected) in cases {
            let found = problems(&[(name, value)]);
            assert_eq!(found.len(), 1, "{name}={value}: {found:?}");
            assert!(found[0].starts_with(&format!("{name}: ")), "{found:?}");
            assert!(found[0].contains(expected), "{name}={value}: {found:?}");
        }
    }

    #[test]
    fn every_invalid_variable_is_listed() {
        let error = settings(&[("MOCK", "maybe"), ("LOG_LEVEL", "loud"), ("DB_PATH", "ok")]).unwrap_err();
        assert_eq!(error.problems.len(), 2);
        let text = error.to_string();
        assert!(text.starts_with("invalid configuration:\n  MOCK: "), "{text}");
        assert!(text.contains("\n  LOG_LEVEL: "), "{text}");
    }

    #[test]
    fn the_process_environment_can_be_read() {
        // Whatever the environment holds, reading it must not panic.
        let _ = Settings::from_env();
    }
}
