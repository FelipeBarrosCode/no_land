// SPDX-License-Identifier: GPL-3.0-only
//! One writer per transfer. A reader sees a whole allocation, never four
//! independently updated limits. No timer thread, wall clock or per-file scan.
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Condvar, Mutex};
use std::time::{Duration, Instant};

mod work_queue;
pub use work_queue::{PublicationExecutor, WorkQueue};

pub const INTERVAL: Duration = Duration::from_millis(50);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Grants(pub [usize; 4]);

impl Grants {
    fn pack(self) -> u64 {
        self.0
            .iter()
            .rev()
            .fold(0, |word, &n| (word << 16) | n.min(u16::MAX as usize) as u64)
    }
}

pub struct Allocation(AtomicU64);

impl Allocation {
    pub fn new(initial: Grants) -> Self {
        Self(AtomicU64::new(initial.pack()))
    }

    pub fn load(&self) -> Grants {
        let word = self.0.load(Ordering::Acquire);
        Grants(std::array::from_fn(|i| {
            ((word >> (16 * i)) & 0xffff) as usize
        }))
    }
}

pub struct Clock {
    next: Instant,
    pub revisions: u64,
}

impl Clock {
    pub fn new(now: Instant) -> Self {
        Self {
            next: now,
            revisions: 0,
        }
    }

    pub fn deadline(&self) -> Instant {
        self.next
    }

    /// Recompute lazily on work, skipping missed ticks. A terminal transition
    /// can return permits immediately without waiting for another clock edge.
    pub fn update(
        &mut self,
        allocation: &Allocation,
        now: Instant,
        terminal: bool,
        decide: impl FnOnce(Grants) -> Grants,
    ) -> bool {
        if !terminal && now < self.next {
            return false;
        }
        self.next = now + INTERVAL;
        let old = allocation.load();
        let next = decide(old);
        if old == next {
            return false;
        }
        allocation.0.store(next.pack(), Ordering::Release);
        self.revisions += 1;
        true
    }
}

/// Capture, inventory, sealing, provider transfers. Inventory workers inspect
/// frozen ranges and replay existing receipts before fresh capture. The
/// two source roles borrow one another's unused credits. Ordered journal
/// lookahead is an object limit, never counted as a worker.
pub struct UploadAdmission {
    grants: Allocation,
    lanes: Mutex<Lanes>,
    changed: Condvar,
}

#[derive(Default)]
struct Lanes {
    active: [usize; 2],
    waiting: [usize; 2],
}

impl Default for UploadAdmission {
    fn default() -> Self {
        Self {
            grants: Allocation::new(Grants([u16::MAX as usize; 4])),
            lanes: Default::default(),
            changed: Condvar::new(),
        }
    }
}

pub struct CapturePermit<'a>(&'a UploadAdmission, usize);
impl<'a> CapturePermit<'a> {
    /// Re-enter through normal admission at a safe receipt boundary so long
    /// ranges can yield a lane when a new grant is smaller.
    pub fn rebalance(self) -> Self {
        let admission = self.0;
        let role = self.1;
        let grants = admission.current();
        let active = admission
            .lanes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .active;
        if active[0] + active[1] <= (grants[0] + grants[1]).max(1) {
            return self;
        }
        drop(self);
        admission.acquire(role)
    }
}
impl Drop for CapturePermit<'_> {
    fn drop(&mut self) {
        let mut lanes = self.0.lanes.lock().unwrap_or_else(|e| e.into_inner());
        lanes.active[self.1] -= 1;
        if lanes.waiting != [0, 0] {
            self.0.changed.notify_all();
        }
    }
}

impl UploadAdmission {
    pub fn enter(&self) -> CapturePermit<'_> {
        self.acquire(0)
    }

    pub fn inventory(&self) -> CapturePermit<'_> {
        self.acquire(1)
    }

    fn acquire(&self, role: usize) -> CapturePermit<'_> {
        let mut lanes = self.lanes.lock().unwrap_or_else(|e| e.into_inner());
        lanes.waiting[role] += 1;
        let mut lanes = self
            .changed
            .wait_while(lanes, |lanes| {
                let grants = self.current();
                let other = 1 - role;
                let full = lanes.active[0] + lanes.active[1] >= (grants[0] + grants[1]).max(1);
                full || (lanes.waiting[other] != 0
                    && lanes.active[other] < grants[other]
                    && lanes.active[role] >= grants[role])
            })
            .unwrap_or_else(|e| e.into_inner());
        lanes.waiting[role] -= 1;
        lanes.active[role] += 1;
        CapturePermit(self, role)
    }

    pub fn current(&self) -> [usize; 4] {
        self.grants.load().0
    }
}

// The existing governor still owns grants. This slower feedback loop only
// tightens its upper bound. Never cancel an active stream or exceed admission.
pub struct BandwidthWindow {
    ceiling: usize,
    pub peak: u64,
    pub reductions: u64,
    pub increases: u64,
    limit: usize,
    since: Option<Instant>,
    cooldown: Option<Instant>,
    bytes: u64,
    restarts: u64,
    previous: u64,
    // Keep the exact prior width: probes can now span several slots.
    probe: Option<(usize, u64)>,
    stalled_probes: u8,
}

impl BandwidthWindow {
    pub fn new(ceiling: usize) -> Self {
        Self {
            ceiling,
            peak: 0,
            reductions: 0,
            increases: 0,
            limit: ceiling,
            since: None,
            cooldown: None,
            bytes: 0,
            restarts: 0,
            previous: 0,
            probe: None,
            stalled_probes: 0,
        }
    }

    pub fn ceiling(&self) -> usize {
        self.ceiling
    }

    pub fn starting_at(ceiling: usize, initial: usize) -> Self {
        Self {
            limit: initial.min(ceiling),
            ..Self::new(ceiling)
        }
    }

    pub fn update(&mut self, now: Instant, bytes: u64, restarts: u64, pressure: bool) -> usize {
        if bytes == 0 {
            return self.limit;
        }
        let Some(since) = self.since else {
            self.since = Some(now);
            self.bytes = bytes;
            return self.limit;
        };
        let elapsed = now.duration_since(since);
        if elapsed < Duration::from_secs(5) {
            return self.limit;
        }
        let delta = bytes.saturating_sub(self.bytes);
        let rate = (delta as u128 * 1_000_000 / elapsed.as_micros()) as u64;
        self.peak = self.peak.max(rate);
        let retries = restarts.saturating_sub(self.restarts);
        self.restarts = restarts;
        self.bytes = bytes;
        self.since = Some(now);
        let previous = std::mem::replace(&mut self.previous, rate);
        if delta == 0 {
            return self.limit;
        }
        let old = self.limit;
        if retries >= 2 || (pressure && rate < previous.saturating_mul(9) / 10) {
            let stable = self.probe.take().map_or(old, |(width, _)| width.min(old));
            self.limit = stable
                .saturating_sub(stable.div_ceil(4))
                .max(self.ceiling.div_ceil(2))
                .min(stable);
            self.stalled_probes = 0;
        } else if self.cooldown.is_some_and(|until| now < until) {
            return old;
        } else if let Some((width, before)) = self.probe.take() {
            let wider = old > width;
            let required = if wider { 103 } else { 97 };
            if (wider && (pressure || retries > 0))
                || u128::from(rate) * 100 < u128::from(before) * required
            {
                self.limit = width;
                if wider {
                    self.stalled_probes = self.stalled_probes.saturating_add(1);
                }
            } else if wider {
                self.stalled_probes = 0;
            }
        } else if !pressure && retries == 0 && old < self.ceiling {
            let step = (old / 4).clamp(1, 4);
            self.probe = Some((old, rate));
            // At a plateau, test whether fewer requests can deliver the same
            // throughput. Leave narrow links alone and keep probing for growth.
            if self.stalled_probes >= 2 && old >= 8 {
                self.limit -= step;
                self.stalled_probes = 0;
            } else {
                self.limit = old.saturating_add(step).min(self.ceiling);
            }
        }
        if self.limit < old {
            if self.probe.is_none() {
                self.cooldown = Some(now + Duration::from_secs(10));
            }
            self.reductions += 1;
        } else if self.limit > old {
            self.increases += 1;
        }
        self.limit
    }
}

pub struct UploadClock {
    clock: Clock,
    limits: [usize; 4],
    width: usize,
    provider_slots: usize,
    backed_up: bool,
    lookahead: usize,
    closed: bool,
}

/// Frozen source ordinals need a single completion bit, not a second hash
/// table of file identities. The owner discards the bits at capture EOF.
pub struct Completions {
    words: Vec<u64>,
    files: usize,
    pub count: usize,
}

impl Completions {
    pub fn new(files: usize) -> Self {
        Self {
            words: vec![0; files.div_ceil(64)],
            files,
            count: 0,
        }
    }

    pub fn accept(&mut self, index: usize) -> crate::Result<()> {
        if index >= self.files || self.words.is_empty() {
            return Err(crate::StateError::Integrity(
                "file outside frozen capture".into(),
            ));
        }
        let bit = 1 << (index % 64);
        let word = &mut self.words[index / 64];
        if *word & bit != 0 {
            return Err(crate::StateError::Integrity(
                "duplicate complete file".into(),
            ));
        }
        *word |= bit;
        self.count += 1;
        Ok(())
    }

    pub fn finish(&mut self) -> crate::Result<()> {
        if self.count != self.files {
            return Err(crate::StateError::Integrity(
                "streaming capture lost file receipts".into(),
            ));
        }
        self.words = Vec::new();
        Ok(())
    }
}

impl UploadClock {
    /// Wake even if all currently admitted work is blocked. Use the sampled
    /// deadline so a slightly early timer cannot cost an extra interval.
    pub fn deadline(&self) -> Instant {
        self.clock.next
    }

    /// A native reader has irrevocably completed its source work. Only its
    /// workspace changes hands; provider and object limits stay frozen.
    pub fn retire_reader(&mut self, lend: bool) {
        assert!(self.limits[0] > 0);
        self.limits[0] -= 1;
        self.limits[2] += usize::from(lend);
        self.clock.next = Instant::now();
    }

    /// The final range claims are terminal edges, even when the ordered
    /// receipt consumer hasn't observed channel EOF yet.
    pub fn remaining_readers(&mut self, remaining: usize) {
        if remaining < self.limits[0] {
            self.limits[0] = remaining;
            self.clock.next = Instant::now();
        }
    }

    pub fn new(readers: usize, capacity: usize, codecs: usize, slots: usize) -> Self {
        Self {
            clock: Clock::new(Instant::now()),
            limits: [readers, capacity, codecs, slots],
            width: readers + codecs,
            provider_slots: slots,
            backed_up: false,
            lookahead: capacity,
            closed: false,
        }
    }

    /// Allow one request to prepare behind active payloads while reducing
    /// upstream work when the provider has throttled its actual grants.
    pub fn provider_capacity(&mut self, slots: usize) {
        self.provider_slots = slots.clamp(1, self.limits[3].max(1));
    }

    /// A saved automatic split is a single workspace budget. Explicit
    /// per-stage limits still apply, as do the provider and disk windows.
    pub fn with_width(mut self, width: usize) -> Self {
        self.width = width;
        self
    }

    /// The snapshots are hints. Live object, byte, descriptor, frozen worker
    /// and provider limits still apply independently at every admission.
    #[allow(clippy::too_many_arguments)]
    pub fn sample(
        &mut self,
        admission: &UploadAdmission,
        now: Instant,
        closed: bool,
        capture_queued: bool,
        sealing: usize,
        transferring: usize,
        ready: usize,
    ) -> [usize; 4] {
        self.sample_work(
            admission,
            now,
            closed,
            capture_queued,
            sealing,
            transferring,
            ready,
            0,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn sample_work(
        &mut self,
        admission: &UploadAdmission,
        now: Instant,
        closed: bool,
        capture_queued: bool,
        sealing: usize,
        transferring: usize,
        ready: usize,
        queued_plans: usize,
    ) -> [usize; 4] {
        let eof = closed && !self.closed;
        self.closed = closed;
        let [readers, capacity, codecs, slots] = self.limits;
        if self.clock.update(&admission.grants, now, eof, |old| {
            let congested = !closed && ready != 0 && transferring >= self.provider_slots;
            let pressure = congested && self.backed_up;
            self.backed_up = congested;
            // As on restore, follow runnable work and reclaim one lane per
            // tick under sustained pressure. Keep a producer and a consumer.
            let trim = |limit: usize, previous: usize| {
                if !pressure {
                    return limit;
                }
                let half = limit.div_ceil(2);
                if ready < self.provider_slots.div_ceil(2) {
                    half
                } else {
                    previous.saturating_sub(1).max(1).min(half)
                }
            };
            let mut read = if closed {
                0
            } else if !pressure && capture_queued && sealing >= codecs && codecs > 0 {
                readers.div_ceil(2)
            } else {
                trim(readers, old.0[0] + old.0[1])
            };
            self.lookahead = trim(capacity, self.lookahead);
            let mut seal = trim(codecs, old.0[2]);
            if read + seal > self.width {
                // The last producer and last consumer are liveness floors.
                // Favor durable work already queued, lending its unused
                // workspace back to fresh ranges at the next claim boundary.
                let demand = sealing.saturating_add(queued_plans).max(1);
                seal = seal
                    .min(demand.max(self.width.saturating_sub(read)))
                    .min(self.width.saturating_sub(usize::from(read != 0)));
                read = read.min(self.width.saturating_sub(seal));
            }
            let slots = slots.min(self.provider_slots.saturating_add(1));
            let transfer = if closed || ready > 0 || transferring == 0 {
                slots
            } else {
                // Leave room for at least one refill while upstream is empty.
                slots.min(transferring + 1)
            };
            let lanes = admission.lanes.lock().unwrap_or_else(|e| e.into_inner());
            let inventory = if lanes.active[0] + lanes.waiting[0] == 0 {
                read
            } else {
                (lanes.active[1] + lanes.waiting[1]).min(read.saturating_sub(1))
            };
            Grants([read - inventory, inventory, seal, transfer])
        }) {
            // Pair the wake with the predicate check so a released lane cannot
            // miss a grant increase between checking and parking.
            let _guard = admission.lanes.lock().unwrap_or_else(|e| e.into_inner());
            admission.changed.notify_all();
        }
        let [capture, inventory, seal, transfer] = admission.current();
        [capture + inventory, self.lookahead, seal, transfer]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wider_probes_restore_exact_width_and_trim_unproductive_parallelism() {
        let now = Instant::now();
        let mut window = BandwidthWindow::starting_at(30, 16);
        let mut total = 1;
        for (sec, delta, expected) in [
            (0, 0, 16),
            (5, 100, 20),
            (10, 101, 16),
            (15, 100, 16),
            (20, 100, 20),
            (25, 102, 16),
            (35, 200, 12),
            (40, 99, 12),
            (45, 100, 15),
            (50, 130, 15),
            (55, 130, 18),
        ] {
            // Use realistic byte counts so integer rates preserve 1% changes.
            total += delta * 1_000_000;
            assert_eq!(
                window.update(now + Duration::from_secs(sec), total, 0, false),
                expected
            );
        }
    }

    #[test]
    fn retries_cancel_a_wide_probe_and_honor_the_ceiling() {
        let now = Instant::now();
        let mut window = BandwidthWindow::starting_at(18, 16);
        assert_eq!(window.update(now, 1, 0, false), 16);
        assert_eq!(
            window.update(now + Duration::from_secs(5), 101, 0, false),
            18
        );
        assert_eq!(
            window.update(now + Duration::from_secs(10), 201, 2, false),
            12
        );
    }

    #[test]
    fn skipped_ticks_do_not_replay_and_terminal_edges_do_not_wait() {
        let now = Instant::now();
        let mut clock = Clock::new(now);
        let slots = Allocation::new(Grants([4, 2, 1, 1]));
        let later = now + INTERVAL * 20;
        assert!(clock.update(&slots, later, false, |previous| {
            assert_eq!(previous.0, [4, 2, 1, 1]);
            Grants([2, 3, 2, 1])
        }));
        assert!(!clock.update(&slots, later, false, |_| unreachable!()));
        assert!(clock.update(&slots, later, true, |_| Grants([0, 0, 0, 8])));
        assert_eq!(slots.load().0, [0, 0, 0, 8]);
        assert_eq!(clock.revisions, 2);
    }

    #[test]
    fn final_ranges_release_workspace_before_receipt_eof() {
        let admission = UploadAdmission::default();
        let mut clock = UploadClock::new(3, 8, 4, 4).with_width(4);
        let now = Instant::now();
        assert_eq!(
            clock.sample_work(&admission, now, false, false, 0, 0, 0, 0),
            [3, 8, 1, 4]
        );
        for remaining in [2, 1, 0] {
            clock.remaining_readers(remaining);
            let [readers, _, codecs, _] =
                clock.sample_work(&admission, Instant::now(), false, false, 1, 0, 0, 1);
            assert_eq!(readers, remaining);
            assert_eq!(readers + codecs, 4);
        }
    }

    #[test]
    fn provider_feedback_limits_new_work_without_revoking_active_slots() {
        let admission = UploadAdmission::default();
        let mut clock = UploadClock::new(4, 16, 4, 8);
        let now = Instant::now();
        clock.provider_capacity(2);
        assert_eq!(
            clock.sample_work(&admission, now, false, false, 1, 6, 2, 0)[3],
            3
        );
        assert_eq!(
            clock.sample_work(&admission, now + INTERVAL, false, false, 1, 3, 2, 0)[1],
            8
        );
        clock.provider_capacity(16);
        assert_eq!(
            clock.sample_work(&admission, now + INTERVAL * 2, true, false, 1, 3, 2, 0)[3],
            8
        );
    }

    #[test]
    fn sustained_ready_backlog_yields_lanes_and_starvation_restores_them() {
        let admission = UploadAdmission::default();
        let mut clock = UploadClock::new(29, 32, 30, 16).with_width(30);
        let now = Instant::now();
        for tick in 0..20 {
            let [read, plans, seal, net] = clock.sample_work(
                &admission,
                now + INTERVAL * tick,
                false,
                false,
                0,
                16,
                16,
                1,
            );
            assert_eq!(net, 16);
            assert!(read + seal <= 30 && read >= 1 && seal >= 1 && plans >= 1);
            if tick == 19 {
                assert_eq!((read, seal, plans), (1, 1, 1));
            }
        }
        assert_eq!(
            clock.sample_work(&admission, now + INTERVAL * 20, false, false, 0, 0, 0, 1),
            [29, 32, 1, 16]
        );
    }

    #[test]
    fn upload_pressure_requires_two_ticks_and_eof_restores_drain_capacity() {
        let admission = UploadAdmission::default();
        let mut clock = UploadClock::new(8, 12, 6, 6);
        let now = Instant::now();
        assert_eq!(
            clock.sample(&admission, now, false, false, 3, 6, 3),
            [8, 12, 6, 6]
        );
        assert_eq!(
            clock.sample(&admission, now + INTERVAL, false, false, 3, 6, 3),
            [4, 6, 3, 6]
        );
        assert_eq!(
            clock.sample(&admission, now + INTERVAL, true, false, 2, 1, 3),
            [0, 12, 6, 6]
        );
    }

    #[test]
    fn inventory_and_capture_reclaim_separate_credits() {
        let admission = UploadAdmission::default();
        let mut clock = UploadClock::new(4, 6, 3, 2);
        let now = Instant::now();
        clock.sample(&admission, now, false, false, 0, 2, 1);
        clock.sample(&admission, now + INTERVAL, false, false, 0, 2, 1);
        std::thread::scope(|scope| {
            let inventory = (0..1).map(|_| admission.inventory()).collect::<Vec<_>>();
            let readers = (0..1).map(|_| admission.enter()).collect::<Vec<_>>();
            let (tx, rx) = std::sync::mpsc::channel();
            let shared = &admission;
            scope.spawn(move || {
                let _inventory = shared.inventory();
                tx.send("inventory").unwrap();
                let _reader = shared.enter();
                tx.send("reader").unwrap();
            });
            drop(inventory);
            assert_eq!(
                rx.recv_timeout(Duration::from_secs(2)).unwrap(),
                "inventory"
            );
            assert!(rx.try_recv().is_err());
            // More readers may start without taking a permit from live work.
            clock.sample(&admission, now + INTERVAL * 2, false, false, 0, 0, 0);
            assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), "reader");
            drop(readers);
        });
    }

    #[test]
    fn sparse_receipts_must_cover_the_exact_frozen_set() {
        let mut completed = Completions::new(65);
        completed.accept(64).unwrap();
        assert!(completed.accept(64).is_err());
        assert!(completed.accept(65).is_err());
        assert!(completed.finish().is_err());
        for index in 0..64 {
            completed.accept(index).unwrap();
        }
        completed.finish().unwrap();
        assert!(completed.words.is_empty());
    }
}
