//! Shared restore workers. All claims are joined before rollback.
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    mpsc, Arc, Condvar, Mutex,
};
use std::time::{Duration, Instant};

use noland_state_core::{ManifestFile, Result, StateError};

use super::{elapsed_us, open_partial, PendingFile, PipelineProgress, ReadbackCause};
use crate::identity::VerifiedIdentity;

pub(super) const BUFFER_BYTES: usize = 256 * 1024;

pub(super) struct VerificationTask {
    pub pending: PendingFile,
    size: u64,
    hash: String,
    digest: Option<blake3::Hash>,
    mode: Option<u32>,
    queued_at: Instant,
}

impl VerificationTask {
    fn needs_readback(&self) -> bool {
        self.pending.readback || (self.pending.received != 0 && self.digest.is_none())
    }

    pub fn new(pending: PendingFile, file: &ManifestFile, digest: Option<blake3::Hash>) -> Self {
        Self {
            pending,
            size: file.size,
            hash: file.file_hash.clone(),
            digest,
            mode: file.mode,
            queued_at: Instant::now(),
        }
    }
}

pub(super) struct VerifiedFile {
    pub pending: PendingFile,
    pub identity: VerifiedIdentity,
}

pub(super) struct PreparedFile {
    output: fs::File,
    identity: VerifiedIdentity,
}

struct DurabilityTask {
    task: VerificationTask,
    prepared: PreparedFile,
    queued_at: Instant,
}

#[derive(Default)]
pub(super) struct VerificationStats {
    readback_bytes: AtomicU64,
    readback_out_of_order_bytes: AtomicU64,
    readback_hash_eviction_bytes: AtomicU64,
    readback_missing_hash_bytes: AtomicU64,
    verified_bytes: AtomicU64,
    verified_files: AtomicU64,
    verify_us: AtomicU64,
    sync_us: AtomicU64,
    sync_syscall_us: AtomicU64,
    sync_identity_us: AtomicU64,
    prepare_us: AtomicU64,
    hash_us: AtomicU64,
    queue_wait_us: AtomicU64,
    sync_latency_buckets: [AtomicU64; 6],
    sync_max_us: AtomicU64,
    sync_publication_wait_us: AtomicU64,
    sync_gate: Arc<FileSyncGate>,
    active: AtomicU64,
    peak: AtomicU64,
    durability_active: AtomicU64,
    durability_peak: AtomicU64,
    durability_queue_wait_us: AtomicU64,
}

struct ActiveVerification(Arc<VerificationStats>);

impl Drop for ActiveVerification {
    fn drop(&mut self) {
        self.0.active.fetch_sub(1, Ordering::Relaxed);
    }
}

struct ActiveDurability(Arc<VerificationStats>);

impl Drop for ActiveDurability {
    fn drop(&mut self) {
        self.0.durability_active.fetch_sub(1, Ordering::Relaxed);
    }
}

#[derive(Default)]
struct FileSyncState {
    publishing: bool,
    #[cfg(test)]
    waiting: usize,
}

/// Publication never waits for an already running file sync. Only NEW syncs
/// pause, so a ready file need not wait for the slowest member of its cohort.
#[derive(Default)]
struct FileSyncGate {
    state: Mutex<FileSyncState>,
    changed: Condvar,
}

pub(super) struct PublicationPause(Arc<FileSyncGate>);

impl Drop for PublicationPause {
    fn drop(&mut self) {
        self.0.resume();
    }
}

impl FileSyncGate {
    fn pause(self: &Arc<Self>) -> Result<PublicationPause> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| StateError::Storage("restore sync gate poisoned".into()))?;
        if state.publishing {
            return Err(StateError::Storage(
                "restore publication already in progress".into(),
            ));
        }
        state.publishing = true;
        Ok(PublicationPause(Arc::clone(self)))
    }

    fn resume(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.publishing = false;
        }
        self.changed.notify_all();
    }

    fn before_sync(&self, stopped: &AtomicBool, wait_us: &AtomicU64) -> Result<()> {
        let mut state = self
            .state
            .lock()
            .map_err(|_| StateError::Storage("restore sync gate poisoned".into()))?;
        if state.publishing {
            let started = Instant::now();
            #[cfg(test)]
            {
                state.waiting += 1;
                self.changed.notify_all();
            }
            while state.publishing && !stopped.load(Ordering::Acquire) {
                state = self
                    .changed
                    .wait(state)
                    .map_err(|_| StateError::Storage("restore sync gate poisoned".into()))?;
            }
            #[cfg(test)]
            {
                state.waiting -= 1;
            }
            wait_us.fetch_add(elapsed_us(started), Ordering::Relaxed);
        }
        if stopped.load(Ordering::Acquire) {
            return Err(StateError::Storage("restore verification cancelled".into()));
        }
        Ok(())
    }
}

fn prepare_file(
    task: &VerificationTask,
    stats: &VerificationStats,
    stopped: &AtomicBool,
    buffer: &mut [u8],
) -> Result<PreparedFile> {
    let started = Instant::now();
    let pending = &task.pending;
    super::validate_parent_chain(&pending.planned.root, &pending.partial)?;
    let (mut output, metadata) = open_partial(pending)?;
    let assembled = VerifiedIdentity::from_metadata(&metadata);
    if pending
        .last_write
        .is_some_and(|last_write| last_write != assembled)
    {
        return Err(StateError::Integrity(
            "restore partial changed before verification".into(),
        ));
    }
    if pending.received != task.size || metadata.len() != task.size {
        return Err(StateError::Integrity(
            "reconstructed file size mismatch".into(),
        ));
    }
    let changed_mode = task
        .mode
        .filter(|mode| metadata.mode() & 0o7777 != mode & 0o7777);
    if let Some(mode) = changed_mode {
        output.set_permissions(fs::Permissions::from_mode(mode))?;
    }
    let before = if changed_mode.is_some() {
        VerifiedIdentity::from_metadata(&output.metadata()?)
    } else {
        assembled
    };
    // Permission application is the only intended change before hashing.
    if (changed_mode.is_none() && assembled != before)
        || !assembled
            .with_mode(before.mode)
            .matches_after_rename(before)
    {
        return Err(StateError::Integrity(
            "restore partial changed while setting permissions".into(),
        ));
    }
    stats
        .prepare_us
        .fetch_add(elapsed_us(started), Ordering::Relaxed);
    let hash_started = Instant::now();
    let digest = if task.needs_readback() {
        // Assembly rechecks the prior write identity on every placement;
        // the descriptor and final identity were checked again above. Only
        // a retained inline hash proves a prefix. Eviction restarts at zero.
        let mut hasher = if let Some(prefix) = &pending.hasher {
            output.seek(SeekFrom::Start(pending.cursor))?;
            prefix.as_ref().clone()
        } else {
            blake3::Hasher::new()
        };
        let cause_bytes = match pending.readback_cause {
            Some(ReadbackCause::OutOfOrder) => &stats.readback_out_of_order_bytes,
            Some(ReadbackCause::HashEviction) => &stats.readback_hash_eviction_bytes,
            None => &stats.readback_missing_hash_bytes,
        };
        loop {
            if stopped.load(Ordering::Acquire) {
                return Err(StateError::Storage("restore verification cancelled".into()));
            }
            let count = output.read(buffer)?;
            if count == 0 {
                break;
            }
            hasher.update(&buffer[..count]);
            stats
                .readback_bytes
                .fetch_add(count as u64, Ordering::Relaxed);
            cause_bytes.fetch_add(count as u64, Ordering::Relaxed);
        }
        hasher.finalize()
    } else {
        task.digest.unwrap_or_else(|| blake3::hash(&[]))
    };
    if task.hash.strip_prefix("blake3:") != Some(digest.to_hex().as_str()) {
        return Err(StateError::Integrity(
            "reconstructed file hash mismatch".into(),
        ));
    }
    stats
        .hash_us
        .fetch_add(elapsed_us(hash_started), Ordering::Relaxed);
    stats
        .verify_us
        .fetch_add(elapsed_us(started), Ordering::Relaxed);
    if stopped.load(Ordering::Acquire) {
        return Err(StateError::Storage("restore verification cancelled".into()));
    }
    Ok(PreparedFile {
        output,
        identity: before,
    })
}

pub(super) fn sync_file(
    task: &VerificationTask,
    prepared: PreparedFile,
    stats: &VerificationStats,
    stopped: &AtomicBool,
) -> Result<VerifiedIdentity> {
    stats
        .sync_gate
        .before_sync(stopped, &stats.sync_publication_wait_us)?;
    let sync_started = Instant::now();
    // A directory flush does not make file contents durable. Keep the file
    // barrier, but overlap it with assembly of the bounded next window.
    prepared.output.sync_all()?;
    let sync_elapsed = elapsed_us(sync_started);
    stats
        .sync_syscall_us
        .fetch_add(sync_elapsed, Ordering::Relaxed);
    let bucket = [1_000, 4_000, 16_000, 64_000, 256_000]
        .iter()
        .position(|&limit| sync_elapsed <= limit)
        .unwrap_or(5);
    stats.sync_latency_buckets[bucket].fetch_add(1, Ordering::Relaxed);
    stats.sync_max_us.fetch_max(sync_elapsed, Ordering::Relaxed);
    let identity_started = Instant::now();
    let after = VerifiedIdentity::from_metadata(&prepared.output.metadata()?);
    if prepared.identity != after || !after.matches_path(&task.pending.partial) {
        return Err(StateError::Integrity(
            "restore partial changed during verification".into(),
        ));
    }
    stats
        .sync_us
        .fetch_add(elapsed_us(sync_started), Ordering::Relaxed);
    stats
        .sync_identity_us
        .fetch_add(elapsed_us(identity_started), Ordering::Relaxed);
    stats.verified_bytes.fetch_add(task.size, Ordering::Relaxed);
    stats.verified_files.fetch_add(1, Ordering::Relaxed);
    Ok(after)
}

pub(super) fn verify_file(
    task: &VerificationTask,
    stats: &VerificationStats,
    stopped: &AtomicBool,
    buffer: &mut [u8],
) -> Result<VerifiedIdentity> {
    sync_file(
        task,
        prepare_file(task, stats, stopped, buffer)?,
        stats,
        stopped,
    )
}

pub(super) struct VerificationPool {
    pub jobs: Arc<super::dispatch::Jobs>,
    completed: mpsc::Receiver<Result<VerifiedFile>>,
    handles: Vec<std::thread::JoinHandle<()>>,

    stopped: Arc<AtomicBool>,
    stats: Arc<VerificationStats>,
}

impl VerificationPool {
    #[cfg(test)]
    pub fn new(workers: usize) -> Result<Self> {
        Self::start(workers, verify_file)
    }

    #[cfg(test)]
    pub fn new_staged(workers: usize, durability_workers: usize) -> Result<Self> {
        Self::start_staged(workers, durability_workers, sync_file)
    }

    pub fn shared(workers: usize, streams: usize, durability: usize) -> Result<Self> {
        if durability == 0 {
            Self::combined(workers, streams, verify_file)
        } else {
            Self::staged(workers, streams, durability, sync_file)
        }
    }

    #[cfg(test)]
    pub fn start_staged(
        workers: usize,
        durability_workers: usize,
        sync: impl Fn(
                &VerificationTask,
                PreparedFile,
                &VerificationStats,
                &AtomicBool,
            ) -> Result<VerifiedIdentity>
            + Send
            + Sync
            + 'static,
    ) -> Result<Self> {
        Self::staged(workers, 0, durability_workers, sync)
    }
    fn staged(
        workers: usize,
        streams: usize,
        durability_workers: usize,
        sync: impl Fn(
                &VerificationTask,
                PreparedFile,
                &VerificationStats,
                &AtomicBool,
            ) -> Result<VerifiedIdentity>
            + Send
            + Sync
            + 'static,
    ) -> Result<Self> {
        let jobs = Arc::new(super::dispatch::Jobs::shared(
            workers,
            streams,
            durability_workers.max(1),
        ));
        let (completed, results) = mpsc::channel();
        let mut pool = Self {
            jobs,
            completed: results,
            handles: Vec::new(),

            stopped: Arc::new(AtomicBool::new(false)),
            stats: Arc::new(VerificationStats::default()),
        };
        // All queues, running jobs, open descriptors and results share the
        // assembler's unpublished-file bound. No stage can admit extra files.
        let sync = Arc::new(sync);
        for index in 0..pool.jobs.width + pool.jobs.sync_limit {
            let receiver = Arc::clone(&pool.jobs);
            let sync = sync.clone();
            let completed = completed.clone();
            let stopped = Arc::clone(&pool.stopped);
            let stats = Arc::clone(&pool.stats);
            pool.handles.push(
                std::thread::Builder::new()
                    .name(format!("restore-shared-{index}"))
                    .spawn(move || {
                        let mut previous = None;
                        while let Some(mut task) = receiver.next(&mut previous) {
                            if stopped.load(Ordering::Acquire) {
                                return;
                            }
                            stats
                                .queue_wait_us
                                .fetch_add(elapsed_us(task.queued_at), Ordering::Relaxed);
                            let active = stats.active.fetch_add(1, Ordering::Relaxed) + 1;
                            stats.peak.fetch_max(active, Ordering::Relaxed);
                            let active = ActiveVerification(Arc::clone(&stats));
                            let mut buffer = if task.needs_readback() {
                                receiver.buffer()
                            } else {
                                Vec::new()
                            };
                            let result = catch_unwind(AssertUnwindSafe(|| {
                                prepare_file(&task, &stats, &stopped, &mut buffer)
                            }))
                            .unwrap_or_else(|_| {
                                Err(StateError::Storage(
                                    "restore verification worker panicked".into(),
                                ))
                            });
                            if !buffer.is_empty() {
                                receiver.recycle(buffer);
                            }
                            drop(active);
                            let result = result.and_then(|prepared| {
                                task.pending.hasher = None;
                                let job = DurabilityTask {
                                    task,
                                    prepared,
                                    queued_at: Instant::now(),
                                };
                                let (completed, stats, stopped, sync) = (
                                    completed.clone(),
                                    stats.clone(),
                                    stopped.clone(),
                                    sync.clone(),
                                );
                                receiver.sync(move || {
                                    if stopped.load(Ordering::Acquire) {
                                        return;
                                    }
                                    stats
                                        .durability_queue_wait_us
                                        .fetch_add(elapsed_us(job.queued_at), Ordering::Relaxed);
                                    let active =
                                        stats.durability_active.fetch_add(1, Ordering::Relaxed) + 1;
                                    stats.durability_peak.fetch_max(active, Ordering::Relaxed);
                                    let active = ActiveDurability(Arc::clone(&stats));
                                    let result = catch_unwind(AssertUnwindSafe(|| {
                                        sync(&job.task, job.prepared, &stats, &stopped)
                                    }))
                                    .unwrap_or_else(|_| {
                                        Err(StateError::Storage(
                                            "restore durability worker panicked".into(),
                                        ))
                                    })
                                    .map(|identity| VerifiedFile {
                                        pending: job.task.pending,
                                        identity,
                                    });
                                    drop(active);
                                    let _ = completed.send(result);
                                });
                                Ok(())
                            });
                            if let Err(error) = result {
                                if completed.send(Err(error)).is_err() {
                                    return;
                                }
                            }
                        }
                    })?,
            );
        }
        Ok(pool)
    }

    #[cfg(test)]
    pub fn start(
        workers: usize,
        verify: impl Fn(
                &VerificationTask,
                &VerificationStats,
                &AtomicBool,
                &mut [u8],
            ) -> Result<VerifiedIdentity>
            + Send
            + Sync
            + 'static,
    ) -> Result<Self> {
        Self::combined(workers, 0, verify)
    }
    fn combined(
        workers: usize,
        streams: usize,
        verify: impl Fn(
                &VerificationTask,
                &VerificationStats,
                &AtomicBool,
                &mut [u8],
            ) -> Result<VerifiedIdentity>
            + Send
            + Sync
            + 'static,
    ) -> Result<Self> {
        let jobs = Arc::new(super::dispatch::Jobs::shared(workers, streams, 0));
        // The assembler bounds ALL unpublished files, including queued jobs,
        // running jobs and these results. Results must not block worker shutdown.
        let (completed, results) = mpsc::channel();
        let mut pool = Self {
            jobs,
            completed: results,
            handles: Vec::new(),

            stopped: Arc::new(AtomicBool::new(false)),
            stats: Arc::new(VerificationStats::default()),
        };
        let verify = Arc::new(verify);
        // Production admission already apportions the shared resource budget.
        // Do not hide another CPU ceiling here; explicit fixture pools must also
        // remain deterministic independently of the test runner's host size.
        for index in 0..pool.jobs.width {
            let receiver = Arc::clone(&pool.jobs);
            let completed = completed.clone();
            let stopped = Arc::clone(&pool.stopped);
            let stats = Arc::clone(&pool.stats);
            let verify = Arc::clone(&verify);
            pool.handles.push(
                std::thread::Builder::new()
                    .name(format!("restore-shared-{index}"))
                    .spawn(move || {
                        let mut previous = None;
                        while let Some(mut task) = receiver.next(&mut previous) {
                            if stopped.load(Ordering::Acquire) {
                                return;
                            }
                            stats
                                .queue_wait_us
                                .fetch_add(elapsed_us(task.queued_at), Ordering::Relaxed);
                            let active = stats.active.fetch_add(1, Ordering::Relaxed) + 1;
                            stats.peak.fetch_max(active, Ordering::Relaxed);
                            let active = ActiveVerification(Arc::clone(&stats));
                            let mut buffer = if task.needs_readback() {
                                receiver.buffer()
                            } else {
                                Vec::new()
                            };
                            // Turn a worker panic into a result: otherwise one
                            // lost task could leave the assembler waiting forever.
                            let result = catch_unwind(AssertUnwindSafe(|| {
                                verify(&task, &stats, &stopped, &mut buffer)
                            }))
                            .unwrap_or_else(|_| {
                                Err(StateError::Storage(
                                    "restore verification worker panicked".into(),
                                ))
                            })
                            .map(|identity| {
                                task.pending.hasher = None;
                                VerifiedFile {
                                    pending: task.pending,
                                    identity,
                                }
                            });
                            if !buffer.is_empty() {
                                receiver.recycle(buffer);
                            }
                            drop(active);
                            if completed.send(result).is_err() {
                                return;
                            }
                        }
                    })?,
            );
        }
        Ok(pool)
    }

    pub fn submit(&self, task: VerificationTask) -> Result<()> {
        // The coordinator reserves a file and its bytes before submission.
        self.jobs.verify(task);
        Ok(())
    }

    pub fn local_workers(&self) -> usize {
        self.jobs.width
    }

    pub fn workers(&self) -> usize {
        self.jobs.verify_limit.max(self.jobs.sync_limit)
    }

    pub fn syncing(&self) -> bool {
        self.stats.durability_active.load(Ordering::Relaxed) != 0
    }

    pub fn durability_workers(&self) -> usize {
        self.jobs.sync_limit
    }

    pub fn pause_file_syncs(&self) -> Result<PublicationPause> {
        self.stats.sync_gate.pause()
    }

    #[cfg(test)]
    pub fn wait_for_paused_syncs(&self, count: usize, timeout: Duration) -> bool {
        let gate = &self.stats.sync_gate;
        let (state, _) = gate
            .changed
            .wait_timeout_while(gate.state.lock().unwrap(), timeout, |state| {
                state.waiting < count
            })
            .unwrap();
        state.waiting >= count
    }

    pub fn receive(&self, timeout: Duration) -> Result<Option<VerifiedFile>> {
        match self.completed.recv_timeout(timeout) {
            Ok(result) => result.map(Some),
            Err(mpsc::RecvTimeoutError::Timeout) => Ok(None),
            Err(mpsc::RecvTimeoutError::Disconnected) => Err(StateError::Storage(
                "restore verification workers stopped".into(),
            )),
        }
    }

    pub fn snapshot(&self, progress: &mut PipelineProgress) {
        self.jobs.snapshot(&mut progress.io);
        progress.readback_bytes = self.stats.readback_bytes.load(Ordering::Relaxed);
        progress.io.readback_bytes = progress.readback_bytes;
        progress.io.readback_out_of_order_bytes = self
            .stats
            .readback_out_of_order_bytes
            .load(Ordering::Relaxed);
        progress.io.readback_hash_eviction_bytes = self
            .stats
            .readback_hash_eviction_bytes
            .load(Ordering::Relaxed);
        progress.io.readback_missing_hash_bytes = self
            .stats
            .readback_missing_hash_bytes
            .load(Ordering::Relaxed);
        progress.verified_bytes = self.stats.verified_bytes.load(Ordering::Relaxed);
        progress.io.file_syncs = self.stats.verified_files.load(Ordering::Relaxed);
        progress.io.verify_us = self.stats.verify_us.load(Ordering::Relaxed);
        progress.io.file_sync_us = self.stats.sync_us.load(Ordering::Relaxed);
        progress.io.file_sync_syscall_us = self.stats.sync_syscall_us.load(Ordering::Relaxed);
        progress.io.file_sync_identity_us = self.stats.sync_identity_us.load(Ordering::Relaxed);
        progress.io.verification_prepare_us = self.stats.prepare_us.load(Ordering::Relaxed);
        progress.io.verification_hash_us = self.stats.hash_us.load(Ordering::Relaxed);
        progress.io.verification_queue_wait_us = self.stats.queue_wait_us.load(Ordering::Relaxed);
        progress.io.file_sync_latency_buckets =
            std::array::from_fn(|i| self.stats.sync_latency_buckets[i].load(Ordering::Relaxed));
        progress.io.file_sync_max_us = self.stats.sync_max_us.load(Ordering::Relaxed);
        progress.io.file_sync_publication_wait_us =
            self.stats.sync_publication_wait_us.load(Ordering::Relaxed);
        progress.io.peak_verification_workers = self.stats.peak.load(Ordering::Relaxed);
        progress.io.peak_durability_workers = self.stats.durability_peak.load(Ordering::Relaxed);
        progress.io.durability_queue_wait_us =
            self.stats.durability_queue_wait_us.load(Ordering::Relaxed);
    }
}

impl Drop for VerificationPool {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Release);
        self.stats.sync_gate.resume();
        self.jobs.close();
        // Join EVERY worker, including after a failure or callback cancellation,
        // before the transaction can roll back or remove any partial paths.
        for handle in self.handles.drain(..) {
            let _ = handle.join();
        }
    }
}
