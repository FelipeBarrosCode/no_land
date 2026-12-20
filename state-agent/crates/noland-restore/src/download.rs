use std::collections::{BTreeMap, BTreeSet};
use std::future::{poll_fn, Future};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::{Duration, SystemTime};

use noland_crypto::MasterKey;
use noland_pack::{extract_chunk, PackIndexEntry};
use noland_state_core::pack_key as remote_pack_key;
use noland_state_core::{ContentObjectKind, Result, StateError, SyncDirection, SyncJournalEntry};
use noland_state_db::StateDb;
use noland_storage::{DownloadObserver, RemoteKey, SharedStorageProvider};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{RestorePlan, RestorePriority, RestoreTarget};

pub const DEFAULT_MAX_PARALLEL_PACK_DOWNLOADS: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackCacheGcOptions {
    pub max_bytes: u64,
    pub max_packs: usize,
    pub min_unused_age: Duration,
    /// Pack IDs currently used by callers that are not represented by a staged hard link.
    pub protected_pack_ids: BTreeSet<String>,
}

impl PackCacheGcOptions {
    pub fn new(max_bytes: u64, max_packs: usize) -> Self {
        Self {
            max_bytes,
            max_packs,
            min_unused_age: Duration::ZERO,
            protected_pack_ids: BTreeSet::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PackCacheGcReport {
    pub bytes_before: u64,
    pub bytes_after: u64,
    pub packs_before: usize,
    pub packs_after: usize,
    pub packs_pruned: usize,
    pub markers_pruned: usize,
}

#[derive(Debug)]
struct CachedPack {
    path: PathBuf,
    marker: PathBuf,
    pack_id: String,
    bytes: u64,
    last_used: SystemTime,
    in_use: bool,
}

/// Prunes the provider-neutral local restore pack cache to byte and pack-count budgets.
///
/// Packs are removed least-recently-used first. Verification marker modification times are
/// the access clock. Partial files are ignored, and staged hard links plus explicitly protected
/// pack IDs are never removed.
pub fn prune_local_pack_cache(
    cache_root: &Path,
    options: &PackCacheGcOptions,
) -> Result<PackCacheGcReport> {
    let mut packs = Vec::new();
    collect_cached_packs(cache_root, options, &mut packs)?;
    packs.sort_by(|left, right| {
        left.last_used
            .cmp(&right.last_used)
            .then_with(|| left.pack_id.cmp(&right.pack_id))
    });

    let mut report = PackCacheGcReport {
        bytes_before: packs.iter().map(|pack| pack.bytes).sum(),
        packs_before: packs.len(),
        ..PackCacheGcReport::default()
    };
    let mut bytes = report.bytes_before;
    let mut count = report.packs_before;
    let now = SystemTime::now();

    for pack in packs {
        if bytes <= options.max_bytes && count <= options.max_packs {
            break;
        }
        let old_enough = now
            .duration_since(pack.last_used)
            .map(|age| age >= options.min_unused_age)
            .unwrap_or(false);
        if pack.in_use || !old_enough {
            continue;
        }

        // Remove the pack first: a marker without a pack is harmless, while the reverse could
        // incorrectly retain verification state if marker removal succeeds but pack removal fails.
        remove_file_if_present(&pack.path)?;
        bytes = bytes.saturating_sub(pack.bytes);
        count = count.saturating_sub(1);
        report.packs_pruned += 1;
        if pack.marker.is_file() {
            remove_file_if_present(&pack.marker)?;
            report.markers_pruned += 1;
        }
    }

    report.bytes_after = bytes;
    report.packs_after = count;
    Ok(report)
}

fn collect_cached_packs(
    directory: &Path,
    options: &PackCacheGcOptions,
    packs: &mut Vec<CachedPack>,
) -> Result<()> {
    let entries = match std::fs::read_dir(directory) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
    };
    for entry in entries {
        let entry = entry?;
        let path = entry.path();
        let metadata = std::fs::symlink_metadata(&path)?;
        if metadata.is_dir() {
            collect_cached_packs(&path, options, packs)?;
            continue;
        }
        if !metadata.is_file() || path.extension().and_then(|value| value.to_str()) != Some("pack")
        {
            continue;
        }
        let Some(pack_id) = path
            .file_stem()
            .and_then(|value| value.to_str())
            .map(str::to_owned)
        else {
            continue;
        };
        let marker = verified_marker_path(&path);
        let marker_metadata = std::fs::metadata(&marker).ok();
        let marker_bytes = marker_metadata
            .as_ref()
            .map(|value| value.len())
            .unwrap_or(0);
        let last_used = marker_metadata
            .and_then(|value| value.modified().ok())
            .or_else(|| metadata.modified().ok())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        packs.push(CachedPack {
            path,
            marker,
            in_use: options.protected_pack_ids.contains(&pack_id) || has_multiple_links(&metadata),
            pack_id,
            bytes: metadata.len().saturating_add(marker_bytes),
            last_used,
        });
    }
    Ok(())
}

#[cfg(unix)]
fn has_multiple_links(metadata: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt;
    metadata.nlink() > 1
}

#[cfg(not(unix))]
fn has_multiple_links(_metadata: &std::fs::Metadata) -> bool {
    false
}

#[derive(Clone, Copy)]
pub struct DownloadJournal<'a> {
    pub db: &'a StateDb,
    pub operation_id: Uuid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DownloadOptions {
    pub max_parallel_packs: usize,
}

impl Default for DownloadOptions {
    fn default() -> Self {
        Self {
            max_parallel_packs: DEFAULT_MAX_PARALLEL_PACK_DOWNLOADS,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DownloadReport {
    pub packs_downloaded: usize,
    pub packs_reused: usize,
    pub chunks_extracted: usize,
    pub chunks_reused: usize,
}

impl DownloadReport {
    fn merge(&mut self, other: Self) {
        self.packs_downloaded += other.packs_downloaded;
        self.packs_reused += other.packs_reused;
        self.chunks_extracted += other.chunks_extracted;
        self.chunks_reused += other.chunks_reused;
    }
}

#[derive(Debug)]
struct PackJob {
    pack_id: String,
    priority: RestorePriority,
    entries: Vec<PackIndexEntry>,
    expected_size: u64,
}

#[derive(Default)]
struct DownloadProgressState {
    in_flight: BTreeMap<String, u64>,
}

struct JournalDownloadObserver<'a> {
    journal: DownloadJournal<'a>,
    item_key: String,
    state: Arc<Mutex<DownloadProgressState>>,
}

impl JournalDownloadObserver<'_> {
    fn persist_progress(&self) -> Result<()> {
        let in_flight_bytes = self
            .state
            .lock()
            .map_err(|_| StateError::Storage("download progress lock was poisoned".into()))?
            .in_flight
            .values()
            .copied()
            .sum::<u64>();
        let summary = self
            .journal
            .db
            .sync_journal_summary_for_kind(self.journal.operation_id, ContentObjectKind::Pack)?;
        if let Some(mut progress) = self
            .journal
            .db
            .get_operation_progress(self.journal.operation_id)?
        {
            let ready_bytes = summary
                .completed_bytes
                .saturating_add(in_flight_bytes)
                .min(summary.total_bytes);
            progress.completed_units = ready_bytes;
            progress.total_units = Some(summary.total_bytes);
            progress.unit = Some("bytes".into());
            progress.detail_json["completed_packs"] = serde_json::json!(summary.completed_items);
            progress.detail_json["total_packs"] = serde_json::json!(summary.total_items);
            progress.detail_json["completed_pack_bytes"] = serde_json::json!(ready_bytes);
            progress.detail_json["bytes_transferred"] =
                serde_json::json!(summary.bytes_transferred);
            progress.detail_json["total_transfer_bytes"] = serde_json::json!(summary.total_bytes);
            progress.updated_at = chrono::Utc::now();
            self.journal
                .db
                .set_operation_progress(self.journal.operation_id, Some(&progress))?;
        }
        Ok(())
    }

    fn finish(&self) -> Result<()> {
        self.state
            .lock()
            .map_err(|_| StateError::Storage("download progress lock was poisoned".into()))?
            .in_flight
            .remove(&self.item_key);
        self.persist_progress()
    }
}

impl DownloadObserver for JournalDownloadObserver<'_> {
    fn transfer_started(&self) -> Result<()> {
        self.state
            .lock()
            .map_err(|_| StateError::Storage("download progress lock was poisoned".into()))?
            .in_flight
            .entry(self.item_key.clone())
            .or_insert(0);
        self.persist_progress()
    }

    fn transfer_progress(&self, bytes_transferred: u64) -> Result<()> {
        self.journal.db.update_sync_journal_progress(
            self.journal.operation_id,
            &self.item_key,
            bytes_transferred,
        )?;
        let mut state = self
            .state
            .lock()
            .map_err(|_| StateError::Storage("download progress lock was poisoned".into()))?;
        let current = state.in_flight.entry(self.item_key.clone()).or_insert(0);
        *current = (*current).max(bytes_transferred);
        drop(state);
        self.persist_progress()
    }
}

pub fn planned_pack_download_count(
    plan: &RestorePlan,
    pack_index: &[PackIndexEntry],
    target: RestoreTarget,
) -> Result<usize> {
    Ok(plan_missing_pack_jobs(plan, pack_index, target, false)?
        .0
        .len())
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct VerifiedPack {
    pack_id: String,
    chunks: BTreeSet<String>,
}

pub async fn download_and_verify_to(
    provider: &dyn SharedStorageProvider,
    master: &MasterKey,
    plan: &RestorePlan,
    pack_index: &[PackIndexEntry],
    target: RestoreTarget,
    options: DownloadOptions,
    journal: Option<DownloadJournal<'_>>,
) -> Result<DownloadReport> {
    if options.max_parallel_packs == 0 {
        return Err(StateError::Invalid(
            "max_parallel_packs must be greater than zero".into(),
        ));
    }

    // A journal covers all tiers, but only this target needs owned
    // records. Check a reused local chunk once even in a journaled restore.
    let (mut jobs, chunks_reused) =
        plan_missing_pack_jobs(plan, pack_index, target, journal.is_some())?;
    if let Some(journal) = journal {
        for job in &jobs {
            let remote_key = remote_pack_key(&job.pack_id);
            if journal
                .db
                .get_sync_journal_entry(journal.operation_id, &remote_key)?
                .is_none()
            {
                let mut entry = SyncJournalEntry::pending(
                    journal.operation_id,
                    &remote_key,
                    ContentObjectKind::Pack,
                    SyncDirection::Download,
                );
                entry.local_path = Some(
                    pack_cache_path(plan, &job.pack_id)
                        .to_string_lossy()
                        .into_owned(),
                );
                entry.remote_path = Some(remote_key);
                entry.size = Some(job.expected_size);
                journal.db.upsert_sync_journal_entry(&entry)?;
            }
        }
    }
    jobs.retain(|job| !job.entries.is_empty());
    let progress_state = Arc::new(Mutex::new(DownloadProgressState::default()));
    let mut report = run_bounded(jobs, options.max_parallel_packs, |job| {
        process_pack(provider, master, plan, job, journal, progress_state.clone())
    })
    .await?;
    report.chunks_reused = report.chunks_reused.saturating_add(chunks_reused);
    Ok(report)
}

fn plan_missing_pack_jobs(
    plan: &RestorePlan,
    pack_index: &[PackIndexEntry],
    target: RestoreTarget,
    journal_all: bool,
) -> Result<(Vec<PackJob>, usize)> {
    let priority_plan = plan.priority_plan();
    let scope = if journal_all {
        RestoreTarget::Complete
    } else {
        target
    };
    let mut needed = BTreeMap::<&str, (RestorePriority, Option<&PackIndexEntry>)>::new();
    for planned in priority_plan.entries_for(scope) {
        for chunk in &plan.manifest.files[planned.manifest_index].chunks {
            needed
                .entry(chunk.hash.as_str())
                .and_modify(|(priority, _)| *priority = (*priority).min(planned.priority))
                .or_insert((planned.priority, None));
        }
    }

    let mut pack_sizes = BTreeMap::<&str, u64>::new();
    for entry in pack_index {
        let record_end = entry
            .offset
            .saturating_add(12)
            .saturating_add(entry.nonce.len() as u64)
            .saturating_add(u64::from(entry.ciphertext_len));
        pack_sizes
            .entry(entry.pack_id.as_str())
            .and_modify(|size| *size = (*size).max(record_end))
            .or_insert(record_end);
        // The former stable sort followed by map insertion selected the
        // greatest (pack, offset), with the last record winning exact ties.
        if let Some((_, selected)) = needed.get_mut(entry.chunk_hash.as_str()) {
            if selected
                .is_none_or(|old| (&entry.pack_id, entry.offset) >= (&old.pack_id, old.offset))
            {
                *selected = Some(entry);
            }
        }
    }

    let mut grouped = BTreeMap::<&str, PackJob>::new();
    let mut chunks_reused = 0usize;
    for (chunk_hash, (priority, selected)) in needed {
        let entry = selected.ok_or_else(|| {
            StateError::NotFound(format!("pack index entry for chunk {chunk_hash}"))
        })?;
        if verified_file(
            &chunk_path(plan, &entry.chunk_hash),
            entry.plaintext_len as u64,
            &entry.chunk_hash,
        ) {
            chunks_reused = chunks_reused.saturating_add(usize::from(target.includes(priority)));
            continue;
        }
        let job = grouped
            .entry(entry.pack_id.as_str())
            .or_insert_with(|| PackJob {
                pack_id: entry.pack_id.clone(),
                priority,
                entries: Vec::new(),
                expected_size: pack_sizes.get(entry.pack_id.as_str()).copied().unwrap_or(0),
            });
        job.priority = job.priority.min(priority);
        if target.includes(priority) {
            job.entries.push(entry.clone());
        }
    }

    let mut jobs = grouped.into_values().collect::<Vec<_>>();
    for job in &mut jobs {
        job.entries.sort_by(|left, right| {
            left.offset
                .cmp(&right.offset)
                .then_with(|| left.chunk_hash.cmp(&right.chunk_hash))
        });
    }
    jobs.sort_by(|left, right| {
        left.priority
            .cmp(&right.priority)
            .then_with(|| left.pack_id.cmp(&right.pack_id))
    });
    Ok((jobs, chunks_reused))
}

async fn process_pack(
    provider: &dyn SharedStorageProvider,
    master: &MasterKey,
    plan: &RestorePlan,
    job: PackJob,
    journal: Option<DownloadJournal<'_>>,
    progress_state: Arc<Mutex<DownloadProgressState>>,
) -> Result<DownloadReport> {
    let mut report = DownloadReport::default();
    let mut missing = Vec::new();
    for entry in &job.entries {
        let chunk_path = chunk_path(plan, &entry.chunk_hash);
        if verified_file(&chunk_path, entry.plaintext_len as u64, &entry.chunk_hash) {
            report.chunks_reused += 1;
        } else {
            remove_file_if_present(&chunk_path)?;
            missing.push(entry.clone());
        }
    }
    if missing.is_empty() {
        return Ok(report);
    }

    let cache_path = pack_cache_path(plan, &job.pack_id);
    let stage_path = plan
        .staging
        .join("packs")
        .join(format!("{}.pack", job.pack_id));
    let remote_key = remote_pack_key(&job.pack_id);
    let journal_completed = match journal {
        Some(journal) => journal
            .db
            .sync_journal_completed(journal.operation_id, &remote_key)?,
        None => false,
    };
    let reused_cache = cache_path.is_file();
    if reused_cache {
        report.packs_reused += 1;
        if let Some(journal) = journal {
            if !journal_completed {
                mark_pack_completed(journal, &remote_key, &cache_path)?;
            }
        }
    } else {
        download_pack_journaled(
            provider,
            plan,
            &job.pack_id,
            &cache_path,
            &remote_key,
            journal,
            progress_state.clone(),
        )
        .await?;
        report.packs_downloaded += 1;
    }
    link_staged_pack(&cache_path, &stage_path)?;

    match extract_missing(plan, master, &cache_path, &missing) {
        Ok(extracted) => report.chunks_extracted += extracted,
        Err(error) if reused_cache => {
            remove_file_if_present(&cache_path)?;
            remove_file_if_present(&verified_marker_path(&cache_path))?;
            remove_file_if_present(&stage_path)?;
            download_pack_journaled(
                provider,
                plan,
                &job.pack_id,
                &cache_path,
                &remote_key,
                journal,
                progress_state,
            )
            .await?;
            report.packs_reused = report.packs_reused.saturating_sub(1);
            report.packs_downloaded += 1;
            link_staged_pack(&cache_path, &stage_path)?;
            report.chunks_extracted += extract_missing(plan, master, &cache_path, &missing)
                .map_err(|retry| StateError::Integrity(format!(
                    "cached pack {} was invalid ({error}); downloaded replacement also failed ({retry})",
                    job.pack_id
                )))?;
        }
        Err(error) => return Err(error),
    }

    record_verified_chunks(&cache_path, &job.pack_id, &job.entries)?;
    Ok(report)
}

async fn download_pack_journaled(
    provider: &dyn SharedStorageProvider,
    plan: &RestorePlan,
    pack_id: &str,
    cache_path: &Path,
    remote_key: &str,
    journal: Option<DownloadJournal<'_>>,
    progress_state: Arc<Mutex<DownloadProgressState>>,
) -> Result<()> {
    if let Some(journal) = journal {
        journal.db.start_sync_journal_item(
            journal.operation_id,
            remote_key,
            ContentObjectKind::Pack,
            SyncDirection::Download,
            Some(&cache_path.to_string_lossy()),
            Some(remote_key),
            None,
        )?;
    }
    let observer = journal.map(|journal| JournalDownloadObserver {
        journal,
        item_key: remote_key.to_string(),
        state: progress_state,
    });
    match download_pack(provider, plan, pack_id, cache_path, observer.as_ref()).await {
        Ok(()) => {
            if let Some(journal) = journal {
                let size = std::fs::metadata(cache_path)
                    .map(|meta| meta.len())
                    .unwrap_or(0);
                journal
                    .db
                    .complete_sync_journal_item(journal.operation_id, remote_key, size)?;
            }
            if let Some(observer) = &observer {
                observer.finish()?;
            }
            Ok(())
        }
        Err(error) => {
            if let Some(journal) = journal {
                let _ = journal.db.fail_sync_journal_item(
                    journal.operation_id,
                    remote_key,
                    &error.to_string(),
                );
            }
            Err(error)
        }
    }
}

fn mark_pack_completed(
    journal: DownloadJournal<'_>,
    remote_key: &str,
    cache_path: &Path,
) -> Result<()> {
    journal.db.start_sync_journal_item(
        journal.operation_id,
        remote_key,
        ContentObjectKind::Pack,
        SyncDirection::Download,
        Some(&cache_path.to_string_lossy()),
        Some(remote_key),
        None,
    )?;
    let size = std::fs::metadata(cache_path)
        .map(|meta| meta.len())
        .unwrap_or(0);
    journal
        .db
        .complete_sync_journal_item_reused(journal.operation_id, remote_key, size)
}

struct PartialFileGuard {
    path: PathBuf,
    armed: bool,
}

impl PartialFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for PartialFileGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

async fn download_pack(
    provider: &dyn SharedStorageProvider,
    plan: &RestorePlan,
    pack_id: &str,
    cache_path: &Path,
    observer: Option<&JournalDownloadObserver<'_>>,
) -> Result<()> {
    if let Some(parent) = cache_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let temp = cache_path.with_extension(format!("pack.{}.partial", plan.restore_id));
    remove_file_if_present(&temp)?;
    let mut partial = PartialFileGuard::new(temp.clone());
    provider
        .download_observed(
            &RemoteKey::new(remote_pack_key(pack_id)),
            &temp,
            observer.map(|value| value as &dyn DownloadObserver),
        )
        .await?;
    if cache_path.exists() {
        remove_file_if_present(&temp)?;
    } else {
        std::fs::rename(&temp, cache_path)?;
    }
    partial.disarm();
    Ok(())
}

fn extract_missing(
    plan: &RestorePlan,
    master: &MasterKey,
    pack_path: &Path,
    entries: &[PackIndexEntry],
) -> Result<usize> {
    let mut extracted = 0;
    for entry in entries {
        let chunk_path = chunk_path(plan, &entry.chunk_hash);
        if verified_file(&chunk_path, entry.plaintext_len as u64, &entry.chunk_hash) {
            continue;
        }
        let plain = extract_chunk(pack_path, entry, master)?;
        if let Some(parent) = chunk_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let temp = chunk_path.with_extension(format!("{}.partial", plan.restore_id));
        remove_file_if_present(&temp)?;
        std::fs::write(&temp, plain)?;
        if chunk_path.exists() {
            remove_file_if_present(&chunk_path)?;
        }
        std::fs::rename(temp, chunk_path)?;
        extracted += 1;
    }
    Ok(extracted)
}

fn record_verified_chunks(
    cache_path: &Path,
    pack_id: &str,
    entries: &[PackIndexEntry],
) -> Result<()> {
    let marker = verified_marker_path(cache_path);
    let mut verified = std::fs::read(&marker)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<VerifiedPack>(&bytes).ok())
        .filter(|value| value.pack_id == pack_id)
        .unwrap_or_else(|| VerifiedPack {
            pack_id: pack_id.to_string(),
            chunks: BTreeSet::new(),
        });
    verified
        .chunks
        .extend(entries.iter().map(|entry| entry.chunk_hash.clone()));
    let temp = marker.with_extension("verified.partial");
    std::fs::write(&temp, serde_json::to_vec(&verified)?)?;
    if marker.exists() {
        remove_file_if_present(&marker)?;
    }
    std::fs::rename(temp, marker)?;
    Ok(())
}

fn link_staged_pack(cache_path: &Path, stage_path: &Path) -> Result<()> {
    if stage_path.exists() {
        return Ok(());
    }
    if let Some(parent) = stage_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if std::fs::hard_link(cache_path, stage_path).is_err() {
        std::fs::copy(cache_path, stage_path)?;
    }
    Ok(())
}

fn pack_cache_path(plan: &RestorePlan, pack_id: &str) -> PathBuf {
    let prefix = pack_id.chars().take(2).collect::<String>();
    plan.pack_cache.join(prefix).join(format!("{pack_id}.pack"))
}

fn verified_marker_path(pack_path: &Path) -> PathBuf {
    pack_path.with_extension("pack.verified.json")
}

fn chunk_path(plan: &RestorePlan, hash: &str) -> PathBuf {
    plan.staging
        .join("materialized/.chunks")
        .join(hash.trim_start_matches("blake3:"))
}

fn verified_file(path: &Path, expected_size: u64, expected_hash: &str) -> bool {
    std::fs::metadata(path)
        .map(|metadata| metadata.is_file() && metadata.len() == expected_size)
        .unwrap_or(false)
        && noland_cas::blake3_file(path)
            .map(|hash| hash == expected_hash)
            .unwrap_or(false)
}

fn remove_file_if_present(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

async fn run_bounded<T, F, Fut>(
    items: Vec<T>,
    limit: usize,
    mut operation: F,
) -> Result<DownloadReport>
where
    F: FnMut(T) -> Fut,
    Fut: Future<Output = Result<DownloadReport>>,
{
    let mut items = items.into_iter();
    let mut report = DownloadReport::default();
    loop {
        let futures = items
            .by_ref()
            .take(limit)
            .map(&mut operation)
            .collect::<Vec<_>>();
        if futures.is_empty() {
            break;
        }
        for completed in try_join_all(futures).await? {
            report.merge(completed);
        }
    }
    Ok(report)
}

async fn try_join_all<F, T>(futures: Vec<F>) -> Result<Vec<T>>
where
    F: Future<Output = Result<T>>,
{
    let mut futures = futures
        .into_iter()
        .map(|future| Some(Box::pin(future)))
        .collect::<Vec<Option<Pin<Box<F>>>>>();
    let mut completed = (0..futures.len()).map(|_| None).collect::<Vec<_>>();

    poll_fn(|context| {
        let mut pending = false;
        for (index, slot) in futures.iter_mut().enumerate() {
            let Some(mut future) = slot.take() else {
                continue;
            };
            match future.as_mut().poll(context) {
                Poll::Ready(Ok(value)) => completed[index] = Some(value),
                Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
                Poll::Pending => {
                    *slot = Some(future);
                    pending = true;
                }
            }
        }
        if pending {
            Poll::Pending
        } else {
            Poll::Ready(Ok(completed
                .iter_mut()
                .map(|value| value.take().expect("completed future has a value"))
                .collect()))
        }
    })
    .await
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::task::{Context, Wake, Waker};

    use super::*;

    #[test]
    fn journal_plans_later_tiers_without_downloading_them_or_changing_alias_choice() {
        use crate::tests::{test_file, test_manifest, test_plan};
        use noland_state_core::{PersistenceClass, SemanticRole};
        let root = test_dir("tier-journal");
        let plan = test_plan(
            &root,
            test_manifest(vec![
                test_file(
                    "game/save",
                    PersistenceClass::PersistentState,
                    SemanticRole::UserState,
                    b"a",
                ),
                test_file(
                    "game/cache",
                    PersistenceClass::PersistentState,
                    SemanticRole::Cache,
                    b"b",
                ),
            ]),
        );
        let record = |bytes: &[u8], pack: &str, offset| PackIndexEntry {
            chunk_hash: noland_cas::blake3_hex(bytes),
            pack_id: pack.into(),
            offset,
            ciphertext_len: 32,
            plaintext_len: 1,
            compression: Default::default(),
            nonce: vec![0; 24],
        };
        let index = [
            record(b"a", "z", 100),
            record(b"a", "a", 500),
            record(b"b", "later", 20),
            record(b"a", "z", 50),
            record(b"c", "z", 600),
        ];
        let (jobs, reused) =
            plan_missing_pack_jobs(&plan, &index, RestoreTarget::ReadyToLaunch, true).unwrap();
        assert_eq!(reused, 0);
        assert_eq!(jobs.len(), 2);
        assert_eq!(jobs[0].pack_id, "z");
        assert_eq!(jobs[0].entries.len(), 1);
        assert_eq!(jobs[0].entries[0].offset, 100);
        assert_eq!(jobs[0].expected_size, 668);
        assert_eq!(jobs[1].pack_id, "later");
        assert!(jobs[1].entries.is_empty());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn pack_cache_gc_prunes_lru_pack_and_marker_but_ignores_partials() {
        let root = test_dir("gc-lru");
        let old = cached_pack(&root, "aa-old", 7);
        std::thread::sleep(Duration::from_millis(20));
        let recent = cached_pack(&root, "bb-recent", 5);
        let partial = root.join("cc.pack.restore.partial");
        std::fs::write(&partial, b"in progress").unwrap();

        let report = prune_local_pack_cache(&root, &PackCacheGcOptions::new(u64::MAX, 1)).unwrap();

        assert_eq!(report.packs_before, 2);
        assert_eq!(report.packs_after, 1);
        assert_eq!(report.packs_pruned, 1);
        assert_eq!(report.markers_pruned, 1);
        assert!(!old.exists());
        assert!(!verified_marker_path(&old).exists());
        assert!(recent.exists());
        assert!(partial.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn pack_cache_gc_never_prunes_linked_or_explicitly_protected_packs() {
        let root = test_dir("gc-in-use");
        let linked = cached_pack(&root, "aa-linked", 8);
        let staging = test_dir("gc-staging");
        let staged = staging.join("staged.pack");
        std::fs::hard_link(&linked, &staged).unwrap();
        let protected = cached_pack(&root, "bb-protected", 8);
        let removable = cached_pack(&root, "cc-removable", 8);
        let mut options = PackCacheGcOptions::new(0, 0);
        options.protected_pack_ids.insert("bb-protected".into());

        let report = prune_local_pack_cache(&root, &options).unwrap();

        assert_eq!(report.packs_pruned, 1);
        assert!(linked.exists());
        assert!(protected.exists());
        assert!(!removable.exists());
        // The unmet budget accurately reflects the two packs that could not be removed.
        assert_eq!(report.packs_after, 2);
        std::fs::remove_dir_all(root).unwrap();
        std::fs::remove_dir_all(staging).unwrap();
    }

    #[test]
    fn dropping_partial_file_guard_removes_cancelled_download() {
        let root = test_dir("cancelled-partial");
        let partial = root.join("pack.partial");
        std::fs::write(&partial, b"incomplete").unwrap();

        {
            let _guard = PartialFileGuard::new(partial.clone());
        }

        assert!(!partial.exists());
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn verification_record_refreshes_pack_lru_timestamp() {
        let root = test_dir("gc-touch");
        let pack = cached_pack(&root, "aa-touch", 4);
        let marker = verified_marker_path(&pack);
        let before = std::fs::metadata(&marker).unwrap().modified().unwrap();
        std::thread::sleep(Duration::from_millis(20));

        record_verified_chunks(&pack, "aa-touch", &[]).unwrap();

        let after = std::fs::metadata(marker).unwrap().modified().unwrap();
        assert!(after > before);
        std::fs::remove_dir_all(root).unwrap();
    }

    fn cached_pack(root: &Path, pack_id: &str, size: usize) -> PathBuf {
        let path = root.join(&pack_id[..2]).join(format!("{pack_id}.pack"));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, vec![0_u8; size]).unwrap();
        record_verified_chunks(&path, pack_id, &[]).unwrap();
        path
    }

    fn test_dir(label: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "noland-restore-{label}-{}-{}",
            std::process::id(),
            Uuid::new_v4()
        ));
        std::fs::create_dir_all(&path).unwrap();
        path
    }

    #[test]
    fn bounded_runner_never_exceeds_limit() {
        let active = Arc::new(AtomicUsize::new(0));
        let maximum = Arc::new(AtomicUsize::new(0));
        let report = block_on(run_bounded((0..9).collect(), 3, |_| YieldOnce {
            active: Arc::clone(&active),
            maximum: Arc::clone(&maximum),
            started: false,
        }))
        .unwrap();

        assert_eq!(maximum.load(Ordering::SeqCst), 3);
        assert_eq!(active.load(Ordering::SeqCst), 0);
        assert_eq!(report, DownloadReport::default());
    }

    struct YieldOnce {
        active: Arc<AtomicUsize>,
        maximum: Arc<AtomicUsize>,
        started: bool,
    }

    impl Future for YieldOnce {
        type Output = Result<DownloadReport>;

        fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
            if !self.started {
                self.started = true;
                let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
                self.maximum.fetch_max(active, Ordering::SeqCst);
                context.waker().wake_by_ref();
                Poll::Pending
            } else {
                self.active.fetch_sub(1, Ordering::SeqCst);
                Poll::Ready(Ok(DownloadReport::default()))
            }
        }
    }

    struct NoopWaker;

    impl Wake for NoopWaker {
        fn wake(self: Arc<Self>) {}
    }

    fn block_on<F: Future>(future: F) -> F::Output {
        let waker = Waker::from(Arc::new(NoopWaker));
        let mut context = Context::from_waker(&waker);
        let mut future = Box::pin(future);
        loop {
            match future.as_mut().poll(&mut context) {
                Poll::Ready(output) => return output,
                Poll::Pending => std::thread::yield_now(),
            }
        }
    }
}
