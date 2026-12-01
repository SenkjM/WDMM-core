//! Byte-range cache for proxy streams.
//!
//! libmpv seeks by discarding its forward demuxer cache and re-requesting the
//! target range over the local proxy. Every such request used to go straight to
//! the driver (cloud API + crypto), so a seek paid the whole upstream chain
//! again. This cache keeps recently read blocks in memory so a second read of
//! the same neighbourhood is served locally, and the seek-target prefetch
//! ([`crate::range_cache_prefetch`]) can fill the blocks before libmpv asks.
//!
//! Blocks are fixed-size (1 MiB) and keyed by `(account, remote path, index)`;
//! the whole cache is bounded by a byte budget and evicts least-recently-used
//! blocks. It is deliberately lossy and non-persistent: content bytes are only
//! a speed-up, never the source of truth.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};

/// Cache block size. 1 MiB keeps a single seek window cheap to refill while
/// still giving mpv's ~1 s readahead a few blocks of headroom.
pub(crate) const CACHE_BLOCK: u64 = 1024 * 1024;

/// Default memory budget for cached content bytes (1 GiB). The settings UI
/// overrides it at startup via [`RangeCache::set_budget`].
pub(crate) const DEFAULT_BUDGET: u64 = 1024 * 1024 * 1024;

/// `(account id, remote path, block index)`.
pub(crate) type CacheKey = (String, String, u64);

#[derive(Default)]
struct Blocks {
    entries: HashMap<CacheKey, Arc<Vec<u8>>>,
    /// LRU order: front = oldest, back = newest.
    order: VecDeque<CacheKey>,
    bytes: u64,
    budget: u64,
    hits: u64,
    misses: u64,
}

#[derive(Debug, Clone, Copy, Default, serde::Serialize)]
pub(crate) struct CacheStats {
    pub bytes: u64,
    pub blocks: u64,
    pub hits: u64,
    pub misses: u64,
    pub budget: u64,
}

pub(crate) struct RangeCache {
    blocks: Mutex<Blocks>,
}

impl RangeCache {
    pub(crate) fn new(budget: u64) -> Self {
        Self {
            blocks: Mutex::new(Blocks {
                budget,
                ..Blocks::default()
            }),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Blocks> {
        self.blocks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Cached block, or `None` on a miss. Counts hit/miss statistics.
    pub(crate) fn get(&self, key: &CacheKey) -> Option<Arc<Vec<u8>>> {
        let mut blocks = self.lock();
        let Some(data) = blocks.entries.get(key).cloned() else {
            blocks.misses += 1;
            return None;
        };
        blocks.hits += 1;
        if let Some(pos) = blocks.order.iter().position(|k| k == key) {
            if let Some(k) = blocks.order.remove(pos) {
                blocks.order.push_back(k);
            }
        }
        Some(data)
    }

    /// Whether the block exists, without touching hit/miss counters.
    pub(crate) fn peek(&self, key: &CacheKey) -> bool {
        self.lock().entries.contains_key(key)
    }

    pub(crate) fn put(&self, key: CacheKey, data: Arc<Vec<u8>>) {
        let mut blocks = self.lock();
        if let Some(old) = blocks.entries.insert(key.clone(), Arc::clone(&data)) {
            blocks.bytes = blocks.bytes.saturating_sub(old.len() as u64);
            if let Some(pos) = blocks.order.iter().position(|k| k == &key) {
                blocks.order.remove(pos);
            }
        }
        blocks.order.push_back(key);
        blocks.bytes += data.len() as u64;
        while blocks.bytes > blocks.budget {
            let Some(oldest) = blocks.order.pop_front() else {
                break;
            };
            if let Some(old) = blocks.entries.remove(&oldest) {
                blocks.bytes = blocks.bytes.saturating_sub(old.len() as u64);
            }
        }
    }

    /// Changes the byte budget and evicts down to it immediately.
    pub(crate) fn set_budget(&self, budget: u64) {
        let mut blocks = self.lock();
        blocks.budget = budget;
        while blocks.bytes > blocks.budget {
            let Some(oldest) = blocks.order.pop_front() else {
                break;
            };
            if let Some(old) = blocks.entries.remove(&oldest) {
                blocks.bytes = blocks.bytes.saturating_sub(old.len() as u64);
            }
        }
    }

    pub(crate) fn clear(&self) {
        let mut blocks = self.lock();
        blocks.entries.clear();
        blocks.order.clear();
        blocks.bytes = 0;
    }

    pub(crate) fn clear_account(&self, account_id: &str) {
        let mut blocks = self.lock();
        let stale: Vec<CacheKey> = blocks
            .entries
            .keys()
            .filter(|(account, _, _)| account == account_id)
            .cloned()
            .collect();
        for key in stale {
            if let Some(data) = blocks.entries.remove(&key) {
                blocks.bytes = blocks.bytes.saturating_sub(data.len() as u64);
            }
        }
        blocks
            .order
            .retain(|(account, _, _)| account != account_id);
    }

    pub(crate) fn stats(&self) -> CacheStats {
        let blocks = self.lock();
        CacheStats {
            bytes: blocks.bytes,
            blocks: blocks.entries.len() as u64,
            hits: blocks.hits,
            misses: blocks.misses,
            budget: blocks.budget,
        }
    }
}

/// Process-wide cache shared by every proxy stream.
pub(crate) fn cache() -> &'static RangeCache {
    static CACHE: OnceLock<RangeCache> = OnceLock::new();
    CACHE.get_or_init(|| RangeCache::new(DEFAULT_BUDGET))
}

/// Inclusive byte bounds of block [index] inside a [size]-byte file.
pub(crate) fn block_bounds(index: u64, size: u64) -> (u64, u64) {
    let start = index.saturating_mul(CACHE_BLOCK);
    let end = start.saturating_add(CACHE_BLOCK - 1).min(size.saturating_sub(1));
    (start, end)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(account: &str, path: &str, index: u64) -> CacheKey {
        (account.into(), path.into(), index)
    }

    #[test]
    fn stores_and_returns_blocks() {
        let cache = RangeCache::new(1024 * 1024);
        let data = Arc::new(vec![7u8; 16]);
        cache.put(key("a", "/f", 0), Arc::clone(&data));
        assert_eq!(cache.get(&key("a", "/f", 0)).map(|d| d.len()), Some(16));
        assert_eq!(cache.stats().hits, 1);
        assert_eq!(cache.stats().misses, 0);
        assert_eq!(cache.stats().bytes, 16);
        assert!(cache.get(&key("a", "/f", 1)).is_none());
        assert_eq!(cache.stats().misses, 1);
    }

    #[test]
    fn evicts_least_recently_used_blocks_to_stay_inside_budget() {
        // Three 16-byte blocks fit exactly; inserting a fourth evicts the
        // least recently used one.
        let cache = RangeCache::new(48);
        for index in 0..3u64 {
            cache.put(key("a", "/f", index), Arc::new(vec![index as u8; 16]));
        }
        // Touch block 0 so it becomes the newest, then insert block 3: the
        // oldest untouched block (1) must be evicted first.
        assert!(cache.get(&key("a", "/f", 0)).is_some());
        cache.put(key("a", "/f", 3), Arc::new(vec![3u8; 16]));
        assert!(cache.peek(&key("a", "/f", 0)), "touched block survives");
        assert!(cache.peek(&key("a", "/f", 3)), "new block present");
        assert!(!cache.peek(&key("a", "/f", 1)), "oldest untouched evicted");
        assert!(cache.peek(&key("a", "/f", 2)), "newer block survives");
        assert!(cache.stats().bytes <= 48);
    }

    #[test]
    fn clear_account_drops_only_that_account() {
        let cache = RangeCache::new(1024);
        cache.put(key("a", "/f", 0), Arc::new(vec![1; 8]));
        cache.put(key("b", "/f", 0), Arc::new(vec![2; 8]));
        cache.clear_account("a");
        assert!(!cache.peek(&key("a", "/f", 0)));
        assert!(cache.peek(&key("b", "/f", 0)));
        assert_eq!(cache.stats().bytes, 8);
    }

    #[test]
    fn set_budget_evicts_immediately() {
        let cache = RangeCache::new(1024);
        for index in 0..4u64 {
            cache.put(key("a", "/f", index), Arc::new(vec![index as u8; 16]));
        }
        assert_eq!(cache.stats().bytes, 64);
        cache.set_budget(32);
        assert_eq!(cache.stats().budget, 32);
        assert!(cache.stats().bytes <= 32, "evicted down to the new budget");
        assert!(cache.peek(&key("a", "/f", 3)), "newest blocks survive");
    }

    #[test]
    fn block_bounds_are_clamped_to_the_file_size() {
        assert_eq!(block_bounds(0, 100), (0, 99));
        assert_eq!(
            block_bounds(1, 2 * CACHE_BLOCK + 5),
            (CACHE_BLOCK, 2 * CACHE_BLOCK - 1)
        );
        assert_eq!(
            block_bounds(2, 2 * CACHE_BLOCK + 5),
            (2 * CACHE_BLOCK, 2 * CACHE_BLOCK + 4)
        );
    }
}
