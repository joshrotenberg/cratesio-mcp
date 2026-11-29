//! In-memory cache for crate version and dependency lookups.
//!
//! Exists because of the rate limiter, not because of network latency.
//! [`crate::client::CratesIoClient::throttle`] holds a mutex across its sleep,
//! so every outbound crates.io call waits the full `--rate-limit-ms` gap behind
//! the previous one. A walk like `get_dependency_tree` therefore costs about one
//! second per call no matter how fast crates.io answers, and the only way to
//! make a deep walk fit inside a request timeout is to not make the call.
//!
//! The hosted instance serves repeated queries for the same popular crates, so a
//! warm cache turns a walk that would be truncated into a complete tree.

use std::collections::HashMap;
use std::hash::Hash;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::RwLock;

use crate::client::types::Dependency;

/// A cached value with its insertion and last-access timestamps.
struct Entry<V> {
    value: V,
    fetched_at: Instant,
    /// Tracks last access for LRU eviction.
    last_accessed: Instant,
}

/// A map with TTL expiry and LRU eviction at a fixed capacity.
struct TtlLru<K, V> {
    entries: RwLock<HashMap<K, Entry<V>>>,
    max_entries: usize,
    ttl: Duration,
}

impl<K: Eq + Hash + Clone, V: Clone> TtlLru<K, V> {
    fn new(max_entries: usize, ttl: Duration) -> Self {
        Self {
            entries: RwLock::new(HashMap::new()),
            max_entries,
            ttl,
        }
    }

    /// Get a value, if present and not expired. Expired entries are dropped.
    async fn get(&self, key: &K) -> Option<V> {
        let mut entries = self.entries.write().await;
        let entry = entries.get_mut(key)?;
        if entry.fetched_at.elapsed() > self.ttl {
            entries.remove(key);
            return None;
        }
        entry.last_accessed = Instant::now();
        Some(entry.value.clone())
    }

    /// Insert a value, evicting expired entries and then the least recently
    /// used one if the map is at capacity.
    async fn insert(&self, key: K, value: V) {
        if self.max_entries == 0 {
            return;
        }
        let mut entries = self.entries.write().await;

        entries.retain(|_, v| v.fetched_at.elapsed() <= self.ttl);

        if entries.len() >= self.max_entries
            && !entries.contains_key(&key)
            && let Some(lru_key) = entries
                .iter()
                .min_by_key(|(_, v)| v.last_accessed)
                .map(|(k, _)| k.clone())
        {
            entries.remove(&lru_key);
        }

        let now = Instant::now();
        entries.insert(
            key,
            Entry {
                value,
                fetched_at: now,
                last_accessed: now,
            },
        );
    }

    /// Number of entries currently held, including any not yet expired-out.
    async fn len(&self) -> usize {
        self.entries.read().await.len()
    }
}

/// Cache for the two crates.io lookups a dependency walk repeats: resolving a
/// crate's latest version, and reading a version's dependency list.
///
/// The two maps are capped and expired independently but share the configured
/// capacity and TTL.
pub struct DepsCache {
    /// `crate name` -> latest version.
    versions: TtlLru<String, String>,
    /// `(crate name, version)` -> that version's dependencies.
    deps: TtlLru<(String, String), Arc<Vec<Dependency>>>,
}

impl DepsCache {
    /// Create a cache holding at most `max_entries` of each kind, expiring
    /// entries after `ttl`.
    ///
    /// A `max_entries` of 0 disables caching: every insert is dropped and every
    /// lookup misses.
    pub fn new(max_entries: usize, ttl: Duration) -> Self {
        Self {
            versions: TtlLru::new(max_entries, ttl),
            deps: TtlLru::new(max_entries, ttl),
        }
    }

    /// Get a cached latest version for `name`.
    pub async fn get_version(&self, name: &str) -> Option<String> {
        self.versions.get(&name.to_string()).await
    }

    /// Cache the latest version for `name`.
    pub async fn insert_version(&self, name: &str, version: &str) {
        self.versions
            .insert(name.to_string(), version.to_string())
            .await;
    }

    /// Get a cached dependency list for an exact crate version.
    pub async fn get_deps(&self, name: &str, version: &str) -> Option<Arc<Vec<Dependency>>> {
        self.deps
            .get(&(name.to_string(), version.to_string()))
            .await
    }

    /// Cache the dependency list for an exact crate version.
    pub async fn insert_deps(&self, name: &str, version: &str, deps: Arc<Vec<Dependency>>) {
        self.deps
            .insert((name.to_string(), version.to_string()), deps)
            .await;
    }

    /// Entry counts as `(versions, dependency lists)`, for tests and logging.
    pub async fn len(&self) -> (usize, usize) {
        (self.versions.len().await, self.deps.len().await)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dep(name: &str) -> Dependency {
        Dependency {
            crate_id: name.to_string(),
            req: "^1".to_string(),
            kind: "normal".to_string(),
            optional: false,
            version_id: 0,
        }
    }

    #[tokio::test]
    async fn version_round_trips() {
        let cache = DepsCache::new(10, Duration::from_secs(60));
        assert_eq!(cache.get_version("serde").await, None);
        cache.insert_version("serde", "1.0.229").await;
        assert_eq!(cache.get_version("serde").await.as_deref(), Some("1.0.229"));
    }

    #[tokio::test]
    async fn deps_round_trip_and_key_on_version() {
        let cache = DepsCache::new(10, Duration::from_secs(60));
        cache
            .insert_deps("tokio", "1.54.1", Arc::new(vec![dep("bytes")]))
            .await;

        let hit = cache.get_deps("tokio", "1.54.1").await.expect("cached");
        assert_eq!(hit.len(), 1);
        assert_eq!(hit[0].crate_id, "bytes");

        // A different version of the same crate is a separate entry.
        assert!(cache.get_deps("tokio", "1.0.0").await.is_none());
    }

    #[tokio::test]
    async fn expires_after_ttl() {
        let cache = DepsCache::new(10, Duration::from_millis(0));
        cache.insert_version("serde", "1.0.229").await;
        cache
            .insert_deps("serde", "1.0.229", Arc::new(vec![dep("serde_derive")]))
            .await;

        tokio::time::sleep(Duration::from_millis(5)).await;

        assert_eq!(cache.get_version("serde").await, None);
        assert!(cache.get_deps("serde", "1.0.229").await.is_none());
    }

    #[tokio::test]
    async fn evicts_least_recently_used_at_capacity() {
        let cache = DepsCache::new(2, Duration::from_secs(60));
        cache.insert_version("a", "1").await;
        cache.insert_version("b", "1").await;

        // Touch "a" so "b" becomes the least recently used.
        assert_eq!(cache.get_version("a").await.as_deref(), Some("1"));

        cache.insert_version("c", "1").await;

        assert_eq!(cache.get_version("a").await.as_deref(), Some("1"));
        assert_eq!(cache.get_version("c").await.as_deref(), Some("1"));
        assert_eq!(cache.get_version("b").await, None);
        assert_eq!(cache.len().await.0, 2);
    }

    #[tokio::test]
    async fn zero_capacity_disables_the_cache() {
        let cache = DepsCache::new(0, Duration::from_secs(60));
        cache.insert_version("serde", "1.0.229").await;
        cache
            .insert_deps("serde", "1.0.229", Arc::new(vec![dep("serde_derive")]))
            .await;

        assert_eq!(cache.get_version("serde").await, None);
        assert!(cache.get_deps("serde", "1.0.229").await.is_none());
        assert_eq!(cache.len().await, (0, 0));
    }

    #[tokio::test]
    async fn the_two_maps_are_independent() {
        let cache = DepsCache::new(10, Duration::from_secs(60));
        cache.insert_version("serde", "1.0.229").await;
        assert_eq!(cache.len().await, (1, 0));
        cache
            .insert_deps("serde", "1.0.229", Arc::new(Vec::new()))
            .await;
        assert_eq!(cache.len().await, (1, 1));
    }
}
