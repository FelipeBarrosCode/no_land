//! Ordered ciphertext -> authenticated records -> destination-side partial files.
//! Only final file data is retained: no full encrypted cache plus decrypted CAS.
//! Network pipes provide backpressure while persistent workers verify and flush
//! completed files concurrently with assembly of a bounded next window.
mod assembly;
mod bandwidth;
mod decode;
mod dispatch;
#[cfg(test)]
mod durability_tests;
#[cfg(test)]
mod locality_tests;
#[cfg(test)]
mod publication_tests;
mod ranges;
mod reorder;
#[cfg(test)]
mod resource_tests;
#[cfg(test)]
mod rolling_publication_tests;
mod scheduler;
#[cfg(test)]
mod scheduling_tests;
mod verification;

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs::{self, OpenOptions};
use std::future::{poll_fn, Future};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{
    atomic::{AtomicBool, AtomicU64, Ordering},
    Arc,
};
use std::task::Poll;
use std::time::{Duration, Instant};

use decode::{DecodeStats, StreamConsumer};
use noland_crypto::MasterKey;
use noland_pack::PackIndexEntry;
use noland_rclone_adapter::{TransferTuning, TransferWorkload, WorkerResources};
use noland_state_core::{
    constants::{FASTCDC_MAX, PACK_MAX},
    pack_key, ContentObjectKind, Result, StateError, SyncDirection, SyncJournalEntry,
};
use noland_state_db::StateDb;
#[cfg(test)]
use noland_storage::DownloadStreamConsumer;
use noland_storage::{
    DownloadObserver, RemoteKey, SharedStorageProvider, StreamTransferDiagnostics,
};
#[cfg(test)]
use std::sync::Mutex;

use super::identity::VerifiedIdentity;
use verification::{VerificationPool, VerificationTask, VerifiedFile};

use super::{
    destination_partial_path, journal, validate_parent_chain, DownloadJournal, LogicalRootMap,
    PlannedDestination, PlannedTombstone, RestorePlan, RestorePriority, RestorePriorityPlan,
    RestoreReport, RestoreTarget, RestoreTransaction, SharedRestorePlan,
};

const PUBLICATION_BATCH: usize = 128;
const PUBLICATION_BYTES: u64 = 32 * 1024 * 1024;
const PUBLICATION_DELAY: Duration = Duration::from_millis(100);
// Two windows include queued, verifying and verified-but-unpublished files.
// One oversized file is admitted alone; no file contents are buffered here.
const MAX_UNPUBLISHED_FILES: usize = PUBLICATION_BATCH * 2;
const MAX_UNPUBLISHED_BYTES: u64 = PUBLICATION_BYTES * 2;
// Independent of the number of pending files and active downloads. Completed
// files release their assembly handle before admission to verification.
const MAX_ASSEMBLY_HANDLES: usize = 32;
// Shared first chunks can leave arbitrarily many files incomplete. Hash state
// has its own budget; eviction forces mandatory full-file readback verification.
const MAX_ACTIVE_HASHERS: usize = 128;
// Ciphertext, decrypted compressed bytes and plaintext can coexist at a record
// boundary. The input pipe and queued authenticated chunks are separate budgets.
const DECODER_RECORD_BYTES: u64 = 3 * FASTCDC_MAX + 2 * decode::INPUT_BYTES as u64 + 1024;
// Account conservatively for restore-owned thread stacks, not just heap buffers.
const WORKER_STACK_BYTES: u64 = 2 * 1024 * 1024;
const DECODER_WORKING_BYTES: u64 = DECODER_RECORD_BYTES + WORKER_STACK_BYTES;
const VERIFIER_WORKING_BYTES: u64 = verification::BUFFER_BYTES as u64 + WORKER_STACK_BYTES;
const DURABILITY_WORKING_BYTES: u64 = WORKER_STACK_BYTES;
// Prepared files retain descriptors and identities, not plaintext buffers.
const DURABILITY_QUEUE_BYTES: u64 = MAX_UNPUBLISHED_FILES as u64 * 4096;

fn durability_workers(verification_workers: usize) -> usize {
    verification_workers
        .saturating_add(verification_workers / 2)
        .clamp(1, PUBLICATION_BATCH)
}
const ASSEMBLY_WORKING_BYTES: u64 = FASTCDC_MAX
    + WORKER_STACK_BYTES
    + MAX_ACTIVE_HASHERS as u64 * std::mem::size_of::<blake3::Hasher>() as u64;

pub(super) fn elapsed_us(started: Instant) -> u64 {
    started.elapsed().as_micros().min(u128::from(u64::MAX)) as u64
}

#[derive(Debug, Clone, Copy)]
pub struct PipelineOptions {
    /// Active-transfer admission policy retained through the final resource probe.
    /// GameplaySafe is normalized to Throughput for this operation only. Explicit
    /// worker counts remain upper bounds, including when IO pressure changes.
    /// Default/manual throughput callers use `Throughput`; full struct literals
    /// must state their policy (or inherit it with `..PipelineOptions::default()`).
    pub workload: TransferWorkload,
    /// Upper bound on active packs, each of which owns one decoder. Provider
    /// connection limits are applied here too, never multiplied by this count.
    pub max_parallel_packs: usize,
    /// Bounds encrypted scratch on non-streaming backends. Streaming uses pipes.
    pub max_inflight_pack_bytes: u64,
    /// Upper bound on the independent file-verification pool. Admission shares
    /// one CPU/memory allowance with decoders and the authenticated-chunk queue.
    pub reconstruction_workers: usize,
    /// Overlap assembly with the previous window's file flushes. Enabled for
    /// Linux cloud agents. APFS serializes small writes behind concurrent fsyncs,
    /// so other hosts retain staged writes while reusing the same worker pool.
    pub overlap_file_syncs: bool,
    /// Upper bound on queued authenticated records, each at most FASTCDC_MAX.
    pub buffered_chunks: usize,
}

impl Default for PipelineOptions {
    fn default() -> Self {
        Self::automatic(TransferWorkload::Throughput)
    }
}

impl PipelineOptions {
    /// Provider-neutral automatic admission. No host CPU quotas or affinities
    /// are changed; these counts only bound work owned by this restore.
    pub fn automatic(workload: TransferWorkload) -> Self {
        Self::for_resources(WorkerResources::detect(), workload)
    }

    pub fn for_resources(resources: WorkerResources, workload: TransferWorkload) -> Self {
        Self::automatic_bounded(resources, workload, usize::MAX)
    }

    /// Use the provider's actual connection ceiling before splitting the CPU
    /// allowance. Spare CPU capacity can therefore serve verification instead.
    pub fn for_transfer_tuning(
        resources: WorkerResources,
        workload: TransferWorkload,
        tuning: &TransferTuning,
    ) -> Self {
        Self::automatic_bounded(resources, workload, tuning.max_parallel_downloads.max(1))
    }

    fn automatic_bounded(
        resources: WorkerResources,
        workload: TransferWorkload,
        download_slots: usize,
    ) -> Self {
        let workload = workload.for_active_transfer();
        let workers = resources.cpu_workers(workload, 1);
        let requested = Self {
            workload,
            max_parallel_packs: download_slots.min(workers).max(1),
            max_inflight_pack_bytes: PACK_MAX.saturating_mul(workers as u64),
            reconstruction_workers: workers,
            overlap_file_syncs: cfg!(target_os = "linux"),
            buffered_chunks: workers,
        };
        let mut effective = requested.admit(resources, true);
        effective.max_inflight_pack_bytes =
            PACK_MAX.saturating_mul(effective.max_parallel_packs as u64);
        effective
    }

    fn working_bytes(&self) -> u64 {
        ASSEMBLY_WORKING_BYTES
            .saturating_add(scheduler::WORKING_BYTES)
            .saturating_add(DECODER_WORKING_BYTES.saturating_mul(self.max_parallel_packs as u64))
            .saturating_add(
                VERIFIER_WORKING_BYTES.saturating_mul(self.reconstruction_workers as u64),
            )
            .saturating_add(FASTCDC_MAX.saturating_mul(self.buffered_chunks as u64))
            .saturating_add(self.durability_memory_bytes())
    }

    fn durability_workers(&self) -> usize {
        if self.overlap_file_syncs {
            durability_workers(self.reconstruction_workers)
        } else {
            0
        }
    }

    fn durability_memory_bytes(&self) -> u64 {
        if self.overlap_file_syncs {
            DURABILITY_QUEUE_BYTES.saturating_add(
                DURABILITY_WORKING_BYTES.saturating_mul(self.durability_workers() as u64),
            )
        } else {
            0
        }
    }

    fn admit(self, resources: WorkerResources, streaming: bool) -> Self {
        let pack_weight = if streaming {
            DECODER_RECORD_BYTES
        } else {
            PACK_MAX
        };
        let packs = self
            .max_parallel_packs
            .min(usize::try_from(self.max_inflight_pack_bytes / pack_weight).unwrap_or(usize::MAX))
            .max(1);
        let cpu_budget = resources.cpu_workers(self.workload, 1);
        // The assembler hashes and places data too. Reserve its CPU slot before
        // dividing the remaining slots, rather than giving both pools a whole
        // machine's budget. One decoder and verifier are the irreducible floor
        // on tiny/unknown hosts; their blocking I/O still uses distinct threads.
        let pool_budget = cpu_budget.saturating_sub(1).max(2);
        for width in (2..=pool_budget).rev() {
            let mut decoders = packs.min(width.div_ceil(2));
            let verifiers = self
                .reconstruction_workers
                // Submitted, unpublished verification work has one window's
                // file ceiling, including opportunistic refills on Linux.
                .min(PUBLICATION_BATCH)
                .min(width.saturating_sub(decoders))
                .max(1);
            decoders = packs.min(width.saturating_sub(verifiers)).max(1);
            for buffered_chunks in (1..=self.buffered_chunks.min(decoders).max(1)).rev() {
                let effective = Self {
                    max_parallel_packs: decoders,
                    reconstruction_workers: verifiers,
                    buffered_chunks,
                    max_inflight_pack_bytes: self
                        .max_inflight_pack_bytes
                        .min(pack_weight.saturating_mul(decoders as u64)),
                    ..self
                };
                // Convert the *aggregate* working set into a per-slot charge for
                // the shared policy. Pass RAW available memory: its safety fraction
                // and finite unknown-memory fallback are applied there exactly once.
                // Rounding up accounts conservatively for assembler/queue memory
                // without giving either an independent memory allowance.
                let slots = decoders + verifiers + 1;
                let memory_per_slot = effective.working_bytes().div_ceil(slots as u64);
                if slots <= resources.cpu_workers(self.workload, memory_per_slot)
                    || (width == 2 && buffered_chunks == 1)
                {
                    return effective;
                }
            }
        }
        unreachable!("the minimum bounded pipeline is always considered")
    }

    fn resolve(
        mut self,
        resources: WorkerResources,
        provider: &dyn SharedStorageProvider,
    ) -> Result<(Self, PipelineIoMetrics)> {
        // Raw/manual options can retain a baseline GameplaySafe policy. Normalize
        // before admission and diagnostics, without raising any requested counts.
        self.workload = self.workload.for_active_transfer();
        if self.max_parallel_packs == 0
            || self.max_inflight_pack_bytes < PACK_MAX
            || self.reconstruction_workers == 0
            || self.buffered_chunks == 0
        {
            return Err(StateError::Invalid(
                "invalid bounded restore pipeline options".into(),
            ));
        }
        // Enforce the backend contract here, even for manual/default options
        // and typed wrappers. This is a raw object/network-slot ceiling, never
        // divided by a copyto process's preferred range-stream width.
        let provider_slots = provider.transfer_tuning().max_parallel_downloads.max(1);
        let options = Self {
            max_parallel_packs: self.max_parallel_packs.min(provider_slots),
            ..self
        }
        .admit(resources, provider.supports_streaming_downloads());
        let slots = options.max_parallel_packs + options.reconstruction_workers + 1;
        let reorder_budget_bytes = reorder::budget(resources, options.working_bytes());
        let io = PipelineIoMetrics {
            workload: format!("{:?}", self.workload),
            overlap_file_syncs: options.overlap_file_syncs,
            logical_cpus: resources.logical_cpus as u64,
            available_memory_bytes: resources.available_memory,
            io_pressure: resources.io_pressure,
            cpu_worker_budget: resources.cpu_workers(self.workload, 1) as u64,
            admission_memory_budget_bytes: resources.memory_budget_bytes(),
            minimum_worker_floor: slots
                > resources.cpu_workers(
                    self.workload,
                    options.working_bytes().div_ceil(slots as u64),
                ),
            provider_download_slots: provider_slots as u64,
            requested_parallel_packs: self.max_parallel_packs as u64,
            effective_parallel_packs: options.max_parallel_packs as u64,
            requested_verification_workers: self.reconstruction_workers as u64,
            effective_verification_workers: options.reconstruction_workers as u64,
            requested_buffered_chunks: self.buffered_chunks as u64,
            effective_buffered_chunks: options.buffered_chunks as u64,
            estimated_working_set_bytes: options.working_bytes() + reorder_budget_bytes,
            reorder_budget_bytes,
            active_decoder_memory_bytes: DECODER_WORKING_BYTES
                .saturating_mul(options.max_parallel_packs as u64),
            queued_chunk_memory_bytes: FASTCDC_MAX.saturating_mul(options.buffered_chunks as u64),
            verification_memory_bytes: VERIFIER_WORKING_BYTES
                .saturating_mul(options.reconstruction_workers as u64),
            effective_durability_workers: options.durability_workers() as u64,
            durability_memory_bytes: options.durability_memory_bytes(),
            requested_inflight_pack_bytes: self.max_inflight_pack_bytes,
            max_inflight_pack_bytes: options.max_inflight_pack_bytes,
            scheduling_memory_budget_bytes: scheduler::GRAPH_BYTES
                .min(resources.memory_budget_bytes() / 16),
            ..PipelineIoMetrics::default()
        };
        Ok((options, io))
    }
}

/// Cumulative I/O timings, in microseconds. Worker times are summed across
/// workers and overlap assembly, so they must not be added to elapsed time.
#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct PipelineIoMetrics {
    #[serde(flatten)]
    pub transfer: bandwidth::Metrics,
    pub reorder_budget_bytes: u64,
    #[serde(default)]
    pub tree_hash: reorder::TreeMetrics,
    pub pack_fetch: ranges::Metrics,
    pub reorder_peak_bytes: u64,
    pub reorder_peak_chunks: u64,
    pub reorder_recovered_bytes: u64,
    pub reorder_budget_exhaustions: u64,
    pub reorder_gap_us: u64,
    pub inline_verified_bytes: u64,
    pub workload: String,
    pub overlap_file_syncs: bool,
    pub logical_cpus: u64,
    pub available_memory_bytes: Option<u64>,
    pub io_pressure: bool,
    pub cpu_worker_budget: u64,
    pub admission_memory_budget_bytes: u64,
    /// One decoder, one verifier and the assembler are the irreducible pipeline
    /// floor when a resource estimate cannot admit three simultaneous slots.
    pub minimum_worker_floor: bool,
    pub provider_download_slots: u64,
    pub requested_parallel_packs: u64,
    pub effective_parallel_packs: u64,
    pub requested_verification_workers: u64,
    /// Resource-admitted ceiling, before preflight counts eligible files.
    pub effective_verification_workers: u64,
    /// Pool width selected after preflight; zero before that width is known.
    /// The current pool retains one idle worker when there are no eligible files.
    pub verification_pool_workers: u64,
    /// Separate blocking-sync admission, not charged as hashing/decoding CPU slots.
    pub effective_durability_workers: u64,
    pub durability_pool_workers: u64,
    /// Temporary staged-write intervals triggered by observed sync contention.
    pub write_pressure_backoffs: u64,
    pub staged_write_batches: u64,
    pub durability_memory_bytes: u64,
    pub durability_queue_wait_us: u64,
    pub peak_durability_workers: u64,
    pub requested_buffered_chunks: u64,
    pub effective_buffered_chunks: u64,
    /// Decoder records/stacks, verifier buffers/stacks, blocking durability
    /// stacks/queue, authenticated chunks, assembler and scheduler metadata,
    /// admitted as one aggregate.
    pub estimated_working_set_bytes: u64,
    pub active_decoder_memory_bytes: u64,
    pub queued_chunk_memory_bytes: u64,
    pub verification_memory_bytes: u64,
    pub requested_inflight_pack_bytes: u64,
    pub max_inflight_pack_bytes: u64,
    pub write_us: u64,
    pub inline_hash_us: u64,
    /// Complete file digests reused within a single plaintext fan-out.
    pub shared_digest_hits: u64,
    pub verify_us: u64,
    /// Legacy combined sync + post-sync identity-check duration.
    pub file_sync_us: u64,
    /// Actual sync_all syscall duration, excluding identity checks and gate wait.
    pub file_sync_syscall_us: u64,
    pub file_sync_identity_us: u64,
    pub verification_prepare_us: u64,
    pub verification_hash_us: u64,
    pub verification_queue_wait_us: u64,
    /// Exclusive successful-sync buckets: <=1, <=4, <=16, <=64, <=256, >256 ms.
    pub file_sync_latency_buckets: [u64; 6],
    pub file_sync_max_us: u64,
    /// Worker time waiting to start a file sync while ready paths publish.
    pub file_sync_publication_wait_us: u64,
    pub rename_us: u64,
    pub directory_sync_us: u64,
    /// Batched file-intent appends; directory intents are in destination_prepare_us.
    pub intent_journal_us: u64,
    pub destination_prepare_us: u64,
    /// Waiting for verified files. Excludes publication itself.
    pub publication_wait_us: u64,
    /// Owner time inside publication (including joins and barriers), excluding
    /// time available to do other work while rename shards are in flight.
    pub publication_owner_us: u64,
    /// Subset of owner time spent collecting asynchronous rename shards.
    pub publication_join_us: u64,
    pub publication_max_join_us: u64,
    pub publication_capacity_wait_us: u64,
    pub publication_drain_wait_us: u64,
    pub publication_pause_us: u64,
    pub publication_accounting_us: u64,
    pub file_syncs: u64,
    pub directory_syncs: u64,
    pub publication_batches: u64,
    /// Ready subsets published without waiting for a slower verification peer.
    pub partial_publication_batches: u64,
    /// Verification windows refilled while an earlier peer was still in flight.
    pub verification_refill_batches: u64,
    pub peak_unpublished_files: u64,
    pub peak_unpublished_bytes: u64,
    pub assembly_opens: u64,
    pub assembly_handle_hits: u64,
    pub assembly_handle_evictions: u64,
    pub peak_assembly_handles: u64,
    pub out_of_order_files: u64,
    pub sequential_placements: u64,
    pub assembly_queue_wait_us: u64,
    /// Assembler elapsed time awaiting its next input message; includes provider,
    /// decoder and scheduling gaps, not publication work or a pure network timer.
    pub assembly_input_wait_us: u64,
    pub assembly_write_wait_us: u64,
    pub assembly_deferrals: u64,
    pub assembly_bypasses: u64,
    pub overlapped_publications: u64,
    pub pipeline_setup_us: u64,
    pub pipeline_transfer_us: u64,
    pub pipeline_finalize_us: u64,
    pub assembly_input_timeouts: u64,
    /// Summed decoder wait for upstream input, excluding decoding and output backpressure.
    pub decoder_input_wait_us: u64,
    pub commit_ack_wait_us: u64,
    pub pack_decode_us: u64,
    pub decode_dispatch_wait_us: u64,
    pub peak_decode_workers: u64,
    /// Download/decode, placement, verification and publication targets.
    pub stage_grants: [usize; 4],
    pub schedule_revisions: u64,
    pub peak_assembly_workers: u64,
    /// Local claims beyond the original verifier split, using shared decode capacity.
    pub decoder_loans: u64,
    pub peak_publication_workers: u64,
    pub peak_verification_workers: u64,
    pub peak_active_hashers: u64,
    pub hash_state_evictions: u64,
    /// Actual verifier reads, including reads preceding corruption/cancellation.
    /// Cause buckets are exclusive: the first reason inline hashing was lost.
    pub readback_bytes: u64,
    pub readback_out_of_order_bytes: u64,
    pub readback_hash_eviction_bytes: u64,
    pub readback_missing_hash_bytes: u64,
    /// Written but incomplete partial files/bytes, not plaintext memory.
    pub unfinished_files: u64,
    pub unfinished_bytes: u64,
    pub peak_unfinished_files: u64,
    pub peak_unfinished_bytes: u64,
    pub pack_scheduling: String,
    /// Subset of the aggregate working-set reservation available to the graph.
    pub scheduling_memory_budget_bytes: u64,
    /// Conservative retained-graph and construction-peak estimates.
    pub scheduling_metadata_bytes: u64,
    /// Compact, bounded preflight membership; its separate 2 MiB ceiling plus
    /// the graph ceiling share the 16 MiB aggregate reservation.
    pub scheduling_preflight_bytes: u64,
    pub scheduling_build_peak_bytes: u64,
    pub scheduling_build_us: u64,
    pub scheduling_decision_us: u64,
    pub scheduling_feedback_us: u64,
    pub scheduling_files: u64,
    pub scheduling_edges: u64,
    pub scheduling_decisions: u64,
    pub scheduling_reordered_decisions: u64,
    pub scheduling_fairness_decisions: u64,
    pub scheduling_hints: u64,
    pub scheduling_coalesced_hints: u64,
    pub scheduling_dropped_hints: u64,
    pub scheduling_incidence_visits: u64,
    pub scheduling_score_updates: u64,
    pub coordinated_scheduling: bool,
    pub scheduling_peak_active_files: u64,
    pub scheduling_peak_blocked_files: u64,
    pub scheduling_redirects: u64,
    pub scheduling_speculative: u64,
    pub scheduling_gap_dispatches: u64,
    pub scheduling_pressure_events: u64,
    pub reorder_current_bytes: u64,
    pub reorder_file_limit_hits: u64,
    pub reorder_pool_limit_hits: u64,
    pub sequential_bytes: u64,
    pub gap_closures: u64,
    pub commit: super::RestoreCommitMetrics,
}

#[derive(Debug, Clone, Default)]
pub struct PipelineProgress {
    pub phase: String,
    pub checked_entries: u64,
    pub rollback_entries: u64,
    pub preflight_duration_ms: u64,
    pub rollback_duration_ms: u64,
    pub completed_entries: u64,
    pub reused_entries: u64,
    pub total_entries: u64,
    pub published_bytes: u64,
    pub assembled_bytes: u64,
    /// Newly reconstructed bytes that passed full-file verification and sync.
    pub verified_bytes: u64,
    pub readback_bytes: u64,
    pub total_bytes: u64,
    pub ready_to_launch: bool,
    pub elapsed_ms: u64,
    pub io: PipelineIoMetrics,
}

#[derive(Debug, Default)]
pub struct PipelineReport {
    pub restore: RestoreReport,
    pub apply_duration_ms: u64,
    pub pipeline_duration_ms: u64,
    pub packs_downloaded: usize,
    pub io: PipelineIoMetrics,
}

struct PendingFile {
    tree_size: u64,
    tree: Option<Box<reorder::Tree>>,
    gaps: Option<Box<reorder::Gaps>>,
    planned: PlannedDestination,
    partial: PathBuf,
    remaining: usize,
    cursor: u64,
    received: u64,
    hasher: Option<Box<blake3::Hasher>>,
    out_of_order: bool,
    readback: bool,
    readback_cause: Option<ReadbackCause>,
    opened: bool,
    identity: Option<(u64, u64)>,
    last_write: Option<VerifiedIdentity>,
}

#[derive(Clone, Copy)]
enum ReadbackCause {
    OutOfOrder,
    HashEviction,
}

#[derive(Default)]
struct AssemblyHandles {
    files: VecDeque<(usize, fs::File)>,
}

impl AssemblyHandles {
    fn take(
        &mut self,
        index: usize,
        leased: usize,
        metrics: &mut PipelineIoMetrics,
    ) -> Option<fs::File> {
        if let Some(position) = self.files.iter().position(|(key, _)| *key == index) {
            metrics.assembly_handle_hits += 1;
            return self.files.remove(position).map(|(_, file)| file);
        }
        if self.files.len() + leased >= MAX_ASSEMBLY_HANDLES {
            self.files.pop_front();
            metrics.assembly_handle_evictions += 1;
        }
        metrics.assembly_opens += 1;
        metrics.peak_assembly_handles = metrics
            .peak_assembly_handles
            .max((self.files.len() + leased + 1) as u64);
        None
    }

    fn open(
        pending: &PendingFile,
        cached: Option<fs::File>,
    ) -> Result<(fs::File, VerifiedIdentity)> {
        // Recheck on EVERY use, including cache hits. A pinned descriptor cannot
        // redirect a write; a replaced path or parent is rejected rather than
        // silently writing an unlinked file and later publishing its replacement.
        validate_parent_chain(&pending.planned.root, &pending.partial)?;
        let (file, metadata) = if let Some(file) = cached {
            let metadata = fs::symlink_metadata(&pending.partial)?;
            if !metadata.is_file()
                || metadata.nlink() != 1
                || pending.identity != Some((metadata.dev(), metadata.ino()))
            {
                return Err(StateError::UnsafePath(
                    "restore partial identity changed".into(),
                ));
            }
            let metadata = file.metadata()?;
            (file, metadata)
        } else {
            open_partial(pending)?
        };
        let identity = VerifiedIdentity::from_metadata(&metadata);
        if metadata.nlink() != 1
            || pending
                .last_write
                .is_some_and(|previous| previous != identity)
        {
            return Err(StateError::Integrity(
                "restore partial changed between writes".into(),
            ));
        }
        Ok((file, identity))
    }
}

fn partial_id(identity: VerifiedIdentity) -> (u64, u64) {
    (identity.device, identity.inode)
}
fn written_identity(output: &fs::File) -> Result<VerifiedIdentity> {
    Ok(VerifiedIdentity::from_metadata(&output.metadata()?))
}
fn record_placement(
    file: &mut PendingFile,
    bytes: u64,
    first: bool,
    io: &mut PipelineIoMetrics,
) -> Result<bool> {
    io.unfinished_files += u64::from(first);
    file.received += bytes;
    io.unfinished_bytes += bytes;
    io.peak_unfinished_files = io.peak_unfinished_files.max(io.unfinished_files);
    io.peak_unfinished_bytes = io.peak_unfinished_bytes.max(io.unfinished_bytes);
    file.remaining -= 1;
    if file.remaining == 0 {
        io.unfinished_files -= 1;
        io.unfinished_bytes -= file.received;
    }
    Ok(file.remaining == 0)
}

fn publish_file(verified: &mut VerifiedFile) -> Result<()> {
    let pending = &verified.pending;
    validate_parent_chain(&pending.planned.root, &pending.planned.destination)?;
    let metadata = fs::symlink_metadata(&pending.partial)?;
    if !metadata.is_file()
        || metadata.file_type().is_symlink()
        || verified.identity != VerifiedIdentity::from_metadata(&metadata)
    {
        return Err(StateError::UnsafePath(
            "verified restore partial was replaced".into(),
        ));
    }
    fs::rename(&pending.partial, &pending.planned.destination)?;
    let published = fs::symlink_metadata(&pending.planned.destination)?;
    let identity = VerifiedIdentity::from_metadata(&published);
    if !published.is_file() || !verified.identity.matches_after_rename(identity) {
        return Err(StateError::Integrity(
            "restored file changed during publication".into(),
        ));
    }
    // Only rename may change ctime. Retain that immediate observation,
    // rather than adopting edits made during the remaining batch/fsyncs.
    verified.identity = identity;
    Ok(())
}

struct Placement {
    index: usize,
    offset: u64,
    length: u64,
}

struct Pipeline<'tx, 'plan, F> {
    transaction: &'tx mut RestoreTransaction<'plan>,
    pending: BTreeMap<usize, PendingFile>,
    handles: AssemblyHandles,
    writes: assembly::Window,
    governor: dispatch::Governor,
    publishing: Option<dispatch::Publishing>,
    active_hashers: VecDeque<usize>,
    retention: Arc<reorder::Budget>,
    consumers: BTreeMap<String, Vec<Placement>>,
    assembled: Vec<(PendingFile, Option<blake3::Hash>)>,
    assembled_bytes: u64,
    assembled_since: Option<Instant>,
    ready: Vec<VerifiedFile>,
    ready_bytes: u64,
    ready_since: Option<Instant>,
    // Submitted but not published, INCLUDING ready files.
    verifying_files: usize,
    unpublished_files: usize,
    unpublished_bytes: u64,
    verification: VerificationPool,
    overlap_file_syncs: bool,
    publication_delay: Duration,
    tombstones: Vec<PlannedTombstone>,
    critical: BTreeSet<usize>,
    progress: PipelineProgress,
    report: RestoreReport,
    on_progress: F,
    started: Instant,
    last_progress: Option<Instant>,
    apply_time: Duration,
    last_space_check: Instant,
    queue_wait_us: Arc<AtomicU64>,
    decode_stats: Arc<DecodeStats>,
    scheduling_stats: Arc<scheduler::Stats>,
    scheduling_feedback: Option<Arc<scheduler::Feedback>>,
}

fn open_partial(pending: &PendingFile) -> Result<(fs::File, fs::Metadata)> {
    let mut options = OpenOptions::new();
    options
        .read(true)
        .write(true)
        .custom_flags(libc::O_NOFOLLOW)
        .mode(0o600);
    if !pending.opened {
        options.create_new(true);
    }
    let file = options.open(&pending.partial)?;
    let meta = file.metadata()?;
    if !meta.is_file()
        || meta.nlink() != 1
        || pending
            .identity
            .is_some_and(|identity| identity != (meta.dev(), meta.ino()))
    {
        return Err(StateError::UnsafePath(
            "restore partial identity changed".into(),
        ));
    }
    Ok((file, meta))
}

impl<'tx, 'plan, F: FnMut(PipelineProgress) -> Result<()> + Send> Pipeline<'tx, 'plan, F> {
    #[cfg(test)]
    fn new(
        transaction: &'tx mut RestoreTransaction<'plan>,
        workers: usize,
        on_progress: F,
    ) -> Result<Self> {
        Self::with_io(
            transaction,
            workers,
            PipelineIoMetrics {
                overlap_file_syncs: cfg!(target_os = "linux"),
                ..PipelineIoMetrics::default()
            },
            on_progress,
        )
    }

    fn with_io(
        transaction: &'tx mut RestoreTransaction<'plan>,
        workers: usize,
        io: PipelineIoMetrics,
        on_progress: F,
    ) -> Result<Self> {
        let streams = io.effective_parallel_packs as usize;
        Self::with_verification_factory(
            transaction,
            workers,
            io,
            move |workers, durability| VerificationPool::shared(workers, streams, durability),
            on_progress,
        )
    }

    fn with_verification_factory(
        transaction: &'tx mut RestoreTransaction<'plan>,
        workers: usize,
        io: PipelineIoMetrics,
        verification_factory: impl FnOnce(usize, usize) -> Result<VerificationPool>,
        mut on_progress: F,
    ) -> Result<Self> {
        transaction.begin_index_observation()?;
        let started = Instant::now();
        let overlap_file_syncs = io.overlap_file_syncs;
        let mut initial = PipelineProgress {
            phase: "checking_existing_files".into(),
            total_entries: transaction.priorities.entries.len() as u64,
            io,
            ..PipelineProgress::default()
        };
        on_progress(initial.clone())?;
        let (planned, tombstones) =
            transaction.preflight_observed(RestoreTarget::Complete, |checked| {
                initial.checked_entries = checked;
                initial.elapsed_ms = started.elapsed().as_millis() as u64;
                on_progress(initial.clone())
            })?;
        let eligible_files = planned
            .iter()
            .filter(|entry| {
                !entry.identical
                    && transaction.plan.manifest.files[entry.manifest_index].file_type == "file"
            })
            .count();
        // The admission ceiling is not a mandate to create idle workers for
        // reused files, directories, or a tiny restore. Keep the required idle
        // pool floor separate from its resource ceiling in diagnostics.
        let pool_workers = workers.min(PUBLICATION_BATCH).min(eligible_files).max(1);
        let sync_workers = if overlap_file_syncs && eligible_files != 0 {
            durability_workers(workers).min(eligible_files)
        } else {
            0
        };
        initial.io.verification_pool_workers = pool_workers as u64;
        initial.preflight_duration_ms = started.elapsed().as_millis() as u64;
        initial.phase = "preparing_rollback".into();
        initial.elapsed_ms = started.elapsed().as_millis() as u64;
        on_progress(initial.clone())?;
        let rollback_started = Instant::now();
        let mut last_rollback_progress = Instant::now();
        transaction.prepare_rollback_observed(&planned, &tombstones, |count| {
            initial.rollback_entries = count;
            if last_rollback_progress.elapsed() >= Duration::from_millis(500) {
                initial.elapsed_ms = started.elapsed().as_millis() as u64;
                initial.rollback_duration_ms = rollback_started.elapsed().as_millis() as u64;
                on_progress(initial.clone())?;
                last_rollback_progress = Instant::now();
            }
            Ok(())
        })?;
        let critical = transaction
            .priorities
            .entries
            .iter()
            .filter(|entry| entry.priority <= RestorePriority::Critical)
            .map(|entry| entry.manifest_index)
            .collect();
        let verification = verification_factory(pool_workers, sync_workers)?;
        initial.io.durability_pool_workers = verification.durability_workers() as u64;
        let progress = PipelineProgress {
            phase: "preparing_destinations".into(),
            checked_entries: planned.len() as u64,
            rollback_entries: initial.rollback_entries,
            preflight_duration_ms: initial.preflight_duration_ms,
            rollback_duration_ms: rollback_started.elapsed().as_millis() as u64,
            total_entries: planned.len() as u64,
            total_bytes: planned
                .iter()
                .map(|entry| transaction.plan.manifest.files[entry.manifest_index].size)
                .sum(),
            io: initial.io,
            ..PipelineProgress::default()
        };
        let mut this = Self {
            transaction,
            pending: BTreeMap::new(),
            handles: AssemblyHandles::default(),
            writes: assembly::Window::new(),
            publishing: None,
            governor: dispatch::Governor::new(
                progress.io.effective_parallel_packs.max(1) as usize,
                pool_workers,
            ),
            retention: reorder::Budget::new(progress.io.reorder_budget_bytes),
            active_hashers: VecDeque::new(),
            consumers: BTreeMap::new(),
            assembled: Vec::new(),
            assembled_bytes: 0,
            assembled_since: None,
            ready: Vec::new(),
            ready_bytes: 0,
            ready_since: None,
            verifying_files: 0,
            unpublished_files: 0,
            unpublished_bytes: 0,
            verification,
            overlap_file_syncs,
            publication_delay: PUBLICATION_DELAY,
            tombstones,
            critical,
            progress,
            report: RestoreReport::default(),
            on_progress,
            started,
            last_progress: None,
            apply_time: Duration::ZERO,
            last_space_check: Instant::now(),
            queue_wait_us: Arc::new(AtomicU64::new(0)),
            decode_stats: Arc::default(),
            scheduling_stats: Arc::default(),
            scheduling_feedback: None,
        };

        // Parents exist and are durable before batching child intents. Recovery can
        // safely remove even a partial whose creation never happened after a crash.
        let mut intents = Vec::new();
        for entry in &planned {
            if entry.identical {
                continue;
            }
            let file = &this.transaction.plan.manifest.files[entry.manifest_index];
            let is_directory = file.file_type == "directory";
            let parent = if is_directory {
                entry.destination.as_path()
            } else {
                entry.destination.parent().ok_or_else(|| {
                    StateError::UnsafePath("restore destination has no parent".into())
                })?
            };
            let prepare_started = Instant::now();
            this.transaction
                .create_directory_chain_journaled(&entry.root, parent)?;
            this.progress.io.destination_prepare_us += elapsed_us(prepare_started);
            if !is_directory {
                let partial =
                    destination_partial_path(&entry.destination, this.transaction.plan.restore_id)?;
                this.transaction.active_partials.insert(partial.clone());
                intents.push(journal::Intent::Partial(partial));
                if !entry.existed {
                    this.transaction
                        .created_paths
                        .insert(entry.destination.clone());
                    intents.push(journal::Intent::Created(entry.destination.clone()));
                }
            }
            if intents.len() >= PUBLICATION_BATCH * 2 {
                let journal_started = Instant::now();
                journal::append(&this.transaction.plan.staging, &intents)?;
                this.progress.io.intent_journal_us += elapsed_us(journal_started);
                intents.clear();
            }
            this.emit_progress(false)?;
        }
        let journal_started = Instant::now();
        journal::append(&this.transaction.plan.staging, &intents)?;
        this.progress.io.intent_journal_us += elapsed_us(journal_started);
        for entry in planned {
            let index = entry.manifest_index;
            if entry.identical {
                if let Some(identity) = entry.verified {
                    this.transaction.verified_files.insert(index, identity);
                }
                this.mark_published(index, entry.destination, true)?;
                continue;
            }
            let file = &this.transaction.plan.manifest.files[index];
            match file.file_type.as_str() {
                "directory" => this.mark_published(index, entry.destination, false)?,
                "symlink" => {
                    this.transaction.publish_symlink(file, &entry)?;
                    this.mark_published(index, entry.destination, false)?;
                }
                "file" => {
                    let partial = destination_partial_path(
                        &entry.destination,
                        this.transaction.plan.restore_id,
                    )?;
                    let mut offset = 0u64;
                    for chunk in &file.chunks {
                        let length = chunk.size;
                        this.consumers
                            .entry(chunk.hash.clone())
                            .or_default()
                            .push(Placement {
                                index,
                                offset,
                                length,
                            });
                        offset = offset.checked_add(length).ok_or_else(|| {
                            StateError::Integrity("file chunk size overflow".into())
                        })?;
                    }
                    if offset != file.size {
                        return Err(StateError::Integrity(
                            "manifest chunk sizes do not match file".into(),
                        ));
                    }
                    let pending = PendingFile {
                        tree_size: if file.chunks.len() > 1
                            && file.size >= 1 << 20
                            && this.retention.enabled()
                        {
                            file.size
                        } else {
                            0
                        },
                        tree: None,
                        gaps: None,
                        remaining: file.chunks.len(),
                        planned: entry,
                        partial,
                        cursor: 0,
                        received: 0,
                        hasher: None,
                        out_of_order: false,
                        readback: false,
                        readback_cause: None,
                        opened: false,
                        identity: None,
                        last_write: None,
                    };
                    if pending.remaining == 0 {
                        this.queue_completed(pending, None)?;
                    } else {
                        this.pending.insert(index, pending);
                    }
                }
                _ => unreachable!("preflight validates file types"),
            }
        }
        this.flush_ready()?;
        this.progress.phase = "streaming".into();
        this.emit_progress(true)?;
        Ok(this)
    }

    fn mark_published(&mut self, index: usize, destination: PathBuf, reused: bool) -> Result<()> {
        self.transaction.release_entry_chunks(index)?;
        self.transaction.published_entries.insert(index);
        self.critical.remove(&index);
        self.report.destinations.push(destination);
        if reused {
            self.report.reused_entries += 1;
            self.progress.reused_entries += 1;
        } else {
            self.report.published_entries += 1;
        }
        self.progress.completed_entries += 1;
        self.progress.published_bytes += self.transaction.plan.manifest.files[index].size;
        Ok(())
    }

    fn emit_progress(&mut self, force: bool) -> Result<()> {
        if force
            || self
                .last_progress
                .is_none_or(|last| last.elapsed() >= Duration::from_millis(500))
        {
            self.verification.snapshot(&mut self.progress);
            self.progress.io.overlap_file_syncs = self.overlap_file_syncs;
            self.progress.io.assembly_queue_wait_us = self.queue_wait_us.load(Ordering::Relaxed);
            self.decode_stats.snapshot(&mut self.progress.io);
            self.retention.snapshot(&mut self.progress.io);
            self.progress.io.inline_verified_bytes = self
                .progress
                .verified_bytes
                .saturating_sub(self.progress.io.readback_bytes);
            self.scheduling_stats.snapshot(&mut self.progress.io);
            // Absolute runtime paths become usable only at the commit barrier.
            self.progress.ready_to_launch =
                self.critical.is_empty() && self.transaction.runtime_relocation.is_none();
            self.progress.elapsed_ms =
                self.started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
            (self.on_progress)(self.progress.clone())?;
            self.last_progress = Some(Instant::now());
        }
        Ok(())
    }

    fn admit_hasher(&mut self, index: usize, offset: u64) -> Result<()> {
        let pending = self
            .pending
            .get(&index)
            .ok_or_else(|| StateError::Integrity("missing pending restore file".into()))?;
        if pending.tree_size != 0
            || pending.readback
            || pending.hasher.is_some()
            || offset != pending.cursor
        {
            return Ok(());
        }
        // Whole-file placement computes a one-shot digest directly.
        if pending.remaining == 1 && pending.gaps.is_none() {
            return Ok(());
        }
        if self.active_hashers.len() == MAX_ACTIVE_HASHERS {
            // An out-of-order file already needs its suffix read back, so
            // keeping its slot saves only the prefix. FIFO breaks ties.
            let files = &self.transaction.plan.manifest.files;
            let (position, saved) = self
                .active_hashers
                .iter()
                .enumerate()
                .filter_map(|(position, id)| {
                    // Leased files own their running hash until the write returns.
                    let file = self.pending.get(id)?;
                    Some((
                        position,
                        if file.readback {
                            file.cursor
                        } else {
                            files[*id].size
                        },
                    ))
                })
                .min_by_key(|&(_, saved)| saved)
                .expect("full hash budget");
            let evicted = if files[index].size < saved {
                index
            } else {
                self.active_hashers.remove(position).expect("active hasher")
            };
            let pending = self
                .pending
                .get_mut(&evicted)
                .expect("active incomplete hasher");
            pending.hasher = None;
            pending.gaps = None;
            pending.readback = true;
            pending
                .readback_cause
                .get_or_insert(ReadbackCause::HashEviction);
            if let Some(feedback) = &self.scheduling_feedback {
                feedback.observe(evicted, true, false);
            }
            self.progress.io.hash_state_evictions += 1;
            if evicted == index {
                return Ok(());
            }
        }
        self.pending.get_mut(&index).expect("pending file").hasher =
            Some(Box::new(blake3::Hasher::new()));
        self.active_hashers.push_back(index);
        self.progress.io.peak_active_hashers = self
            .progress
            .io
            .peak_active_hashers
            .max(self.active_hashers.len() as u64);
        Ok(())
    }

    fn queue_completed(
        &mut self,
        pending: PendingFile,
        digest: Option<blake3::Hash>,
    ) -> Result<()> {
        let size = pending.received;
        while self.unpublished_files != 0
            && (self.unpublished_files >= MAX_UNPUBLISHED_FILES
                || self.unpublished_bytes.saturating_add(size) > MAX_UNPUBLISHED_BYTES)
        {
            self.wait_for_publication(true)?;
        }
        self.assembled_since.get_or_insert_with(Instant::now);
        self.assembled_bytes += size;
        self.assembled.push((pending, digest));
        self.unpublished_files += 1;
        self.unpublished_bytes += size;
        self.progress.io.peak_unpublished_files = self
            .progress
            .io
            .peak_unpublished_files
            .max(self.unpublished_files as u64);
        self.progress.io.peak_unpublished_bytes = self
            .progress
            .io
            .peak_unpublished_bytes
            .max(self.unpublished_bytes);
        self.dispatch_if_due()
    }

    fn can_overlap(&self) -> bool {
        self.overlap_file_syncs && !self.governor.writes.staged()
    }

    fn dispatch_if_due(&mut self) -> Result<()> {
        if self.assembly_due()
            || (self.can_overlap()
                && self.verifying_files != 0
                && self.verifying_files < self.verification.workers())
        {
            self.dispatch_assembled()?;
        }
        Ok(())
    }

    fn assembly_due(&self) -> bool {
        self.assembled.len() >= PUBLICATION_BATCH
            || self.assembled_bytes >= PUBLICATION_BYTES
            || self
                .assembled_since
                .is_some_and(|since| since.elapsed() >= self.publication_delay)
    }

    fn dispatch_assembled(&mut self) -> Result<()> {
        if self.publishing.is_some()
            || self.assembled.is_empty()
            || (!self.can_overlap() && self.writes.active != 0)
        {
            return Ok(());
        }
        if self.can_overlap()
            && self.verifying_files != 0
            && self.verifying_files < self.verification.workers()
        {
            // A result may have arrived since tick's last collection. Do not
            // put a fresh refill ahead of files already waiting to publish.
            self.collect_verified(Duration::ZERO)?;
        }
        if !self.ready.is_empty()
            || (self.verifying_files != 0
                && (!self.can_overlap() || self.verifying_files >= self.verification.workers()))
        {
            return Ok(());
        }
        // Give the filesystem a window of small writes before starting flushes.
        // Linux can refill idle workers behind a slow peer, but ONLY after the
        // ready subset has published. APFS retains whole, staged cohorts.
        let slots = PUBLICATION_BATCH.saturating_sub(self.verifying_files);
        let mut count = 0;
        let mut bytes = 0u64;
        for (pending, _) in self.assembled.iter().take(slots) {
            if count != 0 && bytes.saturating_add(pending.received) > PUBLICATION_BYTES {
                break;
            }
            count += 1;
            bytes += pending.received;
        }
        if count == 0 {
            return Ok(());
        }
        if self.verifying_files != 0 {
            self.progress.io.verification_refill_batches += 1;
        }
        self.verifying_files += count;
        for (pending, digest) in self.assembled.drain(..count) {
            let file = &self.transaction.plan.manifest.files[pending.planned.manifest_index];
            self.verification
                .submit(VerificationTask::new(pending, file, digest))?;
        }
        self.assembled_bytes -= bytes;
        if self.assembled.is_empty() {
            self.assembled_since = None;
        }
        Ok(())
    }

    fn collect_verified(&mut self, mut timeout: Duration) -> Result<()> {
        if self.publishing.is_some() {
            return Ok(());
        }
        while self.ready.len() < self.verifying_files {
            let Some(verified) = self.verification.receive(timeout)? else {
                break;
            };
            self.ready_since.get_or_insert_with(Instant::now);
            self.ready_bytes += verified.pending.received;
            self.ready.push(verified);
            timeout = Duration::ZERO;
        }
        Ok(())
    }

    fn publication_due(&self) -> bool {
        if self.ready.is_empty() {
            return false;
        }
        self.ready.len() == self.verifying_files
            || (self.overlap_file_syncs
                && (self.ready_bytes >= PUBLICATION_BYTES
                    || self
                        .ready_since
                        .is_some_and(|since| since.elapsed() >= self.publication_delay)
                    // Publish the ready majority before refilling idle workers,
                    // instead of holding both windows behind one slow file.
                    // Capacity pressure alone must not turn a queued cohort
                    // into one directory barrier per completed tiny file.
                    || (self.verifying_files - self.ready.len() < self.verification.workers()
                        && (self.assembly_due()
                            || self.unpublished_files >= MAX_UNPUBLISHED_FILES
                            || self.unpublished_bytes >= MAX_UNPUBLISHED_BYTES))))
    }

    // Called for incoming data AND idle receive timeouts. A slow pack must not
    // keep a small completed batch unpublished indefinitely.
    fn rebalance(&mut self, terminal: bool) {
        if self.scheduling_feedback.is_some()
            && (terminal || Instant::now() >= self.governor.deadline())
        {
            self.retention.snapshot(&mut self.progress.io);
            let io = &mut self.progress.io;
            self.scheduling_stats.pressure(
                io,
                self.governor.backlog >= self.writes.limit
                    || self.unpublished_files >= MAX_UNPUBLISHED_FILES * 3 / 4
                    || self.unpublished_bytes >= MAX_UNPUBLISHED_BYTES * 3 / 4,
            );
        }
        self.governor.update(
            &self.verification.jobs,
            &mut self.progress.io,
            self.unpublished_files + self.writes.files,
            self.unpublished_bytes.saturating_add(self.writes.bytes),
            self.ready.len(),
            terminal,
        );
    }

    fn tick(&mut self) -> Result<()> {
        if self
            .publishing
            .as_mut()
            .is_some_and(|epoch| epoch.batch.ready())
        {
            self.join_publication()?;
        }
        self.collect_verified(Duration::ZERO)?;
        self.rebalance(false);
        if self.publication_due() {
            self.publish_ready()?;
        }
        self.dispatch_if_due()?;
        self.emit_progress(false)
    }

    fn wait_for_publication(&mut self, capacity_pressure: bool) -> Result<()> {
        if self.publishing.is_some() {
            return self.join_publication();
        }
        self.dispatch_assembled()?;
        let started = Instant::now();
        loop {
            // A parked verifier must not freeze provider admission for a
            // whole publication interval. Early wakes do not force a flush.
            self.collect_verified(
                self.governor
                    .deadline()
                    .saturating_duration_since(Instant::now()),
            )?;
            self.rebalance(false);
            if self.publication_due()
                || (capacity_pressure
                    && self.overlap_file_syncs
                    && !self.ready.is_empty()
                    && self.verifying_files - self.ready.len() < self.verification.workers())
            {
                break;
            }
            self.emit_progress(false)?;
        }
        let waited = elapsed_us(started);
        self.progress.io.publication_wait_us += waited;
        if capacity_pressure {
            self.progress.io.publication_capacity_wait_us += waited;
        } else {
            self.progress.io.publication_drain_wait_us += waited;
        }
        self.apply_time += started.elapsed();
        self.publish_ready()
    }

    fn flush_ready(&mut self) -> Result<()> {
        while self.unpublished_files != 0 {
            self.wait_for_publication(false)?;
        }
        Ok(())
    }

    fn publish_ready(&mut self) -> Result<()> {
        let started = Instant::now();
        let result = self.begin_publication();
        self.progress.io.publication_owner_us += elapsed_us(started);
        result
    }

    fn begin_publication(&mut self) -> Result<()> {
        if self.ready.is_empty() {
            return Ok(());
        }
        self.rebalance(false);
        let started = Instant::now();
        // Already-admitted syncs may finish, but queued tasks and verifiers
        // finishing readback cannot admit new fsyncs during rename/barriers.
        // The owned guard also resumes workers on every error/unwind path.
        let publication = self.verification.pause_file_syncs()?;
        let ready = std::mem::take(&mut self.ready);
        // Combined sync workers can be inside the pause gate. Never wait for
        // a worker from that pool unless the entire cohort has returned.
        let width =
            if self.verification.durability_workers() != 0 || ready.len() == self.verifying_files {
                self.verification.local_workers()
            } else {
                1
            };
        let rename_started = Instant::now();
        let shards = width.min(ready.len().div_ceil(8));
        if self.can_overlap()
            && self.writes.limit > 1
            && !self.governor.draining
            && width > 1
            && (shards > 1 || self.writes.active != 0 || self.governor.backlog != 0)
        {
            self.progress.io.overlapped_publications += 1;
            // Keep accepting unrelated placements while this cohort renames.
            // Its bytes and file credits stay charged until the barrier.
            let batch = self.verification.jobs.start(ready, shards, publish_file);
            self.publishing = Some(dispatch::Publishing {
                batch,
                pause: publication,
                started,
                rename_started,
                width,
            });
            return Ok(());
        }
        let ready = self
            .verification
            .jobs
            .publish(ready, shards, publish_file)?;
        self.complete_publication(ready, publication, started, rename_started, width)
    }

    fn join_publication(&mut self) -> Result<()> {
        let epoch = self.publishing.take().expect("publication in flight");
        let joined = Instant::now();
        let ready = epoch.batch.join()?;
        let wait = elapsed_us(joined);
        let io = &mut self.progress.io;
        io.publication_join_us += wait;
        io.publication_max_join_us = io.publication_max_join_us.max(wait);
        let result = self.complete_publication(
            ready,
            epoch.pause,
            epoch.started,
            epoch.rename_started,
            epoch.width,
        );
        self.progress.io.publication_owner_us += elapsed_us(joined);
        result
    }

    fn complete_publication(
        &mut self,
        ready: Vec<VerifiedFile>,
        publication: verification::PublicationPause,
        started: Instant,
        rename_started: Instant,
        width: usize,
    ) -> Result<()> {
        let mut parents = BTreeSet::new();
        for verified in &ready {
            let pending = &verified.pending;
            parents.insert(
                pending
                    .planned
                    .destination
                    .parent()
                    .expect("validated parent")
                    .to_path_buf(),
            );
        }
        self.progress.io.rename_us += elapsed_us(rename_started);
        let directory_started = Instant::now();
        // Coalesce parents across this verified subset before acknowledging any
        // publication. No new sync cohort starts before the directory barrier.
        {
            let count = parents.len();
            if count == 1 {
                fs::File::open(parents.pop_first().unwrap())?.sync_all()?;
            } else {
                self.verification
                    .jobs
                    .publish(parents.into_iter().collect(), width, |parent| {
                        fs::File::open(&*parent)?.sync_all()?;
                        Ok(())
                    })?;
            }
            self.progress.io.directory_syncs += count as u64;
        }
        self.progress.io.directory_sync_us += elapsed_us(directory_started);
        // File and directory barriers are complete. Result accounting only
        // touches this durable subset; let unrelated partials start syncing.
        // Keep every identity check below, including checks after this boundary.
        drop(publication);
        self.progress.io.publication_pause_us += elapsed_us(started);
        let accounting_started = Instant::now();
        self.progress.io.publication_batches += 1;
        if self.overlap_file_syncs && self.verification.durability_workers() != 0 {
            self.progress.io.staged_write_batches += u64::from(self.governor.writes.staged());
            // A straggler must not hold a staged cohort behind a slow peer.
            // Keep partial publication, deadlines and rolling refills live.
            if ready.len() < self.verifying_files {
                self.governor.writes.resume();
            } else if self.governor.writes.published(Instant::now()) {
                self.progress.io.write_pressure_backoffs += 1;
            }
        }
        if ready.len() < self.verifying_files {
            self.progress.io.partial_publication_batches += 1;
        }
        self.unpublished_files -= ready.len();
        self.unpublished_bytes -= self.ready_bytes;
        self.ready_bytes = 0;
        self.ready_since = None;
        self.verifying_files -= ready.len();
        for verified in ready {
            let pending = verified.pending;
            let metadata = fs::symlink_metadata(&pending.planned.destination)?;
            let identity = VerifiedIdentity::from_metadata(&metadata);
            if !metadata.is_file() || verified.identity != identity {
                return Err(StateError::Integrity(
                    "restored file changed during publication".into(),
                ));
            }
            self.transaction
                .verified_files
                .insert(pending.planned.manifest_index, identity);
            self.transaction.clear_partial(&pending.partial)?;
            self.mark_published(
                pending.planned.manifest_index,
                pending.planned.destination,
                false,
            )?;
        }
        self.apply_time += started.elapsed();
        self.progress.io.publication_accounting_us += elapsed_us(accounting_started);
        self.emit_progress(false)
    }

    fn finish(mut self) -> Result<PipelineReport> {
        self.governor.draining = true;
        self.rebalance(true);
        while self.writes.active != 0 {
            self.join_write()?;
        }
        self.flush_ready()?;
        if !self.pending.is_empty() || !self.consumers.is_empty() {
            return Err(StateError::Integrity(
                "restore ended before every file was reconstructed".into(),
            ));
        }
        for tombstone in &self.tombstones {
            tombstone.apply()?;
        }
        self.transaction.tombstones_applied = true;
        self.emit_progress(true)?;
        Ok(PipelineReport {
            restore: self.report,
            apply_duration_ms: self.apply_time.as_millis().min(u128::from(u64::MAX)) as u64,
            pipeline_duration_ms: self.started.elapsed().as_millis().min(u128::from(u64::MAX))
                as u64,
            packs_downloaded: 0,
            io: self.progress.io,
        })
    }
}

struct PackJob {
    id: String,
    entries: Vec<PackIndexEntry>,
    size: u64,
    priority: RestorePriority,
    first_use: (usize, usize),
    selected_chunk_references: u64,
    selected_plaintext_bytes: u64,
}

fn pack_jobs(
    plan: &RestorePlan,
    priorities: &RestorePriorityPlan,
    index: &[PackIndexEntry],
    fallback: Option<&BTreeSet<String>>,
    eligible: impl Fn(usize) -> bool,
) -> Result<Vec<PackJob>> {
    let mut by_hash = BTreeMap::new();
    let mut sizes = BTreeMap::<&str, u64>::new();
    // One index build, not a full scan/hash of every local chunk at each tier.
    for entry in index {
        let end = entry
            .offset
            .checked_add(12 + entry.nonce.len() as u64 + u64::from(entry.ciphertext_len))
            .ok_or_else(|| StateError::Integrity("pack length overflow".into()))?;
        if end > PACK_MAX {
            return Err(StateError::Integrity("pack exceeds format limit".into()));
        }
        sizes
            .entry(entry.pack_id.as_str())
            .and_modify(|size| *size = (*size).max(end))
            .or_insert(end);
        by_hash
            .entry(entry.chunk_hash.as_str())
            .or_insert((entry, false));
    }
    let mut grouped = BTreeMap::<&str, PackJob>::new();
    for planned in &priorities.entries {
        if !eligible(planned.manifest_index) {
            continue;
        }
        for (chunk_index, chunk) in plan.manifest.files[planned.manifest_index]
            .chunks
            .iter()
            .enumerate()
        {
            if fallback.is_some_and(|needed| !needed.contains(&chunk.hash)) {
                continue;
            }
            let (entry, selected) = by_hash.get_mut(chunk.hash.as_str()).ok_or_else(|| {
                StateError::Integrity("manifest chunk absent from pack index".into())
            })?;
            let entry = *entry;
            let job = grouped
                .entry(entry.pack_id.as_str())
                .or_insert_with(|| PackJob {
                    id: entry.pack_id.clone(),
                    entries: Vec::new(),
                    size: sizes[entry.pack_id.as_str()],
                    priority: planned.priority,
                    first_use: (planned.manifest_index, chunk_index),
                    selected_chunk_references: 0,
                    selected_plaintext_bytes: 0,
                });
            // The pending-file bitmap selects every occurrence. Keep just
            // one decoder record even for same-file and cross-file fan-out.
            if !*selected {
                job.entries.push(entry.clone());
                *selected = true;
            }
            job.selected_chunk_references = job.selected_chunk_references.saturating_add(1);
            job.selected_plaintext_bytes = job.selected_plaintext_bytes.saturating_add(chunk.size);
            let first_use = (planned.manifest_index, chunk_index);
            if (planned.priority, first_use) < (job.priority, job.first_use) {
                job.priority = planned.priority;
                job.first_use = first_use;
            }
        }
    }
    if fallback.is_some_and(|needed| {
        needed
            .iter()
            .any(|hash| !matches!(by_hash.get(hash.as_str()), Some((_, true))))
    }) {
        return Err(StateError::Integrity("missing indexed chunk".into()));
    }
    drop(by_hash);
    let mut jobs = grouped.into_values().collect::<Vec<_>>();
    // Capture packs follow manifest/file/chunk order, whereas their UUIDs are
    // random. The earliest use in the highest-priority tier preserves locality
    // without a barrier between downloads or extra plaintext buffering.
    jobs.sort_by_key(|job| (job.priority, job.first_use));
    for job in &mut jobs {
        job.entries.sort_by_key(|entry| entry.offset);
    }
    Ok(jobs)
}

enum AssemblyMessage {
    Chunk(String, Vec<u8>, Arc<decode::Fence>),
    Scheduling(Arc<scheduler::Feedback>),
    Flush,
    Finalize,
    Commit,
    Abort,
}

/// Dropping a cancelled future joins the worker *before* rollback may be observed.
/// It can never publish to destinations after the operation has terminated.
struct AssemblyGuard {
    thread: Option<std::thread::JoinHandle<()>>,
    sender: tokio::sync::mpsc::Sender<AssemblyMessage>,
    cancelled: Arc<AtomicBool>,
}

impl Drop for AssemblyGuard {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        let _ = self.sender.try_send(AssemblyMessage::Abort);
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct PackObserver<'a> {
    journal: DownloadJournal<'a>,
    key: String,
}
impl DownloadObserver for PackObserver<'_> {
    fn transfer_started(&self) -> Result<()> {
        self.journal
            .db
            .set_sync_journal_state(
                self.journal.operation_id,
                &self.key,
                noland_state_core::SyncJournalState::InProgress,
                None,
                None,
            )
            .map(|_| ())
    }

    fn transfer_retrying(&self, reason: &str) -> Result<()> {
        self.journal
            .db
            .set_sync_journal_state(
                self.journal.operation_id,
                &self.key,
                noland_state_core::SyncJournalState::RetryScheduled,
                Some(reason),
                None,
            )
            .map(|_| ())
    }

    fn transfer_progress(&self, bytes: u64) -> Result<()> {
        // Keep transfer bytes separate from the generic file publication counter.
        self.journal
            .db
            .update_sync_journal_progress(self.journal.operation_id, &self.key, bytes)
            .map(|_| ())
    }

    fn transfer_progress_with_diagnostics(
        &self,
        bytes: u64,
        diagnostics: &StreamTransferDiagnostics,
    ) -> Result<()> {
        self.journal
            .db
            .update_sync_journal_stream_progress(
                self.journal.operation_id,
                &self.key,
                bytes,
                &serde_json::to_value(diagnostics)?,
            )
            .map(|_| ())
    }
}

struct ScratchGuard(PathBuf);
impl Drop for ScratchGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.0);
    }
}

#[allow(clippy::too_many_arguments)]
async fn stream_pack(
    policy: ranges::Policy,
    provider: &dyn SharedStorageProvider,
    master: &MasterKey,
    plan: &RestorePlan,
    job: PackJob,
    sender: &tokio::sync::mpsc::Sender<AssemblyMessage>,
    journal: Option<DownloadJournal<'_>>,
    queue_wait_us: &Arc<AtomicU64>,
    decode_stats: &Arc<DecodeStats>,
) -> Result<()> {
    let key = pack_key(&job.id);
    let scratch = ScratchGuard(
        plan.staging
            .join("packs")
            .join(format!("{}.stream.partial", job.id)),
    );
    let observer = journal.map(|journal| PackObserver {
        journal,
        key: key.clone(),
    });
    if let Some(journal) = journal {
        journal.db.start_sync_journal_item(
            journal.operation_id,
            &key,
            ContentObjectKind::Pack,
            SyncDirection::Download,
            Some(&scratch.0.to_string_lossy()),
            Some(&key),
            None,
        )?;
    }
    let result = ranges::fetch(
        policy,
        provider,
        &RemoteKey::new(&key),
        &scratch.0,
        job,
        master,
        sender,
        queue_wait_us,
        decode_stats,
        observer.as_ref().map(|o| o as &dyn DownloadObserver),
    )
    .await;
    if let Some(journal) = journal {
        match &result {
            Ok(bytes) => {
                journal
                    .db
                    .complete_streamed_pack(journal.operation_id, &key, *bytes)?;
            }
            Err(error) => {
                let _ = journal.db.fail_sync_journal_item(
                    journal.operation_id,
                    &key,
                    &error.to_string(),
                );
            }
        }
    }
    result.map(|_| ())
}

/// Rolling concurrency, additionally bounded in bytes. Completed slots refill
/// immediately instead of waiting for the slowest member of a download batch.
#[cfg(test)]
async fn run_weighted<T, Fut: Future<Output = Result<()>>>(
    jobs: Vec<(T, u64)>,
    limit: usize,
    budget: u64,
    mut operation: impl FnMut(T) -> Fut,
) -> Result<()> {
    let max_weight = jobs.iter().map(|(_, size)| *size).max().unwrap_or(0);
    let mut jobs = jobs.into_iter().peekable();
    run_admitted(
        limit,
        budget,
        max_weight,
        |available| {
            let (_, size) = jobs.peek()?;
            if *size > available {
                return None;
            }
            jobs.next()
        },
        &mut operation,
    )
    .await
}

/// Both schedulers use precisely the same rolling slot/byte admission and
/// future ownership. Candidate selection cannot create a download batch barrier
/// or outlive decoder cancellation/join on any error path.
#[cfg(test)]
async fn run_admitted<T, Fut: Future<Output = Result<()>>>(
    limit: usize,
    budget: u64,
    max_weight: u64,
    select: impl FnMut(u64) -> Option<(T, u64)>,
    operation: impl FnMut(T) -> Fut,
) -> Result<()> {
    run_controlled(None, limit, budget, max_weight, select, operation).await
}

async fn run_controlled<T, Fut: Future<Output = Result<()>>>(
    control: Option<&dispatch::Control>,
    limit: usize,
    budget: u64,
    max_weight: u64,
    mut select: impl FnMut(u64) -> Option<(T, u64)>,
    mut operation: impl FnMut(T) -> Fut,
) -> Result<()> {
    if limit == 0 || budget == 0 || max_weight > budget {
        return Err(StateError::Invalid(
            "invalid weighted restore admission".into(),
        ));
    }
    let mut active: Vec<(u64, Pin<Box<Fut>>)> = Vec::new();
    let mut used = 0u64;
    loop {
        let target = control.map_or(limit, |c| c.downloads().min(limit));
        while active.len() < target {
            let Some((job, size)) = select(budget - used) else {
                break;
            };
            if size > max_weight || size > budget - used {
                return Err(StateError::Invalid(
                    "invalid weighted restore admission".into(),
                ));
            }
            used += size;
            active.push((size, Box::pin(operation(job))));
        }
        if active.is_empty() {
            break;
        }
        let completion = poll_fn(|cx| {
            for (index, (_, future)) in active.iter_mut().enumerate() {
                if let Poll::Ready(result) = future.as_mut().poll(cx) {
                    return Poll::Ready((index, result));
                }
            }
            Poll::Pending
        });
        let (index, result) = match control {
            Some(c) if target < limit => tokio::select! {
                biased;
                result = completion => result,
                _ = c.changed.notified() => continue,
            },
            _ => completion.await,
        };
        // Preserve poll order across refills: swapping the newest future
        // to the front can strand a middle peer behind every fast pack.
        let (size, _) = active.remove(index);
        used -= size;
        result?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub async fn restore_pipelined(
    provider: &dyn SharedStorageProvider,
    master: &MasterKey,
    plan: impl Into<SharedRestorePlan>,
    index: &[PackIndexEntry],
    roots: &LogicalRootMap,
    db: Option<&StateDb>,
    journal: Option<DownloadJournal<'_>>,
    options: PipelineOptions,
    on_progress: impl FnMut(PipelineProgress) -> Result<()> + Send,
) -> Result<PipelineReport> {
    restore_pipelined_for_resources(
        provider,
        master,
        plan,
        index,
        roots,
        db,
        journal,
        options,
        WorkerResources::detect(),
        on_progress,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn restore_pipelined_for_resources(
    provider: &dyn SharedStorageProvider,
    master: &MasterKey,
    plan: impl Into<SharedRestorePlan>,
    index: &[PackIndexEntry],
    roots: &LogicalRootMap,
    db: Option<&StateDb>,
    journal: Option<DownloadJournal<'_>>,
    requested: PipelineOptions,
    resources: WorkerResources,
    on_progress: impl FnMut(PipelineProgress) -> Result<()> + Send,
) -> Result<PipelineReport> {
    restore_pipelined_with_scheduler(
        provider,
        master,
        plan,
        index,
        roots,
        db,
        journal,
        requested,
        resources,
        scheduler::Mode::Coordinated,
        on_progress,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn restore_pipelined_with_scheduler(
    provider: &dyn SharedStorageProvider,
    master: &MasterKey,
    plan: impl Into<SharedRestorePlan>,
    index: &[PackIndexEntry],
    roots: &LogicalRootMap,
    db: Option<&StateDb>,
    journal: Option<DownloadJournal<'_>>,
    requested: PipelineOptions,
    resources: WorkerResources,
    scheduling_mode: scheduler::Mode,
    mut on_progress: impl FnMut(PipelineProgress) -> Result<()> + Send,
) -> Result<PipelineReport> {
    // Normalize the operation policy while retaining each explicit upper bound
    // when resources or pressure changed during manifest/index preparation.
    let (options, admission_io) = requested.resolve(resources, provider)?;
    let setup_start = Instant::now();
    let scheduling_budget = admission_io.scheduling_memory_budget_bytes;
    let reorder_limit = admission_io.reorder_budget_bytes;
    let scheduling_stats = Arc::new(scheduler::Stats::default());
    let worker_scheduling_stats = Arc::clone(&scheduling_stats);
    let plan = plan.into();
    // Lease one record per active writer out of the existing input budget;
    // the original assembler already owned one record outside the queue.
    let lanes = options
        .reconstruction_workers
        .min(options.buffered_chunks)
        .clamp(1, 8);
    let (sender, mut receiver) = tokio::sync::mpsc::channel(options.buffered_chunks + 1 - lanes);
    let (progress_tx, mut progress_rx) = tokio::sync::mpsc::channel(32);
    let (init_tx, init_rx) = tokio::sync::oneshot::channel();
    let (result_tx, result_rx) = tokio::sync::oneshot::channel();
    let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
    let cancelled = Arc::new(AtomicBool::new(false));
    let worker_cancelled = Arc::clone(&cancelled);
    let worker_plan = plan.clone();
    let worker_roots = roots.clone();
    let worker_db = db.cloned();
    let queue_wait_us = Arc::new(AtomicU64::new(0));
    let worker_queue_wait_us = Arc::clone(&queue_wait_us);
    let decode_stats = Arc::new(DecodeStats::default());
    let worker_decode_stats = Arc::clone(&decode_stats);
    let thread = std::thread::spawn(move || {
        let result = (|| {
            // This restore-owned thread only runs the timer while awaiting input.
            // Idle downloads must still publish small ready batches and observe
            // cancellation; no filesystem work runs on the caller's async runtime.
            let receiver_runtime = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()?;
            let mut transaction = RestoreTransaction::with_priorities(
                &worker_plan,
                &worker_roots,
                worker_db.as_ref(),
                worker_plan.priority_plan(),
                false,
            );
            let pipeline_started = Instant::now();
            let mut pipeline = match Pipeline::with_io(
                &mut transaction,
                options.reconstruction_workers,
                admission_io,
                |sample| {
                    if worker_cancelled.load(Ordering::Acquire) {
                        return Err(StateError::Storage("restore cancelled".into()));
                    }
                    let _ = progress_tx.try_send(sample);
                    Ok(())
                },
            ) {
                Ok(pipeline) => pipeline,
                Err(error) => {
                    let _ = init_tx.send(Err(StateError::Storage(error.to_string())));
                    return Err(error);
                }
            };
            pipeline.writes.limit = lanes.min(pipeline.verification.local_workers());
            let mut held = VecDeque::with_capacity(pipeline.writes.limit);
            pipeline.rebalance(true);
            pipeline.queue_wait_us = worker_queue_wait_us;
            let _ = worker_decode_stats
                .jobs
                .set(Arc::downgrade(&pipeline.verification.jobs));
            pipeline.decode_stats = worker_decode_stats;
            pipeline.scheduling_stats = worker_scheduling_stats;
            let eligible = scheduler::Eligibility::new(
                worker_plan.manifest.files.len(),
                pipeline.pending.keys().copied(),
            );
            // Only oversized manifests lack a precise bitmap. They still
            // require exact hash filtering to exclude already reused files.
            let needed = (!eligible.precise())
                .then(|| pipeline.consumers.keys().cloned().collect::<BTreeSet<_>>());
            pipeline.scheduling_stats.preflight(&eligible);
            init_tx
                .send(Ok((
                    needed,
                    eligible,
                    Arc::clone(&pipeline.verification.jobs.control),
                )))
                .map_err(|_| StateError::Storage("restore cancelled".into()))?;
            loop {
                if worker_cancelled.load(Ordering::Acquire) {
                    return Err(StateError::Storage("restore cancelled".into()));
                }
                pipeline.governor.backlog = receiver.len() + held.len();
                let message = if let Some(message) =
                    pipeline.next_placement(&mut held, &mut receiver)?
                {
                    Some(message)
                } else {
                    if pipeline.writes.active == 0 && pipeline.publishing.is_some() {
                        pipeline.join_publication()?;
                        pipeline.tick()?;
                        continue;
                    }
                    let input_started = Instant::now();
                    let waiting_for_input = pipeline.writes.active == 0;
                    let received = receiver_runtime.block_on(async {
                        tokio::select! {
                            biased;
                            result = pipeline.writes.rx.recv(), if !waiting_for_input => {
                                pipeline.accept_write(result)?;
                                Ok::<_, StateError>(None)
                            }
                            message = receiver.recv() => Ok(Some(message)),
                            _ = tokio::time::sleep_until(pipeline.governor.deadline().into()) => {
                                pipeline.progress.io.assembly_input_timeouts += 1;
                                Ok(None)
                            }
                        }
                    })?;
                    if waiting_for_input {
                        pipeline.progress.io.assembly_input_wait_us += elapsed_us(input_started);
                    }
                    let Some(message) = received else {
                        // Exclude verification and publication work from input wait.
                        if waiting_for_input || Instant::now() >= pipeline.governor.deadline() {
                            pipeline.tick()?;
                        }
                        continue;
                    };
                    match message {
                        Some(msg) => match pipeline.route_placement(&mut held, msg)? {
                            Some(ready) => Some(ready),
                            None => continue,
                        },
                        None => None,
                    }
                };
                match message {
                    Some(AssemblyMessage::Chunk(hash, plain, fence)) => {
                        pipeline.schedule_record(&hash, plain, Some(fence))?
                    }
                    Some(AssemblyMessage::Scheduling(feedback)) => {
                        pipeline.scheduling_feedback = Some(feedback);
                    }
                    // Pack completion is not a barrier between assembly and fsync.
                    Some(AssemblyMessage::Flush) => {
                        pipeline.dispatch_assembled()?;
                        pipeline.tick()?;
                    }
                    Some(AssemblyMessage::Finalize) => break,
                    Some(AssemblyMessage::Commit) => {
                        return Err(StateError::Invalid(
                            "restore commit before final validation".into(),
                        ))
                    }
                    Some(AssemblyMessage::Abort) | None => {
                        return Err(StateError::Storage("restore cancelled".into()))
                    }
                }
            }
            let mut report = pipeline.finish()?;
            transaction.publish_prerequisites(&worker_plan.prerequisites)?;
            ready_tx
                .send(())
                .map_err(|_| StateError::Storage("restore cancelled".into()))?;
            let ack_started = Instant::now();
            let acknowledged = receiver.blocking_recv();
            report.io.commit_ack_wait_us = elapsed_us(ack_started);
            if !matches!(acknowledged, Some(AssemblyMessage::Commit)) {
                return Err(StateError::Storage(
                    "restore cancelled before commit".into(),
                ));
            }
            if worker_cancelled.load(Ordering::Acquire) {
                return Err(StateError::Storage("restore cancelled".into()));
            }
            report.io.commit = transaction.commit_with_metrics()?;
            report.pipeline_duration_ms = pipeline_started
                .elapsed()
                .as_millis()
                .min(u128::from(u64::MAX)) as u64;
            Ok(report)
        })();
        let _ = result_tx.send(result);
    });
    let _guard = AssemblyGuard {
        thread: Some(thread),
        sender: sender.clone(),
        cancelled,
    };
    let (needed, eligible, control) = monitor_progress(
        async {
            init_rx
                .await
                .map_err(|_| StateError::Storage("restore worker failed to initialize".into()))?
        },
        &mut progress_rx,
        &mut on_progress,
    )
    .await?;
    let jobs = pack_jobs(&plan, &plan.priorities, index, needed.as_ref(), |index| {
        eligible.contains(index)
    })?;
    drop(needed);
    let total_packs = jobs.len();
    let policy = ranges::Policy::prepare(
        provider,
        &jobs,
        options.max_parallel_packs,
        options.max_inflight_pack_bytes,
        &decode_stats,
    )
    .await?;
    if let Some(journal) = journal {
        for group in jobs.chunks(512) {
            let mut entries = Vec::with_capacity(group.len());
            for job in group {
                let mut entry = SyncJournalEntry::pending(
                    journal.operation_id,
                    pack_key(&job.id),
                    ContentObjectKind::Pack,
                    SyncDirection::Download,
                );
                entry.size = Some(job.size);
                // A small compressed/deduplicated object can represent far more
                // destination work. These are selected-manifest references, not a
                // claim that already-reused files will be rewritten.
                entry.detail_json = serde_json::json!({"stream_plan": {
                    "indexed_ciphertext_bytes": job.size,
                    "selected_ciphertext_bytes": ranges::selected(job)?,
                    "requested_records": job.entries.len(),
                    "unique_plaintext_bytes": job.entries.iter().map(|entry| u64::from(entry.plaintext_len)).sum::<u64>(),
                    "selected_chunk_references": job.selected_chunk_references,
                    "selected_plaintext_bytes": job.selected_plaintext_bytes,
                }});
                entries.push(entry);
            }
            journal.db.upsert_sync_journal_batch(&entries)?;
        }
    }
    let mut scheduler = scheduler::Scheduler::new(
        jobs,
        &plan,
        eligible.iter(),
        scheduling_mode,
        if eligible.precise() {
            scheduling_budget
        } else {
            0
        },
        scheduling_stats,
    );
    scheduler.limits(options.max_parallel_packs, reorder_limit);
    drop(eligible);
    if let Some(feedback) = scheduler.feedback() {
        sender
            .send(AssemblyMessage::Scheduling(feedback))
            .await
            .map_err(|_| StateError::Storage("restore assembly stopped".into()))?;
    }
    let pack_weight = if provider.supports_streaming_downloads() {
        // Same admission as the baseline: pipes retain records, not whole packs.
        DECODER_RECORD_BYTES
    } else {
        PACK_MAX
    };
    let transfer_start = Instant::now();
    let transfer = run_controlled(
        Some(&control),
        options.max_parallel_packs,
        options.max_inflight_pack_bytes,
        pack_weight,
        |available| {
            if pack_weight > available {
                return None;
            }
            scheduler.next().map(|job| (job, pack_weight))
        },
        |job| {
            stream_pack(
                policy,
                provider,
                master,
                &plan,
                job,
                &sender,
                journal,
                &queue_wait_us,
                &decode_stats,
            )
        },
    );
    let transfer_result = monitor_progress(transfer, &mut progress_rx, &mut on_progress).await;
    let finalize_start = Instant::now();
    let completion_result = if transfer_result.is_ok() {
        async {
            sender
                .send(AssemblyMessage::Finalize)
                .await
                .map_err(|_| StateError::Storage("restore assembly failed".into()))?;
            monitor_progress(
                async {
                    ready_rx
                        .await
                        .map_err(|_| StateError::Storage("restore final validation failed".into()))
                },
                &mut progress_rx,
                &mut on_progress,
            )
            .await?;
            while let Ok(sample) = progress_rx.try_recv() {
                on_progress(sample)?;
            }
            sender
                .send(AssemblyMessage::Commit)
                .await
                .map_err(|_| StateError::Storage("restore assembly stopped".into()))?;
            Ok::<(), StateError>(())
        }
        .await
    } else {
        Ok(())
    };
    if transfer_result.is_err() || completion_result.is_err() {
        _guard.cancelled.store(true, Ordering::Release);
        let _ = sender.try_send(AssemblyMessage::Abort);
    }
    let assembly_result = monitor_progress(
        async {
            result_rx
                .await
                .map_err(|_| StateError::Storage("restore assembly worker panicked".into()))?
        },
        &mut progress_rx,
        &mut on_progress,
    )
    .await;
    // Prefer the assembly error (e.g. ENOSPC or a bad final hash) to a closed pipe.
    let mut report = assembly_result?;
    transfer_result?;
    completion_result?;
    while let Ok(sample) = progress_rx.try_recv() {
        on_progress(sample)?;
    }
    report.packs_downloaded = total_packs;
    // Wall-clock boundaries, unlike overlapping cumulative worker counters.
    report.io.pipeline_setup_us = transfer_start.duration_since(setup_start).as_micros() as u64;
    report.io.pipeline_transfer_us =
        finalize_start.duration_since(transfer_start).as_micros() as u64;
    report.io.pipeline_finalize_us = elapsed_us(finalize_start);
    decode_stats.snapshot(&mut report.io);
    Ok(report)
}

async fn monitor_progress<T>(
    future: impl Future<Output = Result<T>>,
    progress: &mut tokio::sync::mpsc::Receiver<PipelineProgress>,
    callback: &mut (impl FnMut(PipelineProgress) -> Result<()> + Send),
) -> Result<T> {
    tokio::pin!(future);
    loop {
        tokio::select! {
            result = &mut future => return result,
            Some(sample) = progress.recv() => callback(sample)?,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{block_on, crash_test_plan, test_dir, test_file, test_manifest, test_plan};
    use noland_state_core::{AgentPaths, AppIdentity, ChunkRef, PersistenceClass, SemanticRole};
    use noland_storage::LocalStorage;
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::AtomicUsize;

    #[test]
    fn direct_pipeline_handles_out_of_order_shared_chunks_without_a_decrypted_cas() {
        let root = test_dir("pipeline-scatter");
        let a = b"first";
        let b = b"second";
        let payload = [a.as_slice(), b.as_slice(), a.as_slice()].concat();
        let mut file = test_file(
            "game/save.dat",
            PersistenceClass::PersistentState,
            SemanticRole::UserState,
            &payload,
        );
        file.mode = Some(0o640);
        file.chunks = vec![
            ChunkRef {
                hash: noland_cas::blake3_hex(a),
                size: a.len() as u64,
            },
            ChunkRef {
                hash: noland_cas::blake3_hex(b),
                size: b.len() as u64,
            },
            ChunkRef {
                hash: noland_cas::blake3_hex(a),
                size: a.len() as u64,
            },
        ];
        let plan = test_plan(&root, test_manifest(vec![file]));
        let home = root.join("home");
        let roots = LogicalRootMap::from_home(&home);
        let destination = home.join(".local/share/game/save.dat");
        let mut transaction = RestoreTransaction::new(&plan, &roots, None);
        let mut samples = Vec::new();
        let mut pipeline = Pipeline::new(&mut transaction, 2, |sample| {
            samples.push(sample);
            Ok(())
        })
        .unwrap();
        pipeline.consume(&noland_cas::blake3_hex(a), a).unwrap();
        assert!(
            !destination.exists(),
            "an incomplete file cannot be published"
        );
        pipeline.consume(&noland_cas::blake3_hex(a), a).unwrap(); // retry must not write twice
        pipeline.consume(&noland_cas::blake3_hex(b), b).unwrap();
        let report = pipeline.finish().unwrap();
        transaction.commit().unwrap();
        assert_eq!(fs::read(&destination).unwrap(), payload);
        assert_eq!(
            fs::metadata(&destination).unwrap().permissions().mode() & 0o777,
            0o640
        );
        assert_eq!(report.restore.published_entries, 1);
        assert!(samples.last().unwrap().ready_to_launch);
        assert!(samples.last().unwrap().readback_bytes > 0);
        assert_eq!(report.io.out_of_order_files, 1);
        assert_eq!(report.io.readback_bytes, a.len() as u64);
        assert_eq!(report.io.readback_out_of_order_bytes, a.len() as u64);
        assert_eq!(report.io.readback_hash_eviction_bytes, 0);
        assert_eq!(report.io.readback_missing_hash_bytes, 0);
        assert!(samples
            .windows(2)
            .all(|pair| pair[0].completed_entries <= pair[1].completed_entries));
        assert!(!plan.staging.exists());
        assert!(!plan.pack_cache.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn disk_admission_rejects_oversized_restore_before_touching_existing_saves() {
        let root = test_dir("pipeline-disk-admission");
        fs::create_dir_all(&root).unwrap();
        let mut file = test_file(
            "game/save.dat",
            PersistenceClass::PersistentState,
            SemanticRole::UserState,
            b"captured",
        );
        // Represent a legitimate large request without actually filling the disk.
        file.size = noland_state_core::disk::available(&root)
            .unwrap()
            .1
            .saturating_add(1);
        file.chunks[0].size = file.size;
        let plan = test_plan(&root, test_manifest(vec![file]));
        let home = root.join("home");
        let destination = home.join(".local/share/game/save.dat");
        fs::create_dir_all(destination.parent().unwrap()).unwrap();
        fs::write(&destination, b"preserve original save").unwrap();
        let error = block_on(restore_pipelined(
            &LocalStorage::new(root.join("unused-remote")),
            &MasterKey::generate(),
            &plan,
            &[],
            &LogicalRootMap::from_home(&home),
            None,
            None,
            PipelineOptions::default(),
            |_| Ok(()),
        ))
        .unwrap_err();
        assert!(
            error.to_string().contains("insufficient storage"),
            "{error}"
        );
        assert_eq!(fs::read(destination).unwrap(), b"preserve original save");
        assert!(!plan.staging.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn streamed_restore_uses_existing_file_verification_and_no_tier_rescans() {
        let root = test_dir("pipeline-stream");
        let master = MasterKey::generate();
        let payload = b"latest-save";
        let file = test_file(
            "game/save.dat",
            PersistenceClass::PersistentState,
            SemanticRole::UserState,
            payload,
        );
        let packs = noland_pack::pack_chunks(
            &root.join("built"),
            &master,
            vec![(noland_cas::blake3_hex(payload), payload.to_vec())],
            |_| false,
        )
        .unwrap();
        let pack = &packs[0];
        let remote = root.join("remote");
        let remote_pack = remote.join(pack_key(&pack.pack_id));
        fs::create_dir_all(remote_pack.parent().unwrap()).unwrap();
        fs::copy(&pack.path, &remote_pack).unwrap();
        let storage = LocalStorage::new(&remote);
        let home = root.join("home");
        let roots = LogicalRootMap::from_home(&home);
        let first = test_plan(&root.join("first"), test_manifest(vec![file.clone()])).into_shared();
        let report = block_on(restore_pipelined(
            &storage,
            &master,
            &first,
            &pack.entries,
            &roots,
            None,
            None,
            PipelineOptions::default(),
            |_| Ok(()),
        ))
        .unwrap();
        assert_eq!(report.packs_downloaded, 1);
        assert_eq!(
            fs::read(home.join(".local/share/game/save.dat")).unwrap(),
            payload
        );
        assert!(!first.pack_cache.exists());
        fs::remove_file(remote_pack).unwrap();
        let retry = test_plan(&root.join("retry"), test_manifest(vec![file]));
        let report = block_on(restore_pipelined(
            &storage,
            &master,
            &retry,
            &pack.entries,
            &roots,
            None,
            None,
            PipelineOptions::default(),
            |_| Ok(()),
        ))
        .unwrap();
        assert_eq!(report.packs_downloaded, 0);
        assert_eq!(report.restore.reused_entries, 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn asynchronous_publication_waits_for_progress_ack_and_rolls_back_on_cancellation() {
        let root = test_dir("pipeline-worker-cancel");
        let master = MasterKey::generate();
        let payload = b"new captured save";
        let file = test_file(
            "game/save.dat",
            PersistenceClass::PersistentState,
            SemanticRole::UserState,
            payload,
        );
        let packs = noland_pack::pack_chunks(
            &root.join("built"),
            &master,
            vec![(noland_cas::blake3_hex(payload), payload.to_vec())],
            |_| false,
        )
        .unwrap();
        let remote = root.join("remote");
        let remote_pack = remote.join(pack_key(&packs[0].pack_id));
        fs::create_dir_all(remote_pack.parent().unwrap()).unwrap();
        fs::copy(&packs[0].path, remote_pack).unwrap();
        let plan = test_plan(&root, test_manifest(vec![file]));
        let home = root.join("home");
        let destination = home.join(".local/share/game/save.dat");
        fs::create_dir_all(destination.parent().unwrap()).unwrap();
        fs::write(&destination, b"original save").unwrap();
        let db = StateDb::open_in_memory().unwrap();
        db.upsert_app(&AppIdentity::new(
            plan.manifest.app.app_id.clone(),
            "Restore Test",
        ))
        .unwrap();
        let result = block_on(restore_pipelined(
            &LocalStorage::new(remote),
            &master,
            &plan,
            &packs[0].entries,
            &LogicalRootMap::from_home(home),
            Some(&db),
            None,
            PipelineOptions::default(),
            |sample| {
                if sample.completed_entries > 0 {
                    Err(StateError::Storage("cancel at publication boundary".into()))
                } else {
                    Ok(())
                }
            },
        ));
        assert!(result.is_err());
        assert_eq!(fs::read(&destination).unwrap(), b"original save");
        assert!(db
            .list_file_states(&plan.manifest.app.app_id, None)
            .unwrap()
            .is_empty());
        assert!(db
            .associations_for_app(&plan.manifest.app.app_id)
            .unwrap()
            .is_empty());
        assert!(
            !plan.staging.exists(),
            "worker must join and complete rollback before cancellation returns"
        );
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn failed_final_hash_restores_original_save_and_removes_only_restore_paths() {
        let root = test_dir("pipeline-rollback");
        let file = test_file(
            "game/save.dat",
            PersistenceClass::PersistentState,
            SemanticRole::UserState,
            b"correct",
        );
        let plan = test_plan(&root, test_manifest(vec![file]));
        let home = root.join("home");
        let roots = LogicalRootMap::from_home(&home);
        let destination = home.join(".local/share/game/save.dat");
        fs::create_dir_all(destination.parent().unwrap()).unwrap();
        fs::write(&destination, b"preserved-original").unwrap();
        {
            let mut transaction = RestoreTransaction::new(&plan, &roots, None);
            let mut pipeline = Pipeline::new(&mut transaction, 2, |_| Ok(())).unwrap();
            pipeline
                .consume(&noland_cas::blake3_hex(b"correct"), b"corrupt")
                .unwrap();
            assert!(pipeline.finish().is_err());
        }
        assert_eq!(fs::read(destination).unwrap(), b"preserved-original");
        assert!(!plan.staging.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn crash_after_pipelined_publication_recovers_using_durable_batched_intents() {
        let root = test_dir("pipeline-crash");
        let paths = AgentPaths::from_roots(root.join("state"), root.join("run"));
        paths.ensure_dirs().unwrap();
        let file = test_file(
            "new/deep/save.dat",
            PersistenceClass::PersistentState,
            SemanticRole::UserState,
            b"save",
        );
        let plan = crash_test_plan(&paths, test_manifest(vec![file]));
        let home = root.join("home");
        let roots = LogicalRootMap::from_home(&home);
        let destination = home.join(".local/share/new/deep/save.dat");
        let mut transaction = RestoreTransaction::new(&plan, &roots, None);
        let mut pipeline = Pipeline::new(&mut transaction, 2, |_| Ok(())).unwrap();
        pipeline
            .consume(&noland_cas::blake3_hex(b"save"), b"save")
            .unwrap();
        pipeline.finish().unwrap();
        assert_eq!(fs::read(&destination).unwrap(), b"save");
        std::mem::forget(transaction);
        let report = crate::recover_interrupted_restores(&paths).unwrap();
        assert_eq!(report.workspaces_rolled_back, 1);
        assert!(report.failures.is_empty());
        assert!(!destination.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn replacing_a_partial_with_a_symlink_cannot_modify_an_unrelated_file() {
        let root = test_dir("pipeline-partial-symlink");
        let mut file = test_file(
            "game/save.dat",
            PersistenceClass::PersistentState,
            SemanticRole::UserState,
            b"ab",
        );
        file.chunks = [b"a", b"b"]
            .into_iter()
            .map(|bytes| ChunkRef {
                hash: noland_cas::blake3_hex(bytes),
                size: 1,
            })
            .collect();
        let plan = test_plan(&root, test_manifest(vec![file]));
        let home = root.join("home");
        let roots = LogicalRootMap::from_home(&home);
        let unrelated = root.join("protected.dat");
        fs::write(&unrelated, b"do-not-touch").unwrap();
        {
            let mut transaction = RestoreTransaction::new(&plan, &roots, None);
            let mut pipeline = Pipeline::new(&mut transaction, 1, |_| Ok(())).unwrap();
            pipeline
                .consume(&noland_cas::blake3_hex(b"a"), b"a")
                .unwrap();
            let partial = pipeline.pending.values().next().unwrap().partial.clone();
            fs::remove_file(&partial).unwrap();
            std::os::unix::fs::symlink(&unrelated, partial).unwrap();
            assert!(pipeline
                .consume(&noland_cas::blake3_hex(b"b"), b"b")
                .is_err());
        }
        assert_eq!(fs::read(unrelated).unwrap(), b"do-not-touch");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn rolling_download_pool_refills_before_slowest_download_finishes() {
        let started = AtomicUsize::new(0);
        block_on(run_weighted(vec![(0, 2), (1, 2), (2, 2)], 2, 4, |id| {
            let started = &started;
            async move {
                started.fetch_add(1, Ordering::Relaxed);
                let mut polls = 0;
                poll_fn(|cx| {
                    polls += 1;
                    assert!(
                        polls < 100,
                        "pool waited for the slowest batch member instead of refilling"
                    );
                    if id != 0 || started.load(Ordering::Relaxed) >= 3 {
                        Poll::Ready(Ok(()))
                    } else {
                        cx.waker().wake_by_ref();
                        Poll::Pending
                    }
                })
                .await
            }
        }))
        .unwrap();
        assert_eq!(started.load(Ordering::Relaxed), 3);
    }

    #[test]
    fn crash_before_any_data_arrives_recovers_predeclared_partial_intents() {
        let root = test_dir("pipeline-crash-prepared");
        let paths = AgentPaths::from_roots(root.join("state"), root.join("run"));
        paths.ensure_dirs().unwrap();
        let file = test_file(
            "new/deep/save.dat",
            PersistenceClass::PersistentState,
            SemanticRole::UserState,
            b"save",
        );
        let plan = crash_test_plan(&paths, test_manifest(vec![file]));
        let roots = LogicalRootMap::from_home(root.join("home"));
        let mut transaction = RestoreTransaction::new(&plan, &roots, None);
        let pipeline = Pipeline::new(&mut transaction, 2, |_| Ok(())).unwrap();
        drop(pipeline);
        std::mem::forget(transaction);
        let report = crate::recover_interrupted_restores(&paths).unwrap();
        assert_eq!(report.workspaces_rolled_back, 1);
        assert!(report.failures.is_empty());
        assert!(!plan.staging.exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn thousands_of_small_files_publish_without_per_file_journal_rewrites() {
        // Exercise both scheduling paths on every development host. In
        // particular, APFS defaults must not leave Linux rolling publication
        // covered only by tiny/gated fixtures.
        for overlap_file_syncs in [false, true] {
            small_file_workload(4096, overlap_file_syncs);
        }
    }

    #[test]
    #[ignore = "opt-in 186k-file restore publication workload"]
    fn large_small_file_publication_workload() {
        // Exercise the Linux cloud-agent path even on a non-Linux development host.
        small_file_workload(186_664, true);
    }

    fn small_file_workload(count: usize, overlap_file_syncs: bool) {
        let root = test_dir("pipeline-small-files");
        let payload = b"deduplicated small file";
        let files = (0..count)
            .map(|index| {
                test_file(
                    &format!("game/{:04}/file-{index:06}", index / 512),
                    PersistenceClass::ReconstructableApp,
                    SemanticRole::AppContent,
                    payload,
                )
            })
            .collect();
        let plan = test_plan(&root, test_manifest(files));
        let roots = LogicalRootMap::from_home(root.join("home"));
        let mut transaction = RestoreTransaction::new(&plan, &roots, None);
        let mut updates = 0;
        let started = Instant::now();
        let mut pipeline = Pipeline::new(&mut transaction, 4, |_| {
            updates += 1;
            Ok(())
        })
        .unwrap();
        pipeline.overlap_file_syncs = overlap_file_syncs;
        let checkpoint =
            fs::read(plan.staging.join(super::super::TRANSACTION_JOURNAL_FILE)).unwrap();
        let log_size = fs::metadata(plan.staging.join("restore-intents.v1.log"))
            .unwrap()
            .len();
        pipeline
            .consume(&noland_cas::blake3_hex(payload), payload)
            .unwrap();
        pipeline.flush_ready().unwrap();
        assert_eq!(pipeline.progress.completed_entries, count as u64);
        assert_eq!(
            fs::metadata(plan.staging.join("restore-intents.v1.log"))
                .unwrap()
                .len(),
            log_size
        );
        assert_eq!(
            fs::read(plan.staging.join(super::super::TRANSACTION_JOURNAL_FILE)).unwrap(),
            checkpoint
        );
        assert_eq!(
            fs::read_dir(plan.staging.join("materialized/.chunks"))
                .unwrap()
                .count(),
            0
        );
        let report = pipeline.finish().unwrap();
        assert_eq!(report.io.file_syncs, count as u64);
        assert!(report.io.peak_unpublished_files <= MAX_UNPUBLISHED_FILES as u64);
        assert!(report.io.peak_unpublished_bytes <= MAX_UNPUBLISHED_BYTES);
        assert!(report.io.directory_syncs < count as u64 / 2);
        transaction.commit().unwrap();
        println!(
            "RESTORE_PUBLICATION {}",
            serde_json::json!({
                "files": count,
                "elapsed_ms": started.elapsed().as_millis(),
                "io": report.io,
            })
        );
        // Publication counts alone must not hide a missing or corrupt file.
        for index in 0..count {
            assert_eq!(
                fs::read(root.join(format!(
                    "home/.local/share/game/{:04}/file-{index:06}",
                    index / 512
                )))
                .unwrap(),
                payload
            );
        }
        assert!(updates >= 2);
        fs::remove_dir_all(root).unwrap();
    }
}
