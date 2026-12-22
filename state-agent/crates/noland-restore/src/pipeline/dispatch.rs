// SPDX-License-Identifier: GPL-3.0-only
//! Restore-local, work-conserving allocation. The clock publishes targets,
//! not barriers: idle lanes may help another queue until their next claim.
use super::*;
use noland_state_core::transfer_clock::{Allocation, Clock, Grants};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{mpsc, Condvar, Mutex};
use verification::VerificationTask;

pub(super) struct Control {
    grants: Allocation,
    pub changed: tokio::sync::Notify,
}

impl Control {
    pub fn new(downloads: usize, workers: usize) -> Self {
        Self {
            grants: Allocation::new(Grants([downloads, 1, workers.saturating_sub(1), 0])),
            changed: Default::default(),
        }
    }

    pub fn downloads(&self) -> usize {
        self.grants.load().0[0].max(1)
    }
}

#[derive(Default)]
struct Queue {
    writes: VecDeque<assembly::Task>,
    checks: VecDeque<VerificationTask>,
    publication: VecDeque<Box<dyn FnOnce() + Send>>,
    active: [usize; 3],
    peak: [usize; 3],
    decode: VecDeque<Box<dyn FnOnce() + Send>>,
    sync: VecDeque<Box<dyn FnOnce() + Send>>,
    decoding: usize,
    syncing: usize,
    loans: u64,
    closed: bool,
}

impl Queue {
    fn claim(&mut self, jobs: &Jobs) -> Option<usize> {
        // Sync calls may park at the publication gate. Their separate credit
        // ceiling always leaves the entire compute budget able to make progress.
        if self.syncing < jobs.sync_limit && !self.sync.is_empty() {
            self.syncing += 1;
            return Some(4);
        }
        let busy = self.active.iter().sum::<usize>();
        if busy + self.decoding >= jobs.width {
            return None;
        }
        let grants = jobs.control.grants.load().0;
        let runnable = [
            !self.decode.is_empty(),
            !self.writes.is_empty(),
            !self.checks.is_empty() && self.active[1] < jobs.verify_limit,
            !self.publication.is_empty(),
        ];
        let active = [
            self.decoding,
            self.active[0],
            self.active[1],
            self.active[2],
        ];
        let role = (0..4)
            .filter(|&i| runnable[i])
            .max_by_key(|&i| grants[i].saturating_sub(active[i]))?;
        if role == 0 {
            self.decoding += 1;
            return Some(3);
        }
        if busy >= jobs.verify_limit {
            self.loans += 1;
        }
        let role = role - 1;
        self.active[role] += 1;
        self.peak[role] = self.peak[role].max(self.active[role]);
        Some(role)
    }
}

pub(super) struct Jobs {
    queue: Mutex<Queue>,
    wake: Condvar,
    pub width: usize,
    pub verify_limit: usize,
    pub sync_limit: usize,
    buffers: Mutex<Vec<Vec<u8>>>,
    pub control: Arc<Control>,
}

type Part<T> = (usize, Result<Vec<T>>);

/// At most one publication cohort is live. Its files still count against
/// the same unpublished credits until every shard and barrier has finished.
pub(super) struct Batch<T> {
    rx: mpsc::Receiver<Part<T>>,
    results: Vec<Option<Result<Vec<T>>>>,
    remaining: usize,
}

impl<T> Batch<T> {
    fn accept(&mut self, (id, result): Part<T>) {
        self.results[id] = Some(result);
        self.remaining -= 1;
    }

    pub fn ready(&mut self) -> bool {
        while let Ok(part) = self.rx.try_recv() {
            self.accept(part);
        }
        self.remaining == 0
    }

    pub fn join(mut self) -> Result<Vec<T>> {
        while self.remaining != 0 {
            let part = self
                .rx
                .recv()
                .map_err(|_| StateError::Storage("publication worker stopped".into()))?;
            self.accept(part);
        }
        let mut parts = self.results.into_iter().rev();
        let mut output = parts
            .next()
            .expect("nonempty batch")
            .expect("joined shard")?;
        for part in parts {
            output.extend(part.expect("joined shard")?);
        }
        Ok(output)
    }
}

pub(super) struct Publishing {
    pub batch: Batch<VerifiedFile>,
    pub pause: verification::PublicationPause,
    pub started: Instant,
    pub rename_started: Instant,
    pub width: usize,
}

impl Jobs {
    #[cfg(test)]
    pub fn new(workers: usize) -> Self {
        Self::shared(workers, 0, 0)
    }

    pub fn shared(workers: usize, streams: usize, sync_limit: usize) -> Self {
        Self {
            queue: Default::default(),
            wake: Default::default(),
            width: workers.max(1) + streams,
            verify_limit: workers.max(1),
            sync_limit,
            buffers: Default::default(),
            control: Arc::new(Control::new(streams, workers)),
        }
    }

    // Scratch follows the verification claim rather than the physical
    // thread. At most verify_limit buffers are ever allocated.
    pub fn buffer(&self) -> Vec<u8> {
        self.buffers
            .lock()
            .unwrap()
            .pop()
            .unwrap_or_else(|| vec![0; verification::BUFFER_BYTES])
    }

    pub fn recycle(&self, buffer: Vec<u8>) {
        self.buffers.lock().unwrap().push(buffer);
    }

    fn push(&self, enqueue: impl FnOnce(&mut Queue)) {
        let mut queue = self.queue.lock().unwrap();
        if !queue.closed {
            enqueue(&mut queue);
            self.wake.notify_one();
        }
    }

    pub fn verify(&self, task: VerificationTask) {
        self.push(|queue| queue.checks.push_back(task));
    }
    pub fn write(&self, task: assembly::Task) {
        self.push(|queue| queue.writes.push_back(task));
    }
    pub fn decode(&self, task: impl FnOnce() + Send + 'static) {
        self.push(|queue| queue.decode.push_back(Box::new(task)));
    }
    pub fn sync(&self, task: impl FnOnce() + Send + 'static) {
        self.push(|queue| queue.sync.push_back(Box::new(task)));
    }
    pub fn close(&self) {
        let mut q = self.queue.lock().unwrap();
        q.closed = true;
        // Disconnect queued provider replies before the owner joins workers.
        let cancelled = std::mem::take(&mut q.decode);
        self.wake.notify_all();
        drop(q);
        drop(cancelled);
    }

    /// Tasks never wait for provider input, plaintext space, or a sibling
    /// claim. A worker returns its credit before selecting the next role.
    pub fn next(&self, previous: &mut Option<usize>) -> Option<VerificationTask> {
        loop {
            let mut q = self.queue.lock().unwrap();
            if let Some(role) = previous.take() {
                match role {
                    4 => q.syncing -= 1,
                    3 => q.decoding -= 1,
                    _ => q.active[role] -= 1,
                }
            }
            let role = loop {
                if q.closed {
                    return None;
                }
                if let Some(role) = q.claim(self) {
                    break role;
                }
                q = self.wake.wait(q).unwrap();
            };
            *previous = Some(role);
            let task = match role {
                0 => {
                    let job = q.writes.pop_front().unwrap();
                    drop(q);
                    job.run();
                    continue;
                }
                1 => return q.checks.pop_front(),
                2 => q.publication.pop_front().unwrap(),
                3 => q.decode.pop_front().unwrap(),
                _ => q.sync.pop_front().unwrap(),
            };
            drop(q);
            task();
        }
    }

    /// A single caller holds the publication gate. Only independent, already
    /// journaled operations may run here; the caller joins every shard before
    /// crossing a durability boundary, including after an error.
    pub fn publish<T: Send + 'static>(
        &self,
        mut items: Vec<T>,
        width: usize,
        apply: fn(&mut T) -> Result<()>,
    ) -> Result<Vec<T>> {
        if width < 2 || items.len() < 2 {
            for item in &mut items {
                apply(item)?;
            }
            return Ok(items);
        }
        self.start(items, width, apply).join()
    }

    pub fn start<T: Send + 'static>(
        &self,
        mut items: Vec<T>,
        width: usize,
        apply: fn(&mut T) -> Result<()>,
    ) -> Batch<T> {
        debug_assert!(!items.is_empty() && width != 0);
        let size = items.len().div_ceil(width);
        let (tx, rx) = mpsc::sync_channel(items.len().div_ceil(size));
        let mut parts = 0;
        while !items.is_empty() {
            let mut batch = if items.len() <= size {
                std::mem::take(&mut items)
            } else {
                items.split_off(items.len() - size)
            };
            let id = parts;
            parts += 1;
            let tx = tx.clone();
            self.push(|q| {
                q.publication.push_back(Box::new(move || {
                    let result = catch_unwind(AssertUnwindSafe(|| {
                        for item in &mut batch {
                            apply(item)?;
                        }
                        Ok(batch)
                    }))
                    .unwrap_or_else(|_| {
                        Err(StateError::Storage("restore publication panicked".into()))
                    });
                    let _ = tx.send((id, result));
                }))
            });
        }
        Batch {
            rx,
            results: (0..parts).map(|_| None).collect(),
            remaining: parts,
        }
    }

    pub fn snapshot(&self, io: &mut PipelineIoMetrics) {
        let queue = self.queue.lock().unwrap();
        io.peak_assembly_workers = queue.peak[0] as u64;
        io.peak_publication_workers = queue.peak[2] as u64;
        io.decoder_loans = queue.loans;
        io.stage_grants = self.control.grants.load().0;
    }
}

// Compare like-sized single-write files with and without concurrent
// durability work. Each sample is capped so a single outlier cannot switch
// policy. Only change modes at a durable publication boundary.
#[derive(Default)]
pub(super) struct WritePressure {
    samples: [[(u64, u64); 2]; 3],
    staged_until: Option<Instant>,
    sampled_at: Option<Instant>,
    #[cfg(test)]
    pub fixed: bool,
}

impl WritePressure {
    pub fn resume(&mut self) {
        self.staged_until = None;
        self.sampled_at = None;
        self.samples = Default::default();
    }

    pub fn staged(&self) -> bool {
        self.staged_until.is_some()
    }

    pub fn observe(&mut self, bytes: u64, us: u64, syncing: bool) {
        if self.staged() {
            return;
        }
        let class = match bytes {
            0..=4096 => 0,
            4097..=65536 => 1,
            65537..=262144 => 2,
            _ => return,
        };
        let (count, total) = &mut self.samples[class][syncing as usize];
        *count += 1;
        *total += us.min(8_000);
    }

    pub fn published(&mut self, now: Instant) -> bool {
        #[cfg(test)]
        if self.fixed {
            return false;
        }
        if let Some(deadline) = self.staged_until {
            if now >= deadline {
                self.staged_until = None;
                self.sampled_at = Some(now);
            }
            return false;
        }
        let since = *self.sampled_at.get_or_insert(now);
        let elapsed = now.duration_since(since);
        if elapsed < noland_state_core::transfer_clock::INTERVAL {
            return false;
        }
        let slow = self.samples.iter().any(|&[(idle, base), (busy, cost)]| {
            idle >= 32 && busy >= 32 && cost / busy >= (base / idle * 2).max(base / idle + 300)
        });
        if slow || elapsed >= Duration::from_secs(1) {
            self.samples = Default::default();
            self.sampled_at = Some(now);
        }
        if slow {
            // Keep all admitted sync lanes; stop mixing fresh writes with
            // flushes briefly, then probe overlap again on the next cohort.
            self.staged_until = Some(now + Duration::from_millis(500));
        }
        slow
    }
}

pub(super) struct Governor {
    bandwidth: bandwidth::Window,
    pub writes: WritePressure,
    clock: Clock,
    downloads: usize,
    width: usize,
    pub draining: bool,
    pub backlog: usize,
    pressure: bool,
}

impl Governor {
    pub fn new(downloads: usize, width: usize) -> Self {
        Self {
            clock: Clock::new(Instant::now()),
            bandwidth: bandwidth::Window::new(downloads),
            writes: Default::default(),
            downloads,
            width,
            draining: false,
            backlog: 0,
            pressure: false,
        }
    }

    pub fn deadline(&self) -> Instant {
        self.clock.deadline()
    }

    pub fn update(
        &mut self,
        jobs: &Jobs,
        io: &mut PipelineIoMetrics,
        unpublished: usize,
        bytes: u64,
        ready: usize,
        terminal: bool,
    ) {
        let control = &jobs.control;
        let changed = self
            .clock
            .update(&control.grants, Instant::now(), terminal, |old| {
                let q = jobs.queue.lock().unwrap();
                let full = unpublished >= MAX_UNPUBLISHED_FILES * 3 / 4
                    || bytes >= MAX_UNPUBLISHED_BYTES * 3 / 4;
                // Don't penalize a single large file or a transient full queue.
                let pressure = full && self.backlog > 0;
                let ceiling = self.bandwidth.update(
                    Instant::now(),
                    &mut io.transfer,
                    pressure
                        || self.writes.staged()
                        || q.decode.len() >= self.downloads
                        || (io.reorder_budget_bytes > 0
                            && io.reorder_current_bytes
                                >= io.reorder_budget_bytes - io.reorder_budget_bytes / 4)
                        || io.io_pressure
                        || q.checks.len() >= jobs.verify_limit,
                );
                let net = if self.draining {
                    0
                } else if pressure && self.pressure {
                    old.0[0]
                        .saturating_sub(1)
                        .max(self.downloads.div_ceil(2))
                        .min(ceiling)
                } else {
                    ceiling
                };
                self.pressure = pressure;
                let publishing = ready + q.publication.len() + q.active[2];
                let checking = q.checks.len() + q.active[1];
                let writing = q.writes.len() + q.active[0] + self.backlog;
                // Network reservations remain bounded independently. Unclaimed
                // decoder credits are available to local work on every pop.
                let width = self.width + jobs.width.saturating_sub(self.width).saturating_sub(net);
                let publish = if publishing == 0 {
                    0
                } else if checking + writing == 0 {
                    width
                } else if publishing > 1 || full || self.draining {
                    width.div_ceil(2)
                } else {
                    1
                };
                let spare = width.saturating_sub(publish);
                let verify = if checking == 0 {
                    0
                } else if writing == 0 || full {
                    spare
                } else {
                    // Weight by runnable work, not manifest size. Reserve a
                    // placement lane under mixed load when the pool permits.
                    (spare * checking)
                        .div_ceil(checking + writing)
                        .min(spare.saturating_sub(1).max(1))
                };
                Grants([net, spare - verify, verify, publish])
            });
        if changed {
            io.schedule_revisions = self.clock.revisions;
            control.changed.notify_one();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_pressure_requires_matched_samples_and_reprobes_after_backoff() {
        let mut p = WritePressure::default();
        let now = Instant::now();
        for _ in 0..64 {
            p.observe(4096, 100, false);
            p.observe(65536, 1500, true);
        }
        p.observe(4096, 99_000, true);
        for _ in 0..31 {
            p.observe(4096, 100, true);
        }
        assert!(!p.published(now));
        assert!(!p.published(now + Duration::from_millis(50)));
        for _ in 0..64 {
            p.observe(4096, 1500, true);
        }
        assert!(p.published(now + Duration::from_millis(100)));
        assert!(p.staged());
        assert!(!p.published(now + Duration::from_millis(599)));
        assert!(p.staged());
        assert!(!p.published(now + Duration::from_millis(600)));
        assert!(!p.staged());
        assert!(!p.published(now + Duration::from_millis(700)));
    }

    #[test]
    fn grants_follow_competing_work_and_return_to_one_role() {
        let jobs = Jobs::new(8);
        let mut governor = Governor::new(6, 8);
        let mut io = PipelineIoMetrics::default();
        for (active, expected) in [
            ([6, 0, 0], [6, 8, 0, 0]),
            ([2, 2, 2], [6, 2, 2, 4]),
            ([0, 4, 0], [6, 0, 8, 0]),
            ([0, 0, 2], [6, 0, 0, 8]),
        ] {
            jobs.queue.lock().unwrap().active = active;
            governor.update(&jobs, &mut io, 0, 0, 0, true);
            assert_eq!(jobs.control.grants.load().0, expected);
        }
    }
}
