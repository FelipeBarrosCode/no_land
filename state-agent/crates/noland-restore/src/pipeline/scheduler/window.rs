// SPDX-License-Identifier: GPL-3.0-only
//! The file planner proposes independent heads. Pack admission remains the
//! only owner of the queue, including when several files share a head.
use super::*;

type Head = (RestorePriority, Reverse<usize>, u32, usize, usize);
pub(super) const HEAD_BYTES: usize = 2 * std::mem::size_of::<Head>();

pub(super) fn class(bytes: u64) -> usize {
    match bytes >> 20 {
        0 => 0,
        1..=63 => 1,
        64..=1023 => 2,
        _ => 3,
    }
}

#[derive(Default)]
pub(super) struct Progress {
    pub cursor: AtomicU64,
    pub retained: AtomicU64,
}

impl Progress {
    pub fn update(&self, cursor: u64, retained: u64) -> bool {
        let old = self.cursor.swap(cursor, Ordering::Release);
        let bytes = self.retained.swap(retained, Ordering::Release);
        old != cursor || bytes != retained
    }
}

#[derive(Clone, Copy)]
pub(super) struct Policy {
    pub files: bool,
    pub packs: bool,
    pub adaptive: bool,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            files: true,
            packs: true,
            adaptive: true,
        }
    }
}

pub(super) struct Window {
    pub policy: Policy,
    heads: [Vec<Head>; 4],
    active: [usize; 4],
    targets: [usize; 4],
    blocked: usize,
    ahead: u64,
}

impl Default for Window {
    fn default() -> Self {
        Self {
            policy: Policy {
                files: false,
                packs: false,
                adaptive: false,
            },
            heads: Default::default(),
            active: [0; 4],
            targets: [32, 16, 4, 2],
            blocked: 0,
            ahead: 64 << 20,
        }
    }
}

impl Window {
    pub fn limits(&mut self, downloads: usize, bytes: u64) {
        let n = downloads.clamp(1, 32);
        self.targets = [
            32,
            (n * 2).clamp(16, 32),
            n.clamp(4, 8),
            n.div_ceil(2).clamp(2, 4),
        ];
        // At most half the retention pool can belong to a single file.
        self.ahead = (bytes / 2).min(128 << 20);
    }

    pub fn remove(&mut self, file: &File) {
        if file.started && !file.completed {
            self.active[file.class] -= 1;
            self.blocked -= usize::from(file.deferred);
        }
    }

    pub fn update(&mut self, file: &mut File, starts: &[u64], stats: &Stats) {
        file.deferred = false;
        if !file.started || file.completed {
            return;
        }
        self.active[file.class] += 1;
        if self.policy.packs && file.frontier < file.end {
            let next = starts[file.frontier as usize];
            let lead = next.saturating_sub(file.cursor);
            // A known gap behind the dispatch frontier is already in flight.
            // Prefer another file rather than feeding that gap more payloads.
            // Readback is sticky: once lost, finish the file to release it.
            let pressure = self.policy.adaptive && stats.pressure.load(Ordering::Relaxed) != 0;
            let limit = if pressure { 0 } else { self.ahead };
            file.deferred = lead > 0 && !file.readback && (file.gap.is_some() || lead >= limit);
        }
        self.blocked += usize::from(file.deferred);
        stats
            .peak_active
            .fetch_max(self.active.iter().sum::<usize>() as u64, Ordering::Relaxed);
        stats
            .peak_blocked
            .fetch_max(self.blocked as u64, Ordering::Relaxed);
    }
}

impl Graph {
    pub(super) fn configure(&mut self, jobs: &[PackJob], policy: Policy, stats: &Stats) {
        self.window.policy = policy;
        stats.coordinated.store(1, Ordering::Relaxed);
        if !policy.files {
            return;
        }
        let mut counts = [0; 4];
        for file in &self.files {
            counts[file.class] += 1;
        }
        self.window.heads = counts.map(Vec::with_capacity);
        for (index, file) in self.files.iter().enumerate() {
            let head = self.packs[file.begin as usize] as usize;
            let fanout = self.offsets[head + 1] - self.offsets[head];
            self.window.heads[file.class].push((
                jobs[head].priority,
                Reverse(fanout),
                file.remaining,
                head,
                index,
            ));
        }
        for heads in &mut self.window.heads {
            heads.sort_unstable_by(|a, b| b.cmp(a));
        }
    }

    pub(super) fn select(&mut self, queue: &Queue, stats: &Stats) -> usize {
        let &(priority, Reverse(score), ranked) = queue.ranked.first().expect("pending pack");
        let window = &mut self.window;
        if score.gaps != 0 || score.contiguous != 0 || score.inline_closes != 0 {
            return ranked;
        }
        if !window.policy.files {
            return ranked;
        }
        let pressure = window.policy.adaptive && stats.pressure.load(Ordering::Relaxed) != 0;
        let mut best = None;
        for (class, heads) in window.heads.iter_mut().enumerate() {
            let target = if pressure {
                window.targets[class].div_ceil(2)
            } else {
                window.targets[class]
            };
            if window.active[class] >= target {
                continue;
            }
            // Lazy deletion: each dependency head is visited at most once
            // beyond the four constant-time peeks per dispatch.
            while let Some(&head) = heads.last() {
                if self.files[head.4].started || queue.jobs[head.3].is_none() {
                    heads.pop();
                    continue;
                }
                if head.0 == priority && best.is_none_or(|old| head < old) {
                    best = Some(head);
                }
                break;
            }
        }
        if let Some((_, _, _, opener, _)) = best {
            // During cold start an admitted head is not proof of progress.
            // Spread streams across independent files before speculating.
            if score.next == 0 || ((pressure || score.inline_next == 0) && score.closes == 0) {
                if opener != ranked {
                    stats.redirected.fetch_add(1, Ordering::Relaxed);
                }
                return opener;
            }
        }
        // Only a preference. Never wait on a slow pack, a dropped hint, or
        // a lower priority tier when the transfer still has capacity.
        ranked
    }
}
