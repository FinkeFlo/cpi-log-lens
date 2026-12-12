//! What a fetch job does: for every tenant and log type, list the files CPI has, download the new or grown ones and
//! import their new rows (`run_fetch` in `backend/app/services/fetch.py`).

use super::job::{Job, PartStatus, Status};
use super::{FetchParams, RunContext, end_job, fail};
use crate::cpi::client::{CpiClient, RemoteLogFile};
use crate::cpi::errors::{CpiError, Step, describe};
use crate::repo::file_imports;
use crate::repo::tenants::{self, Tenant};
use crate::services::importer::{LogFile, import_log_file};
use futures_util::stream::{self, TryStreamExt};
use serde_json::json;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const SEQ: Ordering = Ordering::SeqCst;

/// The background task of a job.
pub async fn run_fetch(ctx: Arc<RunContext>, job: Arc<Job>, params: FetchParams) {
    // An unexpected failure (database, file system): no part may stay "running".
    if let Err(message) = fetch_all(&ctx, &job, &params).await {
        fail(&ctx.db, &job, &message).await;
    }
}

async fn fetch_all(ctx: &RunContext, job: &Job, params: &FetchParams) -> Result<(), String> {
    let wanted = params.tenants.clone();
    let tenants = ctx
        .db
        .read(move |conn| {
            if wanted.iter().any(|id| id == "all") {
                return tenants::list(conn);
            }
            let mut found = Vec::new();
            for id in &wanted {
                found.extend(tenants::get(conn, &id.to_lowercase())?);
            }
            Ok(found)
        })
        .await
        .map_err(|e| e.to_string())?;

    if tenants.is_empty() {
        let msg = "No tenants configured.";
        end_job(&ctx.db, job, Status::Error, json!({"type": "error", "msg": msg}), "", msg).await;
        return Ok(());
    }

    let log_types = if params.log_types.is_empty() {
        vec!["trace".to_owned(), "http".to_owned()]
    } else {
        params.log_types.clone()
    };
    let cutoff_ms = if params.hours > 0 { now_ms() - params.hours * 3_600_000 } else { 0 };
    let parts: Vec<_> = tenants
        .iter()
        .flat_map(|t| log_types.iter().map(move |log_type| (t.id.clone(), t.name.clone(), log_type.clone())))
        .collect();
    job.set_parts(&parts);

    let mut index = 0;
    for tenant in &tenants {
        if job.cancel_requested() {
            break;
        }
        let mut client = ctx.cpi.client_for(tenant, ctx.client_options.clone()).await.map_err(|e| e.to_string())?;
        for log_type in &log_types {
            if job.cancel_requested() {
                break;
            }
            Part { ctx, job, tenant, log_type, index, cutoff_ms }.fetch(&mut client).await?;
            index += 1;
        }
    }

    if job.cancel_requested() {
        job.end_parts(PartStatus::Cancelled, "");
        end_job(&ctx.db, job, Status::Cancelled, job.final_event("cancelled"), "Cancelled", "").await;
    } else {
        end_job(&ctx.db, job, Status::Done, job.final_event("done"), job.summary(), "").await;
    }
    Ok(())
}

fn now_ms() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

/// A name that is a single file name, not a path: names come from the remote server and must never point outside the
/// tenant's log directory.
fn is_plain_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', '\0'])
}

/// One log type of one tenant: the unit of work, progress and failure.
struct Part<'a> {
    ctx: &'a RunContext,
    job: &'a Job,
    tenant: &'a Tenant,
    log_type: &'a str,
    index: usize,
    cutoff_ms: i64,
}

impl Part<'_> {
    async fn fetch(&self, client: &mut CpiClient) -> Result<(), String> {
        let (job, name) = (self.job, self.tenant.name.as_str());
        let msg = format!("🔑 Requesting token for {name}…");
        job.with(|p| {
            p.set_current(name, self.log_type);
            p.set_status_msg(msg.clone());
        });
        job.report_part(
            self.index,
            |part| part.status = PartStatus::Running,
            |part, _| json!({"type": "status", "msg": msg, "part": part}),
        );
        if let Err(e) = client.get_token(true).await {
            self.fail(&format!("Couldn't get an OAuth token for {name}."), &e, Step::Token, &client.oauth_url);
            return Ok(());
        }
        let mut files = match client.list_files(self.log_type).await {
            Ok(files) => files,
            Err(e) => {
                self.fail(&format!("Couldn't list log files for {name}."), &e, Step::Api, &client.api_url);
                return Ok(());
            }
        };
        if self.cutoff_ms > 0 {
            files.retain(|f| f.last_modified_ms > self.cutoff_ms);
        }
        let total = i64::try_from(files.len()).unwrap_or(i64::MAX);
        job.with(|p| {
            p.set_total(total);
            p.set_status_msg(format!("{name} · {}: {total} files", self.log_type));
        });
        job.report_part(
            self.index,
            |part| part.files_total = Some(total),
            |part, _| json!({"type": "files_found", "count": total, "tenant": name, "log_type": self.log_type, "part": part}),
        );

        // Tenant ids are checked when a tenant is saved; one that comes from the seed file may not be a plain name.
        if !is_plain_name(&self.tenant.id) {
            let error = CpiError::Local(format!("the tenant id {:?} is not a plain name", self.tenant.id));
            self.fail("This tenant cannot be fetched.", &error, Step::Api, &client.api_url);
            return Ok(());
        }
        let dir = self.ctx.settings.logs_dir.join(&self.tenant.id);
        tokio::fs::create_dir_all(&dir).await.map_err(|e| format!("cannot create {}: {e}", dir.display()))?;

        let fetching = Files {
            part: self,
            client,
            dir,
            total,
            done: AtomicI64::new(0),
            imported: AtomicI64::new(0),
            warnings: AtomicI64::new(0),
        };
        let limit = usize::try_from(self.ctx.settings.fetch_concurrency).unwrap_or(1).max(1);
        stream::iter(files.into_iter().map(Ok::<_, String>))
            .try_for_each_concurrent(limit, |file| fetching.fetch(file))
            .await?;

        let cancelled = job.cancel_requested() && fetching.done.load(SEQ) < total;
        let status = if cancelled { PartStatus::Cancelled } else { PartStatus::Done };
        job.report_part(self.index, |part| part.status = status, |part, _| json!({"type": "part", "part": part}));
        Ok(())
    }

    /// This tenant and log type cannot be fetched; the job goes on with the next part. The UI gets a readable reason,
    /// the log the original error.
    fn fail(&self, what: &str, error: &CpiError, step: Step, url: &str) {
        let msg = format!("{what} {}", describe(error, step, url).text());
        tracing::warn!(target: "cpi", "fetch job {}: {} {}: {error:?}", &self.job.id[..8], self.tenant.id, self.log_type);
        self.job.report_part(
            self.index,
            |part| {
                part.status = PartStatus::Failed;
                part.error.clone_from(&msg);
            },
            |part, _| json!({"type": "tenant_error", "msg": msg, "part": part}),
        );
    }
}

/// The files of one part, downloaded and imported a few at a time.
struct Files<'a> {
    part: &'a Part<'a>,
    client: &'a CpiClient,
    dir: PathBuf,
    total: i64,
    /// Files started (also those skipped), rows imported and warnings of this part.
    done: AtomicI64,
    imported: AtomicI64,
    warnings: AtomicI64,
}

impl Files<'_> {
    /// Downloads one file if it is new or has grown, and imports its new rows.
    async fn fetch(&self, file: RemoteLogFile) -> Result<(), String> {
        let part = self.part;
        let (job, db) = (part.job, &part.ctx.db);
        let (tenant_id, log_type) = (part.tenant.id.as_str(), part.log_type);
        if job.cancel_requested() {
            return Ok(());
        }
        if !is_plain_name(&file.name) {
            job.with(|p| p.set_done(self.done.fetch_add(1, SEQ) + 1));
            self.warn(format!("Skipped file with unsafe name: {:?}", file.name), &file.name);
            self.progress(&file.name, 0);
            return Ok(());
        }
        let dest = self.dir.join(&file.name);
        let (name, size) = (file.name.clone(), file.size);
        let database_error = |e: crate::db::DbError| e.to_string();
        let (tenant, kind) = (tenant_id.to_owned(), log_type.to_owned());
        let (lines, mut recorded_size) = db
            .read({
                let (tenant, kind, name) = (tenant.clone(), kind.clone(), name.clone());
                move |conn| file_imports::get(conn, &tenant, &kind, &name)
            })
            .await
            .map_err(database_error)?;

        // A file imported before sizes were recorded: take the size of the local copy.
        if lines > 0
            && recorded_size == 0
            && let Ok(local) = tokio::fs::metadata(&dest).await
        {
            let local = i64::try_from(local.len()).unwrap_or(i64::MAX);
            let (tenant, kind, name) = (tenant.clone(), kind.clone(), name.clone());
            db.write(move |conn| file_imports::save_size(conn, &tenant, &kind, &name, local))
                .await
                .map_err(database_error)?;
            recorded_size = local;
        }

        let done = self.done.fetch_add(1, SEQ) + 1;
        job.with(|p| {
            p.set_done(done);
            p.set_current_file(&name);
            p.set_status_msg(format!("{} · {log_type}: {name} ({done}/{})", part.tenant.name, self.total));
        });

        // Already fully imported: the size is recorded once a file was read to the end.
        if size > 0 && recorded_size == size {
            self.progress(&name, 0);
            return Ok(());
        }

        let up_to_date = tokio::fs::metadata(&dest).await.is_ok_and(|local| i64::try_from(local.len()) == Ok(size));
        if !up_to_date && let Err(e) = self.client.download(&file, &dest).await {
            self.warn(format!("Download failed for {name}: {e}"), &name);
            self.progress(&name, 0);
            return Ok(());
        }

        // A file that cannot be read completely (a truncated archive, say) keeps the rows committed so far, is not
        // marked as fully imported and is tried again by the next fetch.
        let log_file = LogFile { tenant, log_type: kind, filename: name.clone(), path: dest };
        let new_rows = match import_log_file(db, &part.ctx.stats, log_file, lines, size).await {
            Ok(rows) => rows,
            Err(e) => {
                self.warn(format!("Import failed: {name}: {e}"), &name);
                0
            }
        };
        job.with(|p| p.add_imported(new_rows));
        self.progress(&name, new_rows);
        Ok(())
    }

    fn progress(&self, file: &str, new_rows: i64) {
        self.imported.fetch_add(new_rows, SEQ);
        self.part.job.report_part(
            self.part.index,
            |part| {
                part.files_done = self.done.load(SEQ);
                part.imported = self.imported.load(SEQ);
            },
            |part, imported| {
                json!({
                    "type": "progress", "done": self.done.load(SEQ), "total": self.total, "file": file,
                    "new_rows": new_rows, "imported": imported, "part": part,
                })
            },
        );
    }

    /// A file could not be fetched or imported; the part goes on with the next file.
    fn warn(&self, msg: String, file: &str) {
        self.warnings.fetch_add(1, SEQ);
        self.part.job.report_part(
            self.part.index,
            |part| part.warnings = self.warnings.load(SEQ),
            |part, _| json!({"type": "warn", "msg": msg, "file": file, "part": part}),
        );
    }
}
