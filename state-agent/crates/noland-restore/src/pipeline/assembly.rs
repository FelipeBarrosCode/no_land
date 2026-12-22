// SPDX-License-Identifier: GPL-3.0-only
//! The pending map IS the lease registry. Removing a file transfers its only
//! mutable state, descriptor and hash cursor. No second per-file table.
use super::*;
use std::panic::{catch_unwind, AssertUnwindSafe};
use tokio::sync::mpsc;

use std::sync::OnceLock;

// Unix pwrite avoids a separate seek for every placement. A Windows lease
// owns a synchronous handle exclusively; seek_write may return a short write.
#[cfg(unix)]
fn write_at(file: &fs::File, bytes: &[u8], offset: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.write_all_at(bytes, offset)
}

#[cfg(windows)]
fn write_at(file: &fs::File, mut bytes: &[u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !bytes.is_empty() {
        match file.seek_write(bytes, offset) {
            Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
            Ok(n) => {
                bytes = &bytes[n..];
                offset += n as u64;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

// The digest belongs to these exact immutable bytes, not to a claimed
// chunk ID. Only complete single-placement files may share it.
pub(super) struct Payload {
    bytes: Vec<u8>,
    digest: OnceLock<blake3::Hash>,
}

pub(super) enum Input {
    Single(Vec<u8>),
    Shared(Arc<Payload>),
}

impl Input {
    pub fn bytes(&self) -> &Vec<u8> {
        match self {
            Self::Single(bytes) => bytes,
            Self::Shared(data) => &data.bytes,
        }
    }

    pub fn charge(&self) -> u64 {
        // Includes the first B-tree node, gap state and shared allocation header.
        self.bytes().capacity() as u64 + 1024
    }
}

pub(super) struct Task {
    fence: Option<Arc<decode::Fence>>,
    retention: Arc<reorder::Budget>,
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
            fence,
            retention,
            file,
            handle,
            payload,
            offset,
            done,
        } = self;
        let result = catch_unwind(AssertUnwindSafe(|| {
            place(file, handle, offset, payload, &retention)
        }))
        .unwrap_or_else(|_| {
            Err(StateError::Storage(
                "restore assembly worker panicked".into(),
            ))
        });
        drop(fence);
        let _ = done.send(result);
    }
}

fn place(
    mut file: PendingFile,
    cached: Option<fs::File>,
    offset: u64,
    input: Input,
    retention: &Arc<reorder::Budget>,
) -> Result<Placed> {
    let bytes = input.bytes();
    let length = bytes.len() as u64;
    let started = Instant::now();
    let first_write = !file.opened;
    let (handle, identity) = AssemblyHandles::open(&file, cached)?;
    file.identity = Some(partial_id(identity));
    file.opened = true;
    write_at(&handle, bytes, offset)?;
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
    if file.tree_size != 0 && !file.readback {
        file.out_of_order |= !sequential;
        match reorder::Tree::place(
            &mut file.tree,
            retention,
            file.tree_size,
            offset,
            bytes,
            file.remaining == 1,
            file.out_of_order,
        )? {
            Some((prefix, hash)) => {
                file.cursor = prefix;
                digest = hash;
            }
            None => {
                file.readback = true;
                file.readback_cause = Some(ReadbackCause::OutOfOrder);
            }
        }
    } else if sequential {
        if let Some(hasher) = &mut file.hasher {
            hasher.update(bytes);
            file.cursor += length;
            reorder::Gaps::advance(&mut file.gaps, &mut file.cursor, hasher)?;
            if file.remaining == 1 && !file.readback {
                digest = Some(hasher.finalize());
                file.hasher = None;
            }
        } else if offset == 0 && file.remaining == 1 && !file.readback {
            let one = OnceLock::new();
            let shared = match &input {
                Input::Single(_) => &one,
                Input::Shared(data) => &data.digest,
            };
            digest_hit = true;
            digest = Some(*shared.get_or_init(|| {
                digest_hit = false;
                blake3::hash(bytes)
            }));
            file.cursor += length;
        } else {
            file.cursor += length;
        }
    } else {
        file.out_of_order = true;
        if !file.readback && !reorder::Gaps::retain(&mut file.gaps, retention, offset, input)? {
            file.readback = true;
            file.readback_cause.get_or_insert(ReadbackCause::OutOfOrder);
        }
    }
    if file.remaining == 1 && file.gaps.is_some() {
        return Err(StateError::Integrity("incomplete retained file".into()));
    }
    Ok(Placed {
        file,
        handle,
        bytes: length,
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
    // Park only single-destination records. Fan-out, flush and finalization
    // are ordering barriers. Never wait for input just to fill the window.
    pub(super) fn next_placement(
        &mut self,
        held: &mut VecDeque<(usize, AssemblyMessage)>,
        receiver: &mut mpsc::Receiver<AssemblyMessage>,
    ) -> Result<Option<AssemblyMessage>> {
        loop {
            if let Some(pos) = held
                .iter()
                .position(|(id, _)| self.pending.contains_key(id))
            {
                return Ok(Some(held.remove(pos).unwrap().1));
            }
            // Parked payloads borrow writer credits, not extra queue memory.
            if self.writes.active + held.len() >= self.writes.limit {
                if self.writes.active == 0 {
                    return Err(StateError::Integrity("lost restore placement lease".into()));
                }
                self.join_write()?;
                continue;
            }
            // The caller selects between the next input and write completion.
            // Blocking on either one here would reintroduce the stall.
            let Ok(msg) = receiver.try_recv() else {
                return Ok(None);
            };
            if let Some(ready) = self.route_placement(held, msg)? {
                return Ok(Some(ready));
            }
        }
    }

    pub(super) fn route_placement(
        &mut self,
        held: &mut VecDeque<(usize, AssemblyMessage)>,
        msg: AssemblyMessage,
    ) -> Result<Option<AssemblyMessage>> {
        if self.writes.active == 0 && held.is_empty() {
            return Ok(Some(msg));
        }
        if let AssemblyMessage::Chunk(hash, ..) = &msg {
            if let Some([placement]) = self.consumers.get(hash).map(Vec::as_slice) {
                let id = placement.index;
                if self.pending.contains_key(&id) {
                    self.progress.io.assembly_bypasses += u64::from(!held.is_empty());
                    return Ok(Some(msg));
                }
                held.push_back((id, msg));
                self.progress.io.assembly_deferrals += 1;
                return Ok(None);
            }
        }
        if !matches!(msg, AssemblyMessage::Abort) {
            while let Some((_, AssemblyMessage::Chunk(hash, data, fence))) = held.pop_front() {
                self.schedule_record(&hash, data, Some(fence))?;
            }
        }
        Ok(Some(msg))
    }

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
        let started = Instant::now();
        let result = self.writes.rx.blocking_recv();
        self.progress.io.assembly_write_wait_us += elapsed_us(started);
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
        if sequential {
            io.sequential_bytes += bytes;
        }
        io.out_of_order_files += u64::from(first_disorder);
        let completed = record_placement(&mut file, bytes, first_write, io)?;
        if completed && first_write && self.overlap_file_syncs && self.publishing.is_none() {
            self.governor
                .writes
                .observe(bytes, write_us, self.verification.syncing());
        }
        self.progress.assembled_bytes += bytes;
        if let Some(feedback) = &self.scheduling_feedback {
            feedback.assembled(
                index,
                file.readback,
                completed,
                file.cursor,
                file.gaps.as_deref().map_or(0, reorder::Gaps::bytes),
            );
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

    #[cfg(test)]
    pub(super) fn consume(&mut self, hash: &str, bytes: &[u8]) -> Result<()> {
        self.schedule_chunk(hash, bytes.to_vec())
    }

    #[cfg(test)]
    pub(super) fn schedule_chunk(&mut self, hash: &str, bytes: Vec<u8>) -> Result<()> {
        self.schedule_record(hash, bytes, None)
    }

    pub(super) fn schedule_record(
        &mut self,
        hash: &str,
        bytes: Vec<u8>,
        fence: Option<Arc<decode::Fence>>,
    ) -> Result<()> {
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
            let started = Instant::now();
            let (file, handle) = self.prepare_write(&placement, len)?;
            let payload = match &shared {
                Some(data) => Input::Shared(Arc::clone(data)),
                None => Input::Single(single.take().unwrap()),
            };
            if self.writes.limit == 1 {
                let placed = place(file, handle, placement.offset, payload, &self.retention)?;
                self.apply_time += started.elapsed();
                self.record_write(placed)?;
                continue;
            }
            self.writes.active += 1;
            self.verification.jobs.write(Task {
                fence: fence.clone(),
                retention: Arc::clone(&self.retention),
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
