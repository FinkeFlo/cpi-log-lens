//! Statistics for the Stats page, cached briefly (`backend/app/services/stats.py`).
//!
//! `compute_stats` runs eight aggregations over the whole table; the Stats page and its auto-refresh used to call it
//! on every visit. Results are cached for `STATS_CACHE_SECONDS` and dropped whenever imports, cleanup or clear change
//! the data.

use crate::db::{Database, DbError};
use crate::moment;
use crate::repo::logs;
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

#[derive(Debug, Default)]
pub struct StatsCache {
    entries: Mutex<HashMap<String, (Instant, Value)>>,
    /// One lock per key: concurrent requests for it share one computation (single flight).
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

fn locked<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl StatsCache {
    /// Forgets every cached result.
    pub fn invalidate(&self) {
        locked(&self.entries).clear();
    }

    fn fresh(&self, key: &str, max_age: Duration) -> Option<Value> {
        locked(&self.entries).get(key).filter(|(at, _)| at.elapsed() < max_age).map(|(_, value)| value.clone())
    }

    /// The statistics of a tenant (all tenants for `None` or `all`).
    pub async fn get(&self, db: &Database, tenant: Option<String>, max_age: Duration) -> Result<Value, DbError> {
        let key = tenant.clone().filter(|t| !t.is_empty()).unwrap_or_else(|| "all".to_owned());
        if let Some(cached) = self.fresh(&key, max_age) {
            return Ok(cached);
        }
        let lock = Arc::clone(locked(&self.locks).entry(key.clone()).or_default());
        let _flight = lock.lock().await;
        if let Some(cached) = self.fresh(&key, max_age) {
            return Ok(cached);
        }
        let result = logs::compute_stats(db, tenant, moment::now()).await?;
        locked(&self.entries).insert(key, (Instant::now(), result.clone()));
        Ok(result)
    }
}
