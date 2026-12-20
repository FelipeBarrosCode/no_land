//! Repository-key-bound point/batch reads with a bounded operation-local cache.
use super::*;
use std::collections::VecDeque;

const CACHE_ENTRIES: usize = 4096;
pub(super) const PREFETCH_HASHES: usize = 256;

#[cfg(test)]
mod tests;

#[derive(Default)]
struct HintCache {
    entries: HashMap<String, Option<PackIndexEntry>>,
    order: VecDeque<String>,
}

impl HintCache {
    fn evict_if_full(&mut self) {
        if self.entries.len() >= CACHE_ENTRIES {
            let old = self
                .order
                .pop_front()
                .expect("a full hint cache has an eviction candidate");
            self.entries.remove(&old);
        }
    }

    fn remember(&mut self, hash: &str, entry: Option<PackIndexEntry>) -> Option<PackIndexEntry> {
        // Another reader may have filled this hash while SQLite was unlocked.
        if let Some(cached) = self.entries.get(hash) {
            return cached.clone();
        }
        self.evict_if_full();
        self.order.push_back(hash.into());
        self.entries.insert(hash.into(), entry.clone());
        entry
    }
}

pub(super) struct ScopedIndex {
    db: noland_state_db::StateDb,
    binding: String,
    key: MasterKey,
    observed_at: chrono::DateTime<Utc>,
    cache: parking_lot::Mutex<HintCache>,
    #[cfg(test)]
    batch_reads: std::sync::atomic::AtomicUsize,
}

impl ScopedIndex {
    #[cfg(test)]
    pub(super) fn cached_entries(&self) -> usize {
        self.cache.lock().entries.len()
    }
    pub(super) fn new(
        db: noland_state_db::StateDb,
        binding: String,
        key: MasterKey,
        observed_at: chrono::DateTime<Utc>,
    ) -> Self {
        Self {
            db,
            binding,
            key,
            observed_at,
            cache: parking_lot::Mutex::default(),
            #[cfg(test)]
            batch_reads: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    pub(super) fn get(&self, hash: &str) -> Result<Option<PackIndexEntry>> {
        if let Some(entry) = self.cache.lock().entries.get(hash) {
            return Ok(entry.clone());
        }
        // Neither SQLite nor receipt authentication holds the cache mutex.
        let entry = self.read(&[hash])?.remove(hash);
        Ok(self.cache.lock().remember(hash, entry))
    }

    /// The ordered streaming consumer owns one window through any
    /// plan flush. Across windows its seen set already covers hits and misses.
    /// Do not duplicate these entries in the parallel point-lookup cache.
    pub(super) fn window(&self, mut hashes: Vec<&str>) -> Result<HashMap<String, PackIndexEntry>> {
        if hashes.len() > PREFETCH_HASHES {
            return Err(StateError::Invalid(format!(
                "scoped index window exceeds {PREFETCH_HASHES} hashes"
            )));
        }
        hashes.sort_unstable();
        hashes.dedup();
        self.read(&hashes)
    }

    fn read(&self, hashes: &[&str]) -> Result<HashMap<String, PackIndexEntry>> {
        if hashes.is_empty() {
            return Ok(HashMap::new());
        }
        #[cfg(test)]
        self.batch_reads
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        read_entries(&self.db, &self.binding, &self.key, self.observed_at, hashes)
    }
}

pub(super) fn read_entries(
    db: &noland_state_db::StateDb,
    binding: &str,
    key: &MasterKey,
    now: chrono::DateTime<Utc>,
    hashes: &[&str],
) -> Result<HashMap<String, PackIndexEntry>> {
    let mut output = HashMap::new();
    for row in db.remote_content_for_hashes(binding, ContentObjectKind::Chunk, hashes)? {
        if row.state != RemoteContentState::Present || !row.is_fresh_at(now) {
            continue;
        }
        if let Some(entry) = row
            .etag
            .as_deref()
            .and_then(|payload| cache::read_index_receipt(key, binding, payload))
        {
            if entry.chunk_hash == row.content_hash
                && row.remote_path == pack_key(&entry.pack_id)
                && row.size == Some(u64::from(entry.plaintext_len))
            {
                output.insert(row.content_hash, entry);
            }
        }
    }
    Ok(output)
}
