//! Seeding tenants from `TENANTS_CONFIG` and deleting tenants (`backend/app/services/tenants.py`).

use crate::config::{SeedMode, Settings};
use crate::cpi::CpiAccess;
use crate::cpi::client::ClientOptions;
use crate::cpi::errors::{CpiError, CpiProblem, Step, describe};
use crate::db::{Database, DbError};
use crate::repo::tenants::{self, Deleted, Details, Tenant};
use serde_json::Value;
use std::path::Path;
use std::time::Duration;

const TARGET: &str = "cpi";

/// The id of the tenant that imports the bundled sample logs.
pub const DEMO_TENANT_ID: &str = "demo";

/// Creates the demo tenant (or sets it back to what it is): it needs no credentials.
pub async fn ensure_demo_tenant(db: &Database) -> Result<(), DbError> {
    let url = format!("{}sample", crate::cpi::DEMO_URL);
    let details = Details {
        name: "Demo".into(),
        api_url: url.clone(),
        oauth_url: url,
        client_id: "demo".into(),
        client_secret: "demo".into(),
    };
    db.write(move |conn| tenants::upsert(conn, DEMO_TENANT_ID, &details)).await
}

/// What a seed file asks for: one tenant.
#[derive(Debug, PartialEq, Eq)]
struct Seed {
    id: String,
    details: Details,
}

/// The tenants of a seed file's text (JSON with comments), or why it cannot be read. Entries without an id, an API
/// URL or a client id are skipped, ids are lower-cased and the name defaults to the upper-cased id.
fn parse_seed(text: &str) -> Result<Vec<Seed>, String> {
    let data: Value = json5::from_str(text).map_err(|e| e.to_string())?;
    let list = match data.as_object() {
        None => return Err("the top level is not an object".into()),
        Some(object) => match object.get("tenants") {
            None => return Ok(Vec::new()),
            Some(Value::Array(list)) => list,
            Some(_) => return Err("\"tenants\" is not a list".into()),
        },
    };
    let mut seeds = Vec::new();
    for entry in list {
        let Some(entry) = entry.as_object() else {
            tracing::warn!(target: TARGET, "a tenant entry in the seed file is not an object, skipping it");
            continue;
        };
        let text = |key: &str| entry.get(key).and_then(Value::as_str).unwrap_or("");
        let id = text("id").trim().to_lowercase();
        let (api_url, client_id) = (text("api_url"), text("client_id"));
        if id.is_empty() || api_url.is_empty() || client_id.is_empty() {
            continue;
        }
        let name = entry.get("name").and_then(Value::as_str).map_or_else(|| id.to_uppercase(), str::to_owned);
        let details = Details {
            name,
            api_url: api_url.to_owned(),
            oauth_url: text("oauth_url").to_owned(),
            client_id: client_id.to_owned(),
            client_secret: text("client_secret").to_owned(),
        };
        seeds.push(Seed { id, details });
    }
    Ok(seeds)
}

/// Seeds tenants from the optional `TENANTS_CONFIG` file. A file that cannot be read is logged and ignored; in
/// `create` mode tenants that exist stay as they are, in `sync` mode the file overwrites them.
pub async fn load_from_file(db: &Database, settings: &Settings) -> Result<(), DbError> {
    let path = &settings.tenants_config;
    if !path.is_file() {
        if path.exists() {
            tracing::warn!(target: TARGET, "{} is not a file, ignoring it", path.display());
        }
        return Ok(());
    }
    let seeds = match std::fs::read_to_string(path).map_err(|e| e.to_string()).and_then(|text| parse_seed(&text)) {
        Ok(seeds) => seeds,
        Err(e) => {
            tracing::warn!(target: TARGET, "could not parse {}: {e}", path.display());
            return Ok(());
        }
    };
    let mode = settings.tenants_seed_mode;
    let (added, updated) = db
        .write(move |conn| {
            let (mut added, mut updated) = (0, 0);
            for seed in &seeds {
                let exists = tenants::get(conn, &seed.id)?.is_some();
                if exists && mode != SeedMode::Sync {
                    continue;
                }
                tenants::upsert(conn, &seed.id, &seed.details)?;
                if exists {
                    updated += 1;
                } else {
                    added += 1;
                }
            }
            Ok((added, updated))
        })
        .await?;
    let mode = if mode == SeedMode::Sync { "sync" } else { "create" };
    tracing::info!(target: TARGET, "tenants from {}: {added} added, {updated} updated (mode {mode})", path.display());
    Ok(())
}

/// Deletes a tenant and removes it from schedules. `purge` also deletes its log entries, import bookkeeping,
/// unparsed lines and downloaded log files.
pub async fn delete(state: &crate::AppState, id: &str, purge: bool) -> Result<Deleted, DbError> {
    let (db, settings) = (&state.db, &state.settings);
    let owned = id.to_owned();
    let deleted = db.write(move |conn| tenants::delete(conn, &owned, purge)).await?;
    if purge {
        state.stats.invalidate();
        remove_downloads(&settings.logs_dir, id).await;
    }
    tracing::info!(
        target: TARGET,
        "tenant {id} deleted ({}); {} entries deleted, {} schedules changed, {} deleted",
        if purge { "with its data" } else { "data kept" },
        deleted.entries,
        deleted.schedules_changed,
        deleted.schedules_deleted,
    );
    Ok(deleted)
}

/// What a successful connection test found.
#[derive(Debug)]
pub struct Check {
    /// The OAuth access token. Callers show at most its first characters, never all of it.
    pub token: String,
    /// The number of trace log files the API lists.
    pub trace_files: usize,
}

/// A failed connection test: the step that failed and why, for people.
#[derive(Debug)]
pub struct Failed {
    pub step: Step,
    pub problem: CpiProblem,
}

/// The test gives up sooner than a fetch does, and tries each request once: someone is waiting for the answer.
fn connection_options() -> ClientOptions {
    ClientOptions {
        connect_timeout: Duration::from_secs(10),
        read_timeout: Duration::from_secs(20),
        retries: 1,
        ..ClientOptions::default()
    }
}

/// The log line of a failed connection test: who, which request, and the original (technical) error.
fn failure_log(who: &str, step: Step, error: &CpiError) -> String {
    format!("connection test of {who} failed at the {} request: {error}", step.as_str())
}

/// Checks connection details the way a fetch uses them: requests an OAuth token (without following redirects, so a
/// redirect is reported instead of hiding a wrong URL), then lists the trace log files, which needs a role that may
/// read log files. A failure comes with a readable reason; the original error goes to the log.
pub async fn check_connection(cpi: &CpiAccess, tenant: &Tenant) -> Result<Check, Failed> {
    let who = if tenant.id.is_empty() { "new tenant" } else { tenant.id.as_str() };
    let fail = |step: Step, error: CpiError, url: &str| {
        tracing::info!(target: TARGET, "{}", failure_log(who, step, &error));
        Failed { step, problem: describe(&error, step, url) }
    };
    let mut client = cpi
        .client_for(tenant, connection_options())
        .await
        .map_err(|error| fail(Step::Token, error, &tenant.oauth_url))?;
    let token = client.get_token(false).await.map_err(|error| fail(Step::Token, error, &client.oauth_url))?;
    let files = client.list_files("trace").await.map_err(|error| fail(Step::Api, error, &client.api_url))?;
    Ok(Check { token, trace_files: files.len() })
}

/// Deletes `<logs_dir>/<id>`, but only a direct child of the log directory, whatever the id contains.
async fn remove_downloads(logs_dir: &Path, id: &str) {
    let (logs_dir, id) = (logs_dir.to_owned(), id.to_owned());
    let result = tokio::task::spawn_blocking(move || {
        let logs_dir = logs_dir.canonicalize()?;
        let directory = logs_dir.join(&id);
        let is_child = directory.canonicalize().ok().is_some_and(|real| {
            real.parent() == Some(logs_dir.as_path()) && real.file_name().is_some_and(|name| *name == *id)
        });
        if is_child && directory.is_dir() { std::fs::remove_dir_all(&directory) } else { Ok(()) }
    })
    .await;
    match result {
        Ok(Ok(())) => {}
        Ok(Err(e)) => tracing::warn!(target: TARGET, "could not delete the downloaded logs of the tenant: {e}"),
        Err(e) => tracing::warn!(target: TARGET, "could not delete the downloaded logs of the tenant: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEED: &str = r#"{
        // a comment
        "tenants": [
            {"id": " Alpha ", "name": "Alpha One", "api_url": "https://a.example", "oauth_url": "https://a.example/t",
             "client_id": "ca", "client_secret": "sa"},
            {"id": "beta", "api_url": "https://b.example", "client_id": "cb"},
            {"id": "", "api_url": "https://skipped.example", "client_id": "x"},
            {"id": "no-client", "api_url": "https://c.example"},
            {"id": "no-url", "client_id": "c"},
            "not an object",
            {"id": 5, "api_url": "https://n.example", "client_id": "c"},
        ],
    }"#;

    use crate::test_support::{Env, frontend};
    use std::time::Duration;

    async fn seeded(env: &Env, text: &str, mode: &str) -> crate::AppState {
        std::fs::write(env.dir.path().join("tenants.jsonc"), text).unwrap();
        env.state(&[("TENANTS_CONFIG", &env.path("tenants.jsonc")), ("TENANTS_SEED_MODE", mode)]).await
    }

    async fn names(state: &crate::AppState) -> Vec<(String, String)> {
        let tenants = state.db.read(tenants::list).await.unwrap();
        tenants.into_iter().map(|t| (t.id, t.name)).collect()
    }

    fn pair(id: &str, name: &str) -> (String, String) {
        (id.to_owned(), name.to_owned())
    }

    #[tokio::test]
    async fn tenants_are_seeded_at_the_start() {
        let env = frontend();
        let state = seeded(&env, SEED, "create").await;
        assert_eq!(names(&state).await, [pair("alpha", "Alpha One"), pair("beta", "BETA")]);
        state.db.close(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn create_mode_keeps_what_the_ui_changed_and_adds_what_was_deleted() {
        let env = frontend();
        let state = seeded(&env, SEED, "create").await;
        state
            .db
            .write(|c| tenants::upsert(c, "alpha", &Details { name: "Renamed".into(), ..details_of("a") }))
            .await
            .unwrap();
        state.db.write(|c| tenants::delete(c, "beta", false)).await.unwrap();
        state.db.close(Duration::from_secs(1)).await;
        let state = seeded(&env, SEED, "create").await;
        assert_eq!(names(&state).await, [pair("alpha", "Renamed"), pair("beta", "BETA")]);
        state.db.close(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn sync_mode_overwrites_stored_tenants_with_the_file() {
        let env = frontend();
        let state = seeded(&env, SEED, "sync").await;
        state
            .db
            .write(|c| tenants::upsert(c, "alpha", &Details { name: "Renamed".into(), ..details_of("a") }))
            .await
            .unwrap();
        state.db.close(Duration::from_secs(1)).await;
        let state = seeded(&env, SEED, "sync").await;
        assert_eq!(names(&state).await, [pair("alpha", "Alpha One"), pair("beta", "BETA")]);
        state.db.close(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn a_seed_file_that_cannot_be_used_does_not_stop_the_start() {
        for text in ["{ this is not json", "[]", r#"{"tenants": "x"}"#] {
            let env = frontend();
            let state = seeded(&env, text, "create").await;
            assert_eq!(names(&state).await, [], "{text}");
            state.db.close(Duration::from_secs(1)).await;
        }
        let env = frontend(); // a directory, a missing file and a file that is not UTF-8
        std::fs::create_dir(env.dir.path().join("as-dir")).unwrap();
        let state = env.state(&[("TENANTS_CONFIG", &env.path("as-dir"))]).await;
        assert_eq!(names(&state).await, []);
        state.db.close(Duration::from_secs(1)).await;
        let state = env.state(&[("TENANTS_CONFIG", &env.path("missing.jsonc"))]).await;
        assert_eq!(names(&state).await, []);
        state.db.close(Duration::from_secs(1)).await;
        std::fs::write(env.dir.path().join("binary.jsonc"), [0xff, 0xfe, 0x00]).unwrap();
        let state = env.state(&[("TENANTS_CONFIG", &env.path("binary.jsonc"))]).await;
        assert_eq!(names(&state).await, []);
        state.db.close(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn a_closed_database_stops_the_seeding_with_an_error() {
        let env = frontend();
        let state = seeded(&env, SEED, "create").await;
        state.db.close(Duration::from_secs(1)).await;
        assert!(load_from_file(&state.db, &state.settings).await.is_err());
    }

    fn details_of(tag: &str) -> Details {
        Details {
            name: "x".into(),
            api_url: format!("https://{tag}.example"),
            oauth_url: String::new(),
            client_id: "c".into(),
            client_secret: "s".into(),
        }
    }

    #[tokio::test]
    async fn purging_deletes_the_downloaded_files_of_that_tenant_only() {
        let env = frontend();
        let state = env.state(&[]).await;
        let logs = state.settings.logs_dir.clone();
        for tenant in ["acme", "other"] {
            std::fs::create_dir_all(logs.join(tenant)).unwrap();
            std::fs::write(logs.join(tenant).join("trace.log"), "x").unwrap();
        }
        delete(&state, "acme", false).await.unwrap();
        assert!(logs.join("acme/trace.log").exists(), "without purge the files stay");
        delete(&state, "acme", true).await.unwrap();
        assert!(!logs.join("acme").exists());
        assert!(logs.join("other/trace.log").exists());
        delete(&state, "ghost", true).await.unwrap(); // no directory: nothing to do
        state.db.close(Duration::from_secs(1)).await;
    }

    #[tokio::test]
    async fn purging_never_leaves_the_log_directory() {
        let env = frontend();
        let state = env.state(&[]).await;
        let outside = env.dir.path().join("outside");
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("keep.txt"), "x").unwrap();
        std::fs::write(state.settings.logs_dir.join("a-file"), "x").unwrap();
        for id in ["..", "../outside", "a/../../outside", "a-file", "."] {
            delete(&state, id, true).await.unwrap();
        }
        assert!(outside.join("keep.txt").exists());
        assert!(state.settings.logs_dir.join("a-file").exists());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&outside, state.settings.logs_dir.join("linked")).unwrap();
            delete(&state, "linked", true).await.unwrap();
            assert!(outside.join("keep.txt").exists(), "a link to a directory elsewhere is not followed");
        }
        state.db.close(Duration::from_secs(1)).await;
    }

    #[test]
    fn the_connection_test_is_quicker_than_a_fetch_and_tries_each_request_once() {
        let (test, fetch) = (connection_options(), ClientOptions::default());
        assert_eq!(
            (test.connect_timeout, test.read_timeout, test.retries),
            (Duration::from_secs(10), Duration::from_secs(20), 1)
        );
        assert!(test.connect_timeout < fetch.connect_timeout && test.read_timeout < fetch.read_timeout);
        assert!(test.proxy, "the proxy settings of the system apply to a real CPI");
    }

    #[test]
    fn a_seed_file_with_comments_and_trailing_commas_is_read() {
        let seeds = parse_seed(SEED).unwrap();
        let ids: Vec<_> = seeds.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, ["alpha", "beta"], "ids are trimmed and lower-cased; incomplete entries are skipped");
        assert_eq!(seeds[0].details.name, "Alpha One");
        assert_eq!(seeds[0].details.client_secret, "sa");
        assert_eq!(seeds[1].details.name, "BETA", "the name defaults to the upper-cased id");
        assert_eq!((seeds[1].details.oauth_url.as_str(), seeds[1].details.client_secret.as_str()), ("", ""));
    }

    #[test]
    fn what_is_no_seed_file_is_an_error_and_an_empty_one_is_nothing() {
        assert!(parse_seed("{ this is not json").is_err());
        assert!(parse_seed("[]").unwrap_err().contains("object"));
        assert!(parse_seed(r#"{"tenants": "x"}"#).unwrap_err().contains("list"));
        assert!(parse_seed("{}").unwrap().is_empty());
        assert!(parse_seed(r#"{"tenants": []}"#).unwrap().is_empty());
    }

    #[test]
    fn a_failed_connection_test_is_logged_with_the_original_error() {
        let error = CpiError::Status(401);
        assert_eq!(
            failure_log("mock", Step::Token, &error),
            "connection test of mock failed at the token request: HTTP status 401"
        );
        assert_eq!(
            failure_log("new tenant", Step::Api, &CpiError::Timeout),
            "connection test of new tenant failed at the api request: timeout"
        );
    }
}
