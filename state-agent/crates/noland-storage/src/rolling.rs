use std::future::{poll_fn, Future};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::Poll;

use noland_state_core::{Result, StateError};

type TransferFuture<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

type Usage = (usize, u64);

/// Completion receipts release objects while retaining one process slot until
/// the group's child has exited. Zero remaining slots means the owner retired
/// this group; a late notice must not debit a replacement transfer.
#[derive(Clone)]
pub struct UploadReservation(Arc<Group>);

struct Group {
    remaining: Mutex<Usage>,
    total: Arc<Mutex<Usage>>,
}

impl UploadReservation {
    pub fn completed(&self, count: usize, bytes: u64) {
        self.release(count, bytes, 1);
    }

    fn release(&self, count: usize, bytes: u64, floor: usize) {
        // Lock order is group then window. No user code runs under either.
        let mut remaining = self.0.remaining.lock().unwrap_or_else(|e| e.into_inner());
        let count = count.min(remaining.0.saturating_sub(floor));
        let bytes = bytes.min(remaining.1);
        if count == 0 && bytes == 0 {
            return;
        }
        let mut total = self.0.total.lock().unwrap_or_else(|e| e.into_inner());
        remaining.0 -= count;
        remaining.1 -= bytes;
        total.0 -= count;
        total.1 -= bytes;
    }
}

/// Only the window owns this guard. Receipt callbacks can outlive the future.
struct ActiveGroup(UploadReservation);

impl Drop for ActiveGroup {
    fn drop(&mut self) {
        self.0.release(usize::MAX, u64::MAX, 0);
    }
}

/// A small, scoped set of transfers. Slots are refilled on *any* completion,
/// rather than waiting for a whole wave. No detached tasks survive cancellation:
/// dropping the window drops every child future before its borrowed owner.
pub struct RollingUploadWindow<'a, T> {
    tasks: Vec<(ActiveGroup, TransferFuture<'a, T>)>,
    total: Arc<Mutex<Usage>>,
    max_count: usize,
    max_bytes: u64,
}

impl<'a, T> RollingUploadWindow<'a, T> {
    pub fn new(max_count: usize, max_bytes: u64) -> Self {
        Self {
            tasks: Vec::new(),
            total: Arc::default(),
            max_count: max_count.clamp(1, 32),
            max_bytes: max_bytes.max(1),
        }
    }

    /// Coherent object and byte totals, independent of active group count.
    pub fn usage(&self) -> (usize, u64) {
        *self.total.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn len(&self) -> usize {
        self.usage().0
    }

    pub fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }

    pub fn bytes(&self) -> u64 {
        self.usage().1
    }

    pub fn can_push(&self, bytes: u64) -> bool {
        self.can_push_count(1, bytes)
    }

    pub fn can_push_count(&self, count: usize, bytes: u64) -> bool {
        let (used, weight) = self.usage();
        count > 0 && count <= self.max_count - used && bytes <= self.max_bytes - weight
    }

    pub fn push(
        &mut self,
        bytes: u64,
        transfer: impl Future<Output = Result<T>> + Send + 'a,
    ) -> Result<()> {
        self.push_count(1, bytes, transfer)
    }

    /// A grouped backend request still reserves one slot per object, not just
    /// one per process, so batching cannot multiply concurrency or memory.
    pub fn push_count(
        &mut self,
        count: usize,
        bytes: u64,
        transfer: impl Future<Output = Result<T>> + Send + 'a,
    ) -> Result<()> {
        self.push_tracked(count, bytes, move |_| transfer)
    }

    pub fn push_tracked<F: Future<Output = Result<T>> + Send + 'a>(
        &mut self,
        count: usize,
        bytes: u64,
        make: impl FnOnce(UploadReservation) -> F,
    ) -> Result<()> {
        {
            let mut total = self.total.lock().unwrap_or_else(|e| e.into_inner());
            if count == 0 || count > self.max_count - total.0 || bytes > self.max_bytes - total.1 {
                return Err(StateError::Invalid(
                    "upload window count/byte budget exceeded".into(),
                ));
            }
            total.0 += count;
            total.1 += bytes;
        }
        let guard = ActiveGroup(UploadReservation(Arc::new(Group {
            remaining: Mutex::new((count, bytes)),
            total: Arc::clone(&self.total),
        })));
        let future = make(guard.0.clone());
        self.tasks.push((guard, Box::pin(future)));
        Ok(())
    }

    pub async fn next(&mut self) -> Option<Result<T>> {
        poll_fn(|cx| {
            if self.tasks.is_empty() {
                return Poll::Ready(None);
            }
            for index in 0..self.tasks.len() {
                if let Poll::Ready(result) = self.tasks[index].1.as_mut().poll(cx) {
                    // Keep older peers ahead of refills. Swapping the newest
                    // ready task to the front can starve a middle slot forever.
                    // At most 31 pinned handles move, never the futures.
                    let (guard, future) = self.tasks.remove(index);
                    drop(future);
                    drop(guard);
                    return Poll::Ready(Some(result));
                }
            }
            Poll::Pending
        })
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };
    use std::time::Duration;
    use tokio::sync::oneshot;

    #[tokio::test]
    async fn immediate_refills_cannot_starve_an_admitted_peer() {
        let mut window = RollingUploadWindow::new(3, 3);
        for id in 0..3 {
            window.push(1, async move { Ok(id) }).unwrap();
        }
        let mut finished = Vec::new();
        for id in 3..6 {
            finished.push(window.next().await.unwrap().unwrap());
            window.push(1, async move { Ok(id) }).unwrap();
        }
        finished.sort_unstable();
        assert_eq!(finished, [0, 1, 2]);
    }

    #[tokio::test]
    async fn stale_group_notice_cannot_release_replacement_credits() {
        let mut window = RollingUploadWindow::<()>::new(3, u64::MAX);
        let mut stale = None;
        window
            .push_tracked(3, u64::MAX, |credit| {
                stale = Some(credit.clone());
                credit.completed(2, 1);
                async { Err(StateError::Storage("failed group".into())) }
            })
            .unwrap();
        assert_eq!(window.usage(), (1, u64::MAX - 1));
        assert!(!window.can_push(2));
        assert!(window.next().await.unwrap().is_err());
        window.push_count(3, 37, std::future::pending()).unwrap();
        stale.unwrap().completed(3, u64::MAX);
        assert_eq!(window.usage(), (3, 37));
    }

    #[tokio::test]
    #[ignore = "serial rolling admission and refill with held provider peers"]
    async fn rolling_refill_profile() {
        for slots in [2, 8, 32] {
            for _ in 0..5 {
                let mut window = RollingUploadWindow::new(slots, slots as u64 * 1024);
                for _ in 1..slots {
                    window.push(1024, std::future::pending()).unwrap();
                }
                let start = std::time::Instant::now();
                for n in 0..4096 {
                    assert_eq!(
                        (window.len(), window.bytes()),
                        (slots - 1, (slots as u64 - 1) * 1024)
                    );
                    assert!(window.can_push(1024));
                    window
                        .push_tracked(1, 1024, |credit| async move {
                            credit.completed(1, 1024);
                            Ok(n)
                        })
                        .unwrap();
                    assert!(!window.can_push(1));
                    assert_eq!(window.next().await.unwrap().unwrap(), n);
                }
                println!("slots={slots} refill_us={}", start.elapsed().as_micros());
            }
        }
    }

    #[tokio::test]
    async fn a_completed_group_member_releases_capacity_before_the_straggler_exits() {
        let mut window = RollingUploadWindow::new(3, 30);
        let (sent, received) = oneshot::channel();
        let (done, finish) = oneshot::channel();
        window
            .push_tracked(3, 30, |reservation| async move {
                reservation.completed(1, 10);
                sent.send(()).unwrap();
                finish.await.unwrap();
                Ok(3)
            })
            .unwrap();
        tokio::select! { _ = received => {}, _ = window.next() => panic!("group completed too soon") }
        assert_eq!((window.len(), window.bytes()), (2, 20));
        window.push(10, async { Ok(1) }).unwrap();
        assert_eq!(window.next().await.unwrap().unwrap(), 1);
        done.send(()).unwrap();
        assert_eq!(window.next().await.unwrap().unwrap(), 3);
        assert!(window.is_empty());
    }

    #[tokio::test]
    async fn refills_while_the_first_pack_is_still_slow_and_enforces_both_bounds() {
        let mut window = RollingUploadWindow::new(2, 10);
        let (release, slow) = oneshot::channel();
        window
            .push(6, async {
                slow.await.unwrap();
                Ok(1)
            })
            .unwrap();
        assert!(!window.can_push(5));
        window.push(4, async { Ok(2) }).unwrap();
        assert!(!window.can_push(0)); // Count is bounded even for empty objects.
        assert_eq!(window.next().await.unwrap().unwrap(), 2);
        assert_eq!(window.bytes(), 6);
        window.push(4, async { Ok(3) }).unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(1), window.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap(),
            3
        );
        assert_eq!(window.len(), 1);
        release.send(()).unwrap();
        assert_eq!(window.next().await.unwrap().unwrap(), 1);
        assert!(window.next().await.is_none());
        assert_eq!(window.bytes(), 0);
        assert!(window.push(11, async { Ok(4) }).is_err());
    }

    #[tokio::test]
    async fn grouping_reserves_each_object_and_releases_the_entire_batch() {
        let mut window = RollingUploadWindow::new(3, 100);
        window.push_count(2, 60, async { Ok(2) }).unwrap();
        assert_eq!(window.len(), 2);
        assert!(!window.can_push_count(2, 1));
        assert!(!window.can_push_count(1, 41));
        assert!(window.can_push_count(1, 40));
        assert!(!window.can_push_count(0, 0));
        assert_eq!(window.next().await.unwrap().unwrap(), 2);
        assert_eq!((window.len(), window.bytes()), (0, 0));
    }

    #[tokio::test]
    async fn cancellation_drops_every_started_transfer_before_returning() {
        struct Active(Arc<AtomicUsize>);
        impl Drop for Active {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::SeqCst);
            }
        }
        let active = Arc::new(AtomicUsize::new(0));
        let mut window = RollingUploadWindow::<()>::new(3, 12);
        for _ in 0..3 {
            let active = active.clone();
            window
                .push(4, async move {
                    active.fetch_add(1, Ordering::SeqCst);
                    let _guard = Active(active);
                    std::future::pending::<Result<()>>().await
                })
                .unwrap();
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(10), window.next())
                .await
                .is_err()
        );
        assert_eq!(active.load(Ordering::SeqCst), 3);
        drop(window);
        assert_eq!(active.load(Ordering::SeqCst), 0);
    }
}
