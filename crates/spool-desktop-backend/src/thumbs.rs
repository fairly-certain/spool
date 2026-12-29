//! Generic thumbnail metadata cache decoupled from any GPU/UI image type.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::SystemTime;

use spool_protocol::{JobRecord, MediaRecord};

/// Backend-agnostic thumbnail decoder supplied by the UI host crate.
pub trait ThumbDecoder: Send + Sync + 'static {
    /// Decoded image handle type stored in [`StoreSnapshot`](crate::StoreSnapshot) thumbnails.
    type Image: Clone + Send + Sync + 'static;

    /// Decodes a thumbnail file from `path`, returning `None` if decoding is skipped or fails.
    fn decode(&self, path: &Path) -> Option<Self::Image>;

    /// Releases any host-side cache entry for an invalidated or evicted thumbnail handle.
    fn evict(&self, _image: &Self::Image) {}
}

struct ThumbEntry<Img> {
    mtime: Option<SystemTime>,
    len: u64,
    image: Option<Img>,
}

/// Tracks thumbnail file metadata (`mtime`, byte length) and caches decoded handles.
pub struct ThumbCache<D: ThumbDecoder> {
    entries: HashMap<String, ThumbEntry<D::Image>>,
    snapshot: Arc<HashMap<String, D::Image>>,
}

impl<D: ThumbDecoder> std::fmt::Debug for ThumbCache<D> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ThumbCache")
            .field("entry_count", &self.entries.len())
            .finish_non_exhaustive()
    }
}

impl<D: ThumbDecoder> Default for ThumbCache<D> {
    fn default() -> Self {
        Self::new()
    }
}

impl<D: ThumbDecoder> ThumbCache<D> {
    /// Creates an empty thumbnail cache.
    #[must_use]
    pub fn new() -> Self {
        Self {
            entries: HashMap::new(),
            snapshot: Arc::new(HashMap::new()),
        }
    }

    /// Synchronises cached thumbnails against active `jobs` and `media` records.
    pub fn sync(
        &mut self,
        jobs: &[JobRecord],
        media: &[MediaRecord],
        decoder: &D,
        recheck_existing: bool,
    ) -> Arc<HashMap<String, D::Image>> {
        let mut active_paths: HashSet<&str> = HashSet::new();
        let mut dirty = false;

        for path in jobs
            .iter()
            .filter_map(|j| j.thumbnail_path.as_deref())
            .chain(media.iter().filter_map(|m| m.thumbnail_path.as_deref()))
        {
            if !active_paths.insert(path) {
                continue;
            }
            if !recheck_existing && self.entries.contains_key(path) {
                continue;
            }
            let stamp = std::fs::metadata(path)
                .ok()
                .map(|m| (m.modified().ok(), m.len()));
            let (mtime, len) = stamp.unwrap_or((None, 0));

            if let Some(existing) = self.entries.get(path)
                && existing.mtime == mtime
                && existing.len == len
            {
                continue;
            }

            // Invalidate previous host handle when file metadata changed or vanished.
            if let Some(prev) = self.entries.remove(path)
                && let Some(old_img) = prev.image
            {
                decoder.evict(&old_img);
                dirty = true;
            }

            let image = if len > 0 {
                decoder.decode(Path::new(path))
            } else {
                None
            };
            if image.is_some() {
                dirty = true;
            }
            self.entries
                .insert(path.to_owned(), ThumbEntry { mtime, len, image });
        }

        let before_len = self.entries.len();
        self.entries.retain(|path, entry| {
            let keep = active_paths.contains(path.as_str());
            if !keep && let Some(ref old_img) = entry.image {
                decoder.evict(old_img);
                dirty = true;
            }
            keep
        });
        if self.entries.len() != before_len {
            dirty = true;
        }

        if dirty {
            let next: HashMap<String, D::Image> = self
                .entries
                .iter()
                .filter_map(|(k, v)| v.image.as_ref().map(|img| (k.clone(), img.clone())))
                .collect();
            self.snapshot = Arc::new(next);
        }
        Arc::clone(&self.snapshot)
    }
}
