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

/// How many tenants' results are kept at once. Every `?tenant=` value is a key, including ones that name no tenant, so
/// the map must not grow with what clients send.
const MAX_ENTRIES: usize = 64;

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
        let outcome = self.compute(&lock, db, tenant, &key, max_age).await;
        // The lock is only needed while someone computes or waits: drop it when no one else holds it.
        let mut locks = locked(&self.locks);
        drop(lock);
        if locks.get(&key).is_some_and(|l| Arc::strong_count(l) == 1) {
            locks.remove(&key);
        }
        outcome
    }

    async fn compute(
        &self,
        lock: &tokio::sync::Mutex<()>,
        db: &Database,
        tenant: Option<String>,
        key: &str,
        max_age: Duration,
    ) -> Result<Value, DbError> {
        let _flight = lock.lock().await;
        if let Some(cached) = self.fresh(key, max_age) {
            return Ok(cached);
        }
        let result = logs::compute_stats(db, tenant, moment::now()).await?;
        if !max_age.is_zero() {
            let mut entries = locked(&self.entries);
            if entries.len() >= MAX_ENTRIES {
                entries.retain(|_, (at, _)| at.elapsed() < max_age);
            }
            if entries.len() < MAX_ENTRIES || entries.contains_key(key) {
                entries.insert(key.to_owned(), (Instant::now(), result.clone()));
            }
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::frontend;

    #[tokio::test]
    async fn the_cache_and_its_locks_do_not_grow_with_what_clients_ask_for() {
        let env = frontend();
        let state = env.state(&[]).await;
        let cache = StatsCache::default();
        let long = Duration::from_secs(600);
        for i in 0..(MAX_ENTRIES * 3) {
            cache.get(&state.db, Some(format!("nobody-{i}")), long).await.unwrap();
        }
        assert_eq!(locked(&cache.entries).len(), MAX_ENTRIES);
        assert!(locked(&cache.locks).is_empty(), "a lock lives only while a request computes");
        // what is cached stays served; an uncached key is computed each time
        assert!(cache.fresh("nobody-0", long).is_some());
        assert!(cache.fresh(&format!("nobody-{}", MAX_ENTRIES * 2), long).is_none());
        // nothing is kept when the cache is off
        let off = StatsCache::default();
        off.get(&state.db, None, Duration::ZERO).await.unwrap();
        assert!(locked(&off.entries).is_empty());
    }
}
