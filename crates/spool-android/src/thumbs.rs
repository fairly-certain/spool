//! Bounded in-memory LRU cache for decoded `rune::Image` thumbnails.

use std::collections::{HashMap, VecDeque};

use rune::Image;
use spool_protocol::{JobId, MediaId};

/// Maximum number of decoded thumbnail images retained in memory.
pub(crate) const THUMBNAIL_CACHE_CAPACITY: usize = 48;

/// Cache key for a library media item's server-proxied thumbnail.
#[must_use]
pub(crate) fn media_thumb_key(id: MediaId) -> String {
    format!("media:{id}")
}

/// Cache key for a queue job's server-proxied thumbnail.
#[must_use]
pub(crate) fn job_thumb_key(id: JobId) -> String {
    format!("job:{id}")
}

/// Cache key for a remote probe preview thumbnail URL.
#[must_use]
pub(crate) fn remote_thumb_key(url: &str) -> String {
    format!("url:{url}")
}

/// Bounded least-recently-used cache storing decoded thumbnail [`Image`] handles.
#[derive(Debug)]
pub(crate) struct ThumbnailCache {
    capacity: usize,
    entries: HashMap<String, Image>,
    /// Eviction queue ordered from least-recently-used (front) to most-recently-used (back).
    order: VecDeque<String>,
}

impl Default for ThumbnailCache {
    fn default() -> Self {
        Self::new(THUMBNAIL_CACHE_CAPACITY)
    }
}

impl ThumbnailCache {
    /// Creates an empty cache that retains at most `capacity` entries.
    #[must_use]
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            entries: HashMap::with_capacity(capacity.min(THUMBNAIL_CACHE_CAPACITY)),
            order: VecDeque::with_capacity(capacity.min(THUMBNAIL_CACHE_CAPACITY)),
        }
    }

    /// Returns the maximum number of entries retained before evicting least-recently-used items.
    #[cfg(test)]
    #[must_use]
    pub(crate) const fn capacity(&self) -> usize {
        self.capacity
    }

    /// Returns the number of cached thumbnail entries.
    #[cfg(test)]
    #[must_use]
    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` when `key` is currently present without altering recency order.
    #[must_use]
    pub(crate) fn contains(&self, key: &str) -> bool {
        self.entries.contains_key(key)
    }

    /// Looks up a cached thumbnail without mutating recency order (suitable for `view()`).
    #[must_use]
    pub(crate) fn peek(&self, key: &str) -> Option<&Image> {
        self.entries.get(key)
    }

    /// Looks up a cached thumbnail and promotes it to most-recently-used.
    #[cfg(test)]
    pub(crate) fn get(&mut self, key: &str) -> Option<&Image> {
        if !self.entries.contains_key(key) {
            return None;
        }
        self.promote(key);
        self.entries.get(key)
    }

    /// Promotes `key` to most-recently-used if currently present in the cache.
    pub(crate) fn touch(&mut self, key: &str) {
        if self.entries.contains_key(key) {
            self.promote(key);
        }
    }

    /// Inserts or updates `key`, promoting it to most-recently-used and evicting LRU entries
    /// once the cache exceeds `capacity`.
    pub(crate) fn insert(&mut self, key: String, image: Image) {
        if self.capacity == 0 {
            return;
        }
        if self.entries.contains_key(&key) {
            self.promote(&key);
            self.entries.insert(key, image);
            return;
        }
        while self.entries.len() >= self.capacity {
            let Some(evicted) = self.order.pop_front() else {
                break;
            };
            drop(self.entries.remove(&evicted));
        }
        self.order.push_back(key.clone());
        self.entries.insert(key, image);
    }

    /// Removes `key` from the cache if present.
    pub(crate) fn remove(&mut self, key: &str) -> Option<Image> {
        let removed = self.entries.remove(key)?;
        if let Some(pos) = self.order.iter().position(|k| k == key) {
            drop(self.order.remove(pos));
        }
        Some(removed)
    }

    /// Evicts all cached thumbnails.
    pub(crate) fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }

    fn promote(&mut self, key: &str) {
        if self.order.back().is_some_and(|back| back == key) {
            return;
        }
        if let Some(pos) = self.order.iter().position(|k| k == key)
            && let Some(moved) = self.order.remove(pos)
        {
            self.order.push_back(moved);
        }
    }
}
