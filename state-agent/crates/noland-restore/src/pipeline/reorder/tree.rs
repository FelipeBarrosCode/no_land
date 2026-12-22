// SPDX-License-Identifier: GPL-3.0-only
//! The manifest determines the exact file tree, independent of arrival order.
//! Hash complete subtrees directly from the writer's slice. Only split leaves
//! own plaintext. A failed reservation discards this file's entire tree.
use super::*;
use blake3::hazmat::{self, HasherExt, Mode};

#[derive(Default, Debug, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub struct TreeMetrics {
    pub peak_bytes: u64,
    pub hash_us: u64,
    pub records: u64,
    pub fallbacks: u64,
    pub disordered_verified_bytes: u64,
}

#[derive(Default)]
pub(super) struct Counters {
    live: AtomicU64,
    peak: AtomicU64,
    time: AtomicU64,
    records: AtomicU64,
    fallbacks: AtomicU64,
    recovered: AtomicU64,
}
impl Counters {
    pub(super) fn snapshot(&self) -> TreeMetrics {
        TreeMetrics {
            peak_bytes: self.peak.load(Ordering::Relaxed),
            hash_us: self.time.load(Ordering::Relaxed),
            records: self.records.load(Ordering::Relaxed),
            fallbacks: self.fallbacks.load(Ordering::Relaxed),
            disordered_verified_bytes: self.recovered.load(Ordering::Relaxed),
        }
    }
}

struct Charge(Arc<Budget>, u64);
impl Charge {
    fn take<T>(budget: &Arc<Budget>) -> Option<Self> {
        let n = (size_of::<T>() + 32) as u64;
        let old = budget
            .used
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                v.checked_add(n).filter(|&v| v <= budget.limit)
            })
            .ok()?;
        budget.peak.fetch_max(old + n, Ordering::Relaxed);
        let live = budget.trees.live.fetch_add(n, Ordering::Relaxed) + n;
        budget.trees.peak.fetch_max(live, Ordering::Relaxed);
        Some(Self(Arc::clone(budget), n))
    }
}
impl Drop for Charge {
    fn drop(&mut self) {
        self.0.trees.live.fetch_sub(self.1, Ordering::Relaxed);
        self.0.used.fetch_sub(self.1, Ordering::Relaxed);
    }
}

struct Leaf {
    data: [u8; 1024],
    seen: [u64; 16],
    count: usize,
    _charge: Charge,
}
struct Branch {
    children: [Node; 2],
    _charge: Charge,
}
#[derive(Default)]
enum Node {
    #[default]
    Empty,
    Split(Box<Branch>),
    Partial(Box<Leaf>),
    Done([u8; 32]),
}
fn invalid() -> StateError {
    StateError::Integrity("invalid restore hash coverage".into())
}

impl Node {
    fn prefix(&self, len: u64) -> u64 {
        match self {
            Self::Empty => 0,
            Self::Done(_) => len,
            Self::Partial(leaf) => {
                leaf.seen.iter().take_while(|&&x| x == u64::MAX).count() as u64 * 64
                    + leaf
                        .seen
                        .iter()
                        .find(|&&x| x != u64::MAX)
                        .map_or(0, |v| v.trailing_ones() as u64)
            }
            Self::Split(b) => {
                let left = hazmat::left_subtree_len(len);
                let prefix = b.children[0].prefix(left);
                if prefix == left {
                    left + b.children[1].prefix(len - left)
                } else {
                    prefix
                }
            }
        }
    }
    fn insert(
        &mut self,
        budget: &Arc<Budget>,
        start: u64,
        len: u64,
        offset: u64,
        bytes: &[u8],
        root: bool,
    ) -> Result<bool> {
        if bytes.is_empty()
            || offset < start
            || offset - start >= len
            || bytes.len() as u64 > len - (offset - start)
        {
            return Err(invalid());
        }
        let hash = |input: &[u8]| {
            if root {
                *blake3::hash(input).as_bytes()
            } else {
                blake3::Hasher::new()
                    .set_input_offset(start)
                    .update(input)
                    .finalize_non_root()
            }
        };
        if bytes.len() as u64 == len {
            if !matches!(self, Self::Empty) {
                return Err(invalid());
            }
            *self = Self::Done(hash(bytes));
        } else if len <= 1024 {
            if matches!(self, Self::Empty) {
                let Some(charge) = Charge::take::<Leaf>(budget) else {
                    return Ok(false);
                };
                *self = Self::Partial(Box::new(Leaf {
                    data: [0; 1024],
                    seen: [0; 16],
                    count: 0,
                    _charge: charge,
                }));
            }
            let Self::Partial(leaf) = self else {
                return Err(invalid());
            };
            let at = (offset - start) as usize;
            for i in at..at + bytes.len() {
                let mask = 1 << (i % 64);
                if leaf.seen[i / 64] & mask != 0 {
                    return Err(invalid());
                }
                leaf.seen[i / 64] |= mask;
            }
            leaf.data[at..at + bytes.len()].copy_from_slice(bytes);
            leaf.count += bytes.len();
            if leaf.count == len as usize {
                *self = Self::Done(hash(&leaf.data[..leaf.count]));
            }
        } else {
            if matches!(self, Self::Empty) {
                let Some(charge) = Charge::take::<Branch>(budget) else {
                    return Ok(false);
                };
                *self = Self::Split(Box::new(Branch {
                    children: Default::default(),
                    _charge: charge,
                }));
            }
            let Self::Split(b) = self else {
                return Err(invalid());
            };
            let left = hazmat::left_subtree_len(len);
            let mid = start + left;
            let cut = mid.saturating_sub(offset).min(bytes.len() as u64) as usize;
            if cut > 0
                && !b.children[0].insert(budget, start, left, offset, &bytes[..cut], false)?
            {
                return Ok(false);
            }
            if cut < bytes.len()
                && !b.children[1].insert(
                    budget,
                    mid,
                    len - left,
                    offset.max(mid),
                    &bytes[cut..],
                    false,
                )?
            {
                return Ok(false);
            }
            if let [Self::Done(a), Self::Done(c)] = &b.children {
                *self = Self::Done(if root {
                    *hazmat::merge_subtrees_root(a, c, Mode::Hash).as_bytes()
                } else {
                    hazmat::merge_subtrees_non_root(a, c, Mode::Hash)
                });
            }
        }
        Ok(true)
    }
}

pub(in crate::pipeline) struct Tree {
    node: Node,
    _charge: Charge,
}
impl Tree {
    pub fn place(
        slot: &mut Option<Box<Self>>,
        budget: &Arc<Budget>,
        len: u64,
        offset: u64,
        bytes: &[u8],
        last: bool,
        disordered: bool,
    ) -> Result<Option<(u64, Option<blake3::Hash>)>> {
        let now = Instant::now();
        let stats = &budget.trees;
        stats.records.fetch_add(1, Ordering::Relaxed);
        if slot.is_none() {
            *slot = Charge::take::<Self>(budget).map(|c| {
                Box::new(Self {
                    node: Node::Empty,
                    _charge: c,
                })
            });
        }
        let ok = match slot {
            Some(t) => t.node.insert(budget, 0, len, offset, bytes, true)?,
            None => false,
        };
        stats.time.fetch_add(elapsed_us(now), Ordering::Relaxed);
        if !ok {
            *slot = None;
            stats.fallbacks.fetch_add(1, Ordering::Relaxed);
            budget.exhausted.fetch_add(1, Ordering::Relaxed);
            return Ok(None);
        }
        let node = &slot.as_ref().unwrap().node;
        match (node, last) {
            (Node::Done(cv), true) => {
                let digest = blake3::Hash::from(*cv);
                *slot = None;
                if disordered {
                    stats.recovered.fetch_add(len, Ordering::Relaxed);
                }
                Ok(Some((len, Some(digest))))
            }
            (Node::Done(_), false) | (_, true) => Err(invalid()),
            _ => Ok(Some((node.prefix(len), None))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn shuffled_split_leaves_match_standard_digest() {
        let b = Budget::new(8 << 20);
        let mut seed = 1234567u64;
        let mut next = || {
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
            (seed >> 32) as usize
        };
        let data: Vec<_> = (0..2_100_000).map(|_| next() as u8).collect();
        for k in 0..2000 {
            let n = match k {
                0..=5 => [1023, 1024, 1025, 2048, 2049, data.len()][k],
                _ => 1 + next() % 32000,
            };
            let mut parts = vec![];
            let mut i = 0;
            while i < n {
                let j = n.min(i + 1 + next() % 3500);
                parts.push((i, j));
                i = j;
            }
            let mut slot = None;
            while !parts.is_empty() {
                let (i, j) = parts.swap_remove(next() % parts.len());
                let (_, hash) = Tree::place(
                    &mut slot,
                    &b,
                    n as u64,
                    i as u64,
                    &data[i..j],
                    parts.is_empty(),
                    true,
                )
                .unwrap()
                .unwrap();
                if parts.is_empty() {
                    assert_eq!(hash, Some(blake3::hash(&data[..n])));
                }
            }
            assert_eq!(b.used.load(Ordering::Relaxed), 0);
        }
    }
    #[test]
    fn exhausted_or_overlapping_tree_cannot_return_a_digest() {
        let b = Budget::new(600);
        assert!(Tree::place(&mut None, &b, 2048, 1, &[1], false, true)
            .unwrap()
            .is_none());
        assert_eq!(b.used.load(Ordering::Relaxed), 0);
        let b = Budget::new(8192);
        let mut slot = None;
        Tree::place(&mut slot, &b, 2048, 1, &[1], false, true).unwrap();
        assert!(Tree::place(&mut slot, &b, 2048, 1, &[1], false, true).is_err());
    }
}
