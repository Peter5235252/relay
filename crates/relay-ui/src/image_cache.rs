//! A byte-bounded least-recently-used cache for decoded transcript images.

use std::collections::HashMap;
use std::hash::Hash;

/// Total decoded bytes the transcript keeps in memory for images.
pub(crate) const IMAGE_CACHE_BYTES: usize = 64 * 1024 * 1024;

struct Entry<V> {
    value: V,
    bytes: usize,
    last_used: u64,
}

/// Maps keys to values with a size, evicting the least recently used entries
/// once the total size passes the budget. The entry just inserted always
/// survives, even when it alone is larger than the budget.
pub(crate) struct BoundedCache<K, V> {
    entries: HashMap<K, Entry<V>>,
    total: usize,
    budget: usize,
    clock: u64,
}

impl<K: Hash + Eq + Clone, V: Clone> BoundedCache<K, V> {
    pub(crate) fn new(budget: usize) -> Self {
        Self {
            entries: HashMap::new(),
            total: 0,
            budget,
            clock: 0,
        }
    }

    /// Look a value up and mark it most recently used.
    pub(crate) fn get(&mut self, key: &K) -> Option<V> {
        self.clock += 1;
        let clock = self.clock;
        self.entries.get_mut(key).map(|entry| {
            entry.last_used = clock;
            entry.value.clone()
        })
    }

    /// Insert a value of `bytes` size. Returns the values evicted to stay
    /// within the budget (including a replaced value under the same key).
    pub(crate) fn insert(&mut self, key: K, value: V, bytes: usize) -> Vec<V> {
        self.clock += 1;
        let mut evicted = Vec::new();
        if let Some(old) = self.entries.remove(&key) {
            self.total -= old.bytes;
            evicted.push(old.value);
        }
        self.total += bytes;
        self.entries.insert(
            key.clone(),
            Entry {
                value,
                bytes,
                last_used: self.clock,
            },
        );
        while self.total > self.budget && self.entries.len() > 1 {
            let oldest = self
                .entries
                .iter()
                .filter(|(candidate, _)| **candidate != key)
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(candidate, _)| candidate.clone());
            let Some(oldest) = oldest else { break };
            if let Some(entry) = self.entries.remove(&oldest) {
                self.total -= entry.bytes;
                evicted.push(entry.value);
            }
        }
        evicted
    }

    /// Drop everything, returning the values so callers can release them.
    pub(crate) fn drain(&mut self) -> Vec<V> {
        self.total = 0;
        self.entries.drain().map(|(_, entry)| entry.value).collect()
    }

    #[cfg(test)]
    pub(crate) fn total_bytes(&self) -> usize {
        self.total
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stays_within_budget_by_evicting_the_oldest() {
        let mut cache = BoundedCache::new(100);
        assert!(cache.insert("a", 1, 40).is_empty());
        assert!(cache.insert("b", 2, 40).is_empty());
        assert_eq!(cache.insert("c", 3, 40), vec![1]);
        assert_eq!(cache.total_bytes(), 80);
        assert_eq!(cache.get(&"a"), None);
        assert_eq!(cache.get(&"b"), Some(2));
    }

    #[test]
    fn reading_refreshes_recency() {
        let mut cache = BoundedCache::new(100);
        cache.insert("a", 1, 40);
        cache.insert("b", 2, 40);
        assert_eq!(cache.get(&"a"), Some(1));
        assert_eq!(cache.insert("c", 3, 40), vec![2]);
        assert_eq!(cache.get(&"a"), Some(1));
    }

    #[test]
    fn an_oversized_entry_is_kept_alone() {
        let mut cache = BoundedCache::new(100);
        cache.insert("a", 1, 40);
        let evicted = cache.insert("big", 9, 500);
        assert_eq!(evicted, vec![1]);
        assert_eq!(cache.len(), 1);
        assert_eq!(cache.get(&"big"), Some(9));
        assert_eq!(cache.total_bytes(), 500);
    }

    #[test]
    fn replacing_a_key_adjusts_the_total() {
        let mut cache = BoundedCache::new(100);
        cache.insert("a", 1, 40);
        assert_eq!(cache.insert("a", 2, 10), vec![1]);
        assert_eq!(cache.total_bytes(), 10);
        assert_eq!(cache.drain(), vec![2]);
        assert_eq!(cache.total_bytes(), 0);
    }
}
