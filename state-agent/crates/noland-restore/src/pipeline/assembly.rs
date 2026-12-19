// SPDX-License-Identifier: GPL-3.0-only
//! The pending map IS the lease registry. Removing a file transfers its only
//! mutable state, descriptor and hash cursor. No second per-file table.
use super::*;
use std::panic::{catch_unwind, AssertUnwindSafe};
use tokio::sync::mpsc;

use std::sync::OnceLock;

// The digest belongs to these exact immutable bytes, not to a claimed
// chunk ID. Only complete single-placement files may share it.
struct Payload {
    bytes: Vec<u8>,
    digest: OnceLock<blake3::Hash>,
}

enum Input {
    Single(Vec<u8>),
    Shared(Arc<Payload>),
}

pub(super) struct Task {
    file: PendingFile,
    handle: Option<fs::File>,
    payload: Input,
    offset: u64,
    done: mpsc::UnboundedSender<Result<Placed>>,
}

pub(super) struct Placed {
    file: PendingFile,
    handle: fs::File,
    bytes: u64,
    write_us: u64,
    hash_us: u64,
    digest: Option<blake3::Hash>,
    digest_hit: bool,
    sequential: bool,
    first_disorder: bool,
    first_write: bool,
}

impl Task {
    pub fn run(self) {
        let Self {
            file,
            handle,
            payload,
            offset,
            done,
        } = self;
        let result = catch_unwind(AssertUnwindSafe(|| match &payload {
            Input::Single(bytes) => place(file, handle, offset, bytes, &OnceLock::new()),
            Input::Shared(data) => place(file, handle, offset, &data.bytes, &data.digest),
        }))
        .unwrap_or_else(|_| {
            Err(StateError::Storage(
                "restore assembly worker panicked".into(),
            ))
        });
        // Don't keep plaintext alive until verification or publication.
        drop(payload);
        let _ = done.send(result);
    }
}

fn place(
    mut file: PendingFile,
    cached: Option<fs::File>,
    offset: u64,
    bytes: &[u8],
    shared: &OnceLock<blake3::Hash>,
) -> Result<Placed> {
    let started = Instant::now();
    let first_write = !file.opened;
    let (mut handle, identity) = AssemblyHandles::open(&file, cached)?;
    file.identity = Some(partial_id(identity));
    file.opened = true;
    handle.seek(SeekFrom::Start(offset))?;
    handle.write_all(bytes)?;
    file.last_write = Some(written_identity(&handle)?);
    let write_us = elapsed_us(started);
    let hash_started = Instant::now();
    if offset < file.cursor {
        return Err(StateError::Integrity(
            "overlapping restore placement".into(),
        ));
    }
    let sequential = offset == file.cursor;
    let first_disorder = !sequential && !file.out_of_order;
    let mut digest = None;
    let mut digest_hit = false;
    if sequential {
        if let Some(hasher) = &mut file.hasher {
            hasher.update(bytes);
            if file.remaining == 1 && !file.readback {
                digest = Some(hasher.finalize());
                file.hasher = None;
            }
        } else if offset == 0 && file.remaining == 1 && !file.readback {
            digest_hit = true;
            digest = Some(*shared.get_or_init(|| {
                digest_hit = false;
                blake3::hash(bytes)
            }));
        }
        file.cursor += bytes.len() as u64;
    } else {
        file.out_of_order = true;
        file.readback = true;
        file.readback_cause.get_or_insert(ReadbackCause::OutOfOrder);
    }
    Ok(Placed {
        file,
        handle,
        bytes: bytes.len() as u64,
        write_us,
        hash_us: elapsed_us(hash_started),
        digest,
        digest_hit,
        sequential,
        first_disorder,
        first_write,
    })
}

pub(super) struct Window {
    pub limit: usize,
    pub active: usize,
    pub files: usize,
    pub bytes: u64,
    tx: mpsc::UnboundedSender<Result<Placed>>,
    pub rx: mpsc::UnboundedReceiver<Result<Placed>>,
}

impl Window {
    pub fn new() -> Self {
        // Each result requires a live lease. The active count bounds the
        // mailbox even if the transaction thread is inside a directory sync.
        let (tx, rx) = mpsc::unbounded_channel();
        Self {
            limit: 1,
            active: 0,
            files: 0,
            bytes: 0,
            tx,
            rx,
        }
    }
}

impl<F: FnMut(PipelineProgress) -> Result<()> + Send> Pipeline<'_, '_, F> {
    pub(super) fn accept_write(&mut self, result: Option<Result<Placed>>) -> Result<()> {
        let placed = result.ok_or_else(|| StateError::Storage("assembly stopped".into()))??;
        self.writes.active -= 1;
        if placed.file.remaining == 1 {
            self.writes.files -= 1;
            self.writes.bytes -= placed.file.received + placed.bytes;
        }
        self.record_write(placed)
    }

    pub(super) fn join_write(&mut self) -> Result<()> {
        let result = self.writes.rx.blocking_recv();
        self.accept_write(result)
    }

    fn record_write(&mut self, placed: Placed) -> Result<()> {
        let Placed {
            mut file,
            handle,
            bytes,
            write_us,
            hash_us,
            digest,
            digest_hit,
            sequential,
            first_disorder,
            first_write,
        } = placed;
        let index = file.planned.manifest_index;
        let io = &mut self.progress.io;
        io.write_us += write_us;
        io.inline_hash_us += hash_us;
        io.shared_digest_hits += u64::from(digest_hit);
        io.sequential_placements += u64::from(sequential);
        io.out_of_order_files += u64::from(first_disorder);
        let completed = record_placement(&mut file, bytes, first_write, io)?;
        if completed && first_write && self.overlap_file_syncs && self.publishing.is_none() {
            self.governor
                .writes
                .observe(bytes, write_us, self.verification.syncing());
        }
        self.progress.assembled_bytes += bytes;
        if let Some(feedback) = &self.scheduling_feedback {
            feedback.observe(index, file.readback, completed);
        }
        if completed {
            drop(handle);
            if self.transaction.plan.manifest.files[index].chunks.len() > 1 {
                self.active_hashers.retain(|&id| id != index);
            }
            self.queue_completed(file, digest)?;
        } else {
            self.handles.files.push_back((index, handle));
            self.pending.insert(index, file);
        }
        self.tick()
    }

    fn prepare_write(
        &mut self,
        placement: &Placement,
        len: u64,
    ) -> Result<(PendingFile, Option<fs::File>)> {
        if placement.length != len {
            return Err(StateError::Integrity("chunk length mismatch".into()));
        }
        let index = placement.index;
        // Never run two placements of a file concurrently. A shared chunk may
        // occur at multiple offsets in the same file or across many files.
        while self.writes.active != 0
            && (self.writes.active >= self.writes.limit
                || !self.pending.contains_key(&index)
                || (!self.can_overlap() && self.assembly_due()))
        {
            self.join_write()?;
        }
        if !self.can_overlap() && self.verifying_files != 0 {
            self.wait_for_publication(false)?;
        }
        let pending = self
            .pending
            .get(&index)
            .ok_or_else(|| StateError::Integrity("missing pending restore file".into()))?;
        if self.last_space_check.elapsed() >= Duration::from_secs(1) {
            noland_state_core::disk::ensure_space(&pending.partial, len)?;
            self.last_space_check = Instant::now();
        }
        if pending.remaining == 1 && self.writes.limit > 1 {
            let size = pending.received + len;
            // Reserve before the last placement, including all outstanding
            // leases. One oversized file may proceed only in an empty window.
            while self.unpublished_files + self.writes.files != 0
                && (self.unpublished_files + self.writes.files >= MAX_UNPUBLISHED_FILES
                    || self
                        .unpublished_bytes
                        .saturating_add(self.writes.bytes)
                        .saturating_add(size)
                        > MAX_UNPUBLISHED_BYTES)
            {
                if self.writes.active != 0 {
                    self.join_write()?;
                } else {
                    self.wait_for_publication(true)?;
                }
            }
            self.writes.files += 1;
            self.writes.bytes += size;
        }
        self.admit_hasher(index, placement.offset)?;
        let file = self.pending.remove(&index).expect("exclusive pending file");
        let handle = self
            .handles
            .take(index, self.writes.active, &mut self.progress.io);
        Ok((file, handle))
    }

    pub(super) fn consume(&mut self, hash: &str, bytes: &[u8]) -> Result<()> {
        let Some(placements) = self.consumers.remove(hash) else {
            return Ok(());
        };
        let digest = OnceLock::new();
        for placement in placements {
            let started = Instant::now();
            let (file, cached) = self.prepare_write(&placement, bytes.len() as u64)?;
            let placed = place(file, cached, placement.offset, bytes, &digest)?;
            self.apply_time += started.elapsed();
            self.record_write(placed)?;
        }
        Ok(())
    }

    pub(super) fn schedule_chunk(&mut self, hash: &str, bytes: Vec<u8>) -> Result<()> {
        if self.writes.limit == 1 {
            return self.consume(hash, &bytes);
        }
        // Removing the authenticated hash is the retry/deduplication claim.
        let Some(placements) = self.consumers.remove(hash) else {
            return Ok(());
        };
        let len = bytes.len() as u64;
        let mut single = Some(bytes);
        let shared = (placements.len() > 1).then(|| {
            Arc::new(Payload {
                bytes: single.take().unwrap(),
                digest: OnceLock::new(),
            })
        });
        for placement in placements {
            let (file, handle) = self.prepare_write(&placement, len)?;
            let payload = match &shared {
                Some(data) => Input::Shared(Arc::clone(data)),
                None => Input::Single(single.take().unwrap()),
            };
            self.writes.active += 1;
            self.verification.jobs.write(Task {
                file,
                handle,
                payload,
                offset: placement.offset,
                done: self.writes.tx.clone(),
            });
        }
        Ok(())
    }
}
