// SPDX-License-Identifier: GPL-3.0-only
//! Retain only already-written, authenticated payloads. No channel permits,
//! descriptors, or decoder leases are held while waiting for a gap to close.
use super::{assembly::Input, *};
mod tree;
pub(super) use tree::Tree;
pub use tree::TreeMetrics;

pub(super) fn budget(resources: WorkerResources, working: u64) -> u64 {
    if resources.io_pressure {
        return 0;
    }
    let mib = match resources.available_memory.unwrap_or(0) >> 30 {
        0..=1 => 0,
        2..=3 => 32,
        4..=7 => 64,
        8..=15 => 128,
        16..=31 => 256,
        _ => 512,
    };
    (mib << 20).min(resources.memory_budget_bytes().saturating_sub(working))
}

#[derive(Default)]
pub(super) struct Budget {
    trees: tree::Counters,
    limit: u64,
    used: AtomicU64,
    peak: AtomicU64,
    chunks: AtomicU64,
    peak_chunks: AtomicU64,
    recovered: AtomicU64,
    closures: AtomicU64,
    exhausted: AtomicU64,
    file_limit_hits: AtomicU64,
    gap_us: AtomicU64,
}

impl Budget {
    pub fn enabled(&self) -> bool {
        self.limit != 0
    }
    pub fn new(limit: u64) -> Arc<Self> {
        Arc::new(Self {
            limit,
            ..Self::default()
        })
    }

    pub fn snapshot(&self, io: &mut PipelineIoMetrics) {
        io.tree_hash = self.trees.snapshot();
        io.reorder_current_bytes = self.used.load(Ordering::Relaxed);
        io.reorder_peak_bytes = self.peak.load(Ordering::Relaxed);
        io.reorder_peak_chunks = self.peak_chunks.load(Ordering::Relaxed);
        io.reorder_recovered_bytes = self.recovered.load(Ordering::Relaxed);
        io.gap_closures = self.closures.load(Ordering::Relaxed);
        io.reorder_budget_exhaustions = self.exhausted.load(Ordering::Relaxed);
        io.reorder_file_limit_hits = self.file_limit_hits.load(Ordering::Relaxed);
        io.reorder_pool_limit_hits = io
            .reorder_budget_exhaustions
            .saturating_sub(io.reorder_file_limit_hits);
        io.reorder_gap_us = self.gap_us.load(Ordering::Relaxed);
    }
}

pub(super) struct Gaps {
    budget: Arc<Budget>,
    started: Instant,
    bytes: u64,
    chunks: BTreeMap<u64, Input>,
}

impl Drop for Gaps {
    fn drop(&mut self) {
        self.budget
            .gap_us
            .fetch_add(elapsed_us(self.started), Ordering::Relaxed);
        let count = self.chunks.len() as u64;
        self.chunks.clear();
        self.budget.used.fetch_sub(self.bytes, Ordering::Relaxed);
        self.budget.chunks.fetch_sub(count, Ordering::Relaxed);
    }
}

impl Gaps {
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    pub fn retain(
        slot: &mut Option<Box<Self>>,
        budget: &Arc<Budget>,
        offset: u64,
        input: Input,
    ) -> Result<bool> {
        // Charge shared capacity per placement conservatively. A single file
        // cannot starve all other files. Never wait for another writer to free space.
        let charge = input.charge();
        let prior = slot.as_ref().map_or(0, |g| g.bytes);
        if slot
            .as_ref()
            .is_some_and(|g| g.chunks.contains_key(&offset))
        {
            return Err(StateError::Integrity("duplicate retained placement".into()));
        }
        let exceeds_file = prior.saturating_add(charge) > budget.limit / 2;
        let reserved = if !exceeds_file {
            budget
                .used
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |used| {
                    used.checked_add(charge).filter(|&n| n <= budget.limit)
                })
                .ok()
        } else {
            None
        };
        let Some(used) = reserved else {
            budget.exhausted.fetch_add(1, Ordering::Relaxed);
            if exceeds_file {
                budget.file_limit_hits.fetch_add(1, Ordering::Relaxed);
            }
            *slot = None;
            return Ok(false);
        };
        let gaps = slot.get_or_insert_with(|| {
            Box::new(Self {
                budget: Arc::clone(budget),
                started: Instant::now(),
                bytes: 0,
                chunks: BTreeMap::new(),
            })
        });
        gaps.chunks.insert(offset, input);
        gaps.bytes += charge;
        budget.peak.fetch_max(used + charge, Ordering::Relaxed);
        let count = budget.chunks.fetch_add(1, Ordering::Relaxed) + 1;
        budget.peak_chunks.fetch_max(count, Ordering::Relaxed);
        Ok(true)
    }

    pub fn advance(
        slot: &mut Option<Box<Self>>,
        cursor: &mut u64,
        hasher: &mut blake3::Hasher,
    ) -> Result<()> {
        let Some(gaps) = slot else { return Ok(()) };
        while let Some((&offset, _)) = gaps.chunks.first_key_value() {
            if offset < *cursor {
                return Err(StateError::Integrity(
                    "overlapping retained placement".into(),
                ));
            }
            if offset != *cursor {
                return Ok(());
            }
            let (_, input) = gaps.chunks.pop_first().unwrap();
            let charge = input.charge();
            let bytes = input.bytes();
            hasher.update(bytes);
            *cursor += bytes.len() as u64;
            gaps.budget
                .recovered
                .fetch_add(bytes.len() as u64, Ordering::Relaxed);
            drop(input);
            gaps.bytes -= charge;
            gaps.budget.used.fetch_sub(charge, Ordering::Relaxed);
            gaps.budget.chunks.fetch_sub(1, Ordering::Relaxed);
        }
        gaps.budget.closures.fetch_add(1, Ordering::Relaxed);
        *slot = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_releases_capacity_and_global_limit_never_blocks_another_file() {
        let make = || Input::Single(Vec::with_capacity(8192));
        let charge = make().charge();
        let budget = Budget::new(2 * charge);
        let mut first = None;
        let mut second = None;
        let mut third = None;
        assert!(Gaps::retain(&mut first, &budget, 1, make()).unwrap());
        assert!(Gaps::retain(&mut second, &budget, 1, make()).unwrap());
        assert!(!Gaps::retain(&mut third, &budget, 1, make()).unwrap());
        drop(first);
        assert!(Gaps::retain(&mut third, &budget, 1, make()).unwrap());
        drop((second, third));
        assert_eq!(budget.used.load(Ordering::Relaxed), 0);
        assert_eq!(budget.chunks.load(Ordering::Relaxed), 0);
        assert_eq!(budget.peak.load(Ordering::Relaxed), 2 * charge);
    }

    #[test]
    fn admission_only_uses_unreserved_memory() {
        let mut resources = WorkerResources {
            logical_cpus: 16,
            available_memory: Some(20 << 30),
            io_pressure: false,
        };
        assert_eq!(budget(resources, 0), 256 << 20);
        assert_eq!(
            budget(resources, resources.memory_budget_bytes() - 1024),
            1024
        );
        resources.io_pressure = true;
        assert_eq!(budget(resources, 0), 0);
        resources.io_pressure = false;
        resources.available_memory = None;
        assert_eq!(budget(resources, 0), 0);
    }
}
