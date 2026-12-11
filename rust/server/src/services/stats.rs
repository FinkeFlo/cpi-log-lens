//! Statistics for the Stats page, cached briefly (`backend/app/services/stats.py`).
//!
//! `compute_stats` runs eight aggregations over the whole table; the Stats page and its auto-refresh used to call it
//! on every visit. Results are cached for `STATS_CACHE_SECONDS` and dropped whenever imports, cleanup or clear change
//! the data.

use crate::db::{Database, DbError};
use crate::moment;
use crate::repo::{logs, tenants};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// How many results are kept at once. Keys are `all` and tenants that exist, so the map follows the tenant list; the
/// cap only matters for installations with very many tenants (the oldest result then makes room).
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

/// Holds a key's lock and gives it back when dropped, also when the request is cancelled while it waits or computes:
/// the entry leaves the map once no one else holds it.
struct Flight<'a> {
    cache: &'a StatsCache,
    key: &'a str,
    lock: Option<Arc<tokio::sync::Mutex<()>>>,
}

impl<'a> Flight<'a> {
    fn join(cache: &'a StatsCache, key: &'a str) -> Self {
        let lock = Arc::clone(locked(&cache.locks).entry(key.to_owned()).or_default());
        Self { cache, key, lock: Some(lock) }
    }
}

impl Drop for Flight<'_> {
    fn drop(&mut self) {
        let mut locks = locked(&self.cache.locks);
        drop(self.lock.take());
        if locks.get(self.key).is_some_and(|l| Arc::strong_count(l) == 1) {
            locks.remove(self.key);
        }
    }
}

impl StatsCache {
    /// Forgets every cached result.
    pub fn invalidate(&self) {
        locked(&self.entries).clear();
    }

    fn fresh(&self, key: &str, max_age: Duration) -> Option<Value> {
        locked(&self.entries).get(key).filter(|(at, _)| at.elapsed() < max_age).map(|(_, value)| value.clone())
    }

    fn keep(&self, key: &str, value: &Value) {
        let mut entries = locked(&self.entries);
        if entries.len() >= MAX_ENTRIES && !entries.contains_key(key) {
            let oldest = entries.iter().min_by_key(|(_, (at, _))| *at).map(|(k, _)| k.clone());
            if let Some(oldest) = oldest {
                entries.remove(&oldest);
            }
        }
        entries.insert(key.to_owned(), (Instant::now(), value.clone()));
    }

    /// The statistics of a tenant (all tenants for `None` or `all`). A name that is no tenant is computed (it is
    /// empty) but neither cached nor locked: clients choose these names, so they must not take room.
    pub async fn get(&self, db: &Database, tenant: Option<String>, max_age: Duration) -> Result<Value, DbError> {
        let tenant = tenant.filter(|t| !t.is_empty() && t != "all");
        let key = tenant.clone().unwrap_or_else(|| "all".to_owned());
        if let Some(cached) = self.fresh(&key, max_age) {
            return Ok(cached);
        }
        if let Some(name) = &tenant {
            let name = name.clone();
            if db.read(move |conn| tenants::get(conn, &name)).await?.is_none() {
                return logs::compute_stats(db, tenant, moment::now()).await;
            }
        }
        let flight = Flight::join(self, &key);
        let _turn = match &flight.lock {
            Some(lock) => Some(lock.lock().await),
            None => None,
        };
        if let Some(cached) = self.fresh(&key, max_age) {
            return Ok(cached);
        }
        let result = logs::compute_stats(db, tenant, moment::now()).await?;
        if !max_age.is_zero() {
            self.keep(&key, &result);
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{frontend, owned, seed_logs};
    use serde_json::json;

    async fn tenant(state: &crate::AppState, id: &str) {
        let body = json!({"id": id, "name": id, "api_url": "https://x.example/api/v1", "oauth_url": "https://x.example/t",
            "client_id": "c", "client_secret": "s"});
        let app = crate::router(state.clone());
        crate::test_support::send(&app, "POST", "/api/tenants", Some(body)).await;
    }

    #[tokio::test]
    async fn names_that_are_no_tenant_take_no_room_in_the_cache_or_the_lock_map() {
        let env = frontend();
        let state = env.state(&[]).await;
        let cache = StatsCache::default();
        let long = Duration::from_secs(600);
        for i in 0..(MAX_ENTRIES * 3) {
            let stats = cache.get(&state.db, Some(format!("nobody-{i}")), long).await.unwrap();
            assert_eq!(stats["total"], 0);
        }
        assert!(locked(&cache.entries).is_empty());
        assert!(locked(&cache.locks).is_empty());
        cache.get(&state.db, None, long).await.unwrap();
        assert_eq!(locked(&cache.entries).len(), 1, "`all` is always welcome");
        let off = StatsCache::default();
        off.get(&state.db, None, Duration::ZERO).await.unwrap();
        assert!(locked(&off.entries).is_empty(), "nothing is kept when the cache is off");
    }

    #[tokio::test]
    async fn the_oldest_result_makes_room_when_there_are_very_many_tenants() {
        let env = frontend();
        let state = env.state(&[]).await;
        let cache = StatsCache::default();
        let long = Duration::from_secs(600);
        for i in 0..(MAX_ENTRIES + 5) {
            let id = format!("t{i:03}");
            tenant(&state, &id).await;
            cache.get(&state.db, Some(id), long).await.unwrap();
        }
        assert_eq!(locked(&cache.entries).len(), MAX_ENTRIES);
        assert!(cache.fresh("t000", long).is_none(), "the oldest left");
        assert!(cache.fresh(&format!("t{:03}", MAX_ENTRIES + 4), long).is_some(), "the newest is kept");
        cache.get(&state.db, None, long).await.unwrap();
        assert!(cache.fresh("all", long).is_some(), "a legitimate key is never locked out");
        assert!(locked(&cache.locks).is_empty());
    }

    #[tokio::test]
    async fn a_cancelled_request_gives_its_lock_back() {
        let env = frontend();
        let state = env.state(&[]).await;
        tenant(&state, "a").await;
        let cache = StatsCache::default();
        let long = Duration::from_secs(600);
        // hold the key's lock, so that a second request waits for it, and cancel that request
        let holder = Flight::join(&cache, "a");
        let held = holder.lock.as_ref().unwrap().lock().await;
        let waiting = cache.get(&state.db, Some("a".into()), long);
        assert!(tokio::time::timeout(Duration::from_millis(200), waiting).await.is_err());
        assert_eq!(locked(&cache.locks).len(), 1, "only the holder is left");
        drop(held);
        drop(holder);
        assert!(locked(&cache.locks).is_empty());
        seed_logs(&state.db, owned(&[("a", "2026-01-15 08:00:00", "INFO", None, "l", "m")])).await;
        assert_eq!(cache.get(&state.db, Some("a".into()), long).await.unwrap()["total"], 1);
    }
}
