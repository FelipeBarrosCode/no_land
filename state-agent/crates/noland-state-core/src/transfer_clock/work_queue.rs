// SPDX-License-Identifier: GPL-3.0-only
//! One bounded pool for both range and durable-plan claims. No thread owns
//! a stage. A range can block on the receipt channel, so always leave one
//! lane for the codec that can unblock it. The coordinator never waits for
//! a worker while holding the claim lock.
use super::UploadAdmission;
use crate::{Result, StateError};
use std::collections::VecDeque;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Condvar, Mutex,
};

type Inventory = Arc<dyn Fn(bool) -> Option<Publication> + Send + Sync>;
pub type Publication = Box<dyn FnOnce() + Send>;

/// Schedule bounded provider publication work. Returning
/// the task gives the caller an immediate inline fallback even if every
/// producer is blocked on the very upload whose receipt will free it.
pub trait PublicationExecutor: Send + Sync {
    fn try_publish(&self, task: Publication) -> std::result::Result<(), Publication>;
}

struct Pending<T> {
    source: Option<Inventory>,
    captures: VecDeque<Publication>,
    journal: Option<Publication>,
    workspaces: usize,
    preparing: usize,
    ranges: usize,
    plans: VecDeque<T>,
    publication: VecDeque<Publication>,
    idle: usize,
    readers: usize,
    closing: bool,
}

pub struct WorkQueue<T> {
    pending: Mutex<Pending<T>>,
    wake: Condvar,
    capacity: usize,
    readers: usize,
}

enum Claim<T> {
    Range(Inventory, bool),
    Capture(Publication),
    Plan(T),
    Publish(Publication),
}

impl<T: Send> PublicationExecutor for WorkQueue<T> {
    fn try_publish(&self, task: Publication) -> std::result::Result<(), Publication> {
        let mut p = self.pending.lock().unwrap();
        if p.closing
            || (p.idle <= p.publication.len()
                && (p.workspaces == usize::MAX || p.publication.len() >= self.capacity))
        {
            return Err(task);
        }
        p.publication.push_back(task);
        self.wake.notify_one();
        Ok(())
    }
}

impl<T> WorkQueue<T> {
    pub fn new(ranges: usize, readers: usize, capacity: usize) -> Arc<Self> {
        Arc::new(Self {
            pending: Mutex::new(Pending {
                source: None,
                captures: VecDeque::new(),
                journal: None,
                workspaces: usize::MAX,
                preparing: 0,
                ranges,
                plans: VecDeque::new(),
                publication: VecDeque::new(),
                idle: 0,
                readers: 0,
                closing: false,
            }),
            wake: Condvar::new(),
            capacity,
            readers,
        })
    }

    pub fn source(&self, capture: Arc<dyn Fn(bool) + Send + Sync>) {
        self.inventory(Arc::new(move |longest| {
            capture(longest);
            None
        }));
    }

    pub fn inventory(&self, capture: Inventory) {
        let mut p = self.pending.lock().unwrap();
        if p.ranges != 0 {
            p.source = Some(capture);
            self.wake.notify_all();
        }
    }

    /// One previously dedicated journal stack joins the pool. It is not
    /// another capture/codec memory reservation.
    pub fn share_writer(&self, workspaces: usize) {
        self.pending.lock().unwrap().workspaces = workspaces;
    }

    pub fn persist(&self, task: Publication) -> Result<()> {
        let mut p = self.pending.lock().unwrap();
        if p.closing || p.journal.is_some() {
            return Err(StateError::Storage("plan writer unavailable".into()));
        }
        p.journal = Some(task);
        self.wake.notify_one();
        Ok(())
    }

    pub fn submit(&self, plan: T) -> Result<()> {
        let mut p = self.pending.lock().unwrap();
        if p.closing || p.plans.len() >= self.capacity {
            return Err(StateError::Storage("pack queue unavailable".into()));
        }
        p.plans.push_back(plan);
        self.wake.notify_one();
        Ok(())
    }

    pub fn changed(&self) {
        let _guard = self.pending.lock().unwrap();
        self.wake.notify_all();
    }

    /// Only lend workspaces that cannot be claimed by another source range.
    /// Unlike queue depth, this count can only decrease during a transfer.
    pub fn remaining_readers(&self) -> usize {
        let p = self.pending.lock().unwrap();
        (p.ranges + p.readers).min(self.readers)
    }

    pub fn close(&self) {
        self.pending.lock().unwrap().closing = true;
        self.wake.notify_all();
    }

    fn claim(
        &self,
        admission: &UploadAdmission,
        previous: Option<Option<Publication>>,
        previous_plan: bool,
        stop: &AtomicBool,
    ) -> Option<Claim<T>> {
        let mut p = self.pending.lock().unwrap();
        if let Some(resume) = previous {
            p.preparing -= 1;
            if let Some(resume) = resume {
                p.captures.push_back(resume);
            } else {
                p.readers -= 1;
            }
            self.wake.notify_one();
        }
        if previous_plan {
            p.preparing -= 1;
            self.wake.notify_one();
        }
        loop {
            if p.closing {
                return None;
            }
            if stop.load(Ordering::Acquire) {
                // Release senders for abandoned plans and ranges, even when
                // the consumer is currently awaiting a codec or capture EOF.
                p.closing = true;
                let abandoned = (
                    p.source.take(),
                    p.journal.take(),
                    std::mem::take(&mut p.captures),
                    std::mem::take(&mut p.plans),
                    std::mem::take(&mut p.publication),
                );
                drop(p);
                self.wake.notify_all();
                drop(abandoned);
                return None;
            }
            if let Some(task) = p.publication.pop_front() {
                return Some(Claim::Publish(task));
            }
            if let Some(task) = p.journal.take() {
                return Some(Claim::Publish(task));
            }
            if p.preparing < p.workspaces {
                // A plan has already won a codec and byte reservation. Never
                // revoke a queued reservation when the next clock tick shrinks it.
                if let Some(plan) = p.plans.pop_front() {
                    p.preparing += 1;
                    return Some(Claim::Plan(plan));
                }
                let grants = admission.current();
                let limit = self.readers.min((grants[0] + grants[1]).max(1));
                let running = p.readers - p.captures.len();
                if running < limit && (p.ranges == 0 || p.readers >= limit || running < grants[0]) {
                    if let Some(task) = p.captures.pop_front() {
                        p.preparing += 1;
                        return Some(Claim::Capture(task));
                    }
                }
                if p.ranges != 0 && p.readers < limit && p.source.is_some() {
                    let capture = p.source.as_ref().expect("capture source");
                    let task = Claim::Range(capture.clone(), p.readers == 0 && limit > 1);
                    p.readers += 1;
                    p.preparing += 1;
                    p.ranges -= 1;
                    if p.ranges == 0 {
                        // Only live claims retain senders. The final claim closes
                        // capture even though these workers can keep sealing.
                        p.source.take();
                    }
                    return Some(task);
                }
            }
            if self.capacity == 0 && p.ranges == 0 && p.captures.is_empty() {
                return None;
            }
            p.idle += 1;
            p = self.wake.wait(p).unwrap();
            p.idle -= 1;
        }
    }

    pub fn run(
        &self,
        admission: &UploadAdmission,
        stop: &AtomicBool,
        mut seal: impl FnMut(T) -> bool,
    ) {
        let mut previous = None;
        let mut previous_plan = false;
        while let Some(claim) = self.claim(admission, previous.take(), previous_plan, stop) {
            previous_plan = matches!(claim, Claim::Plan(..));
            match claim {
                Claim::Publish(task) => task(),
                Claim::Range(inventory, longest) => previous = Some(inventory(longest)),
                Claim::Capture(task) => {
                    task();
                    previous = Some(None);
                }
                Claim::Plan(plan) => {
                    if !seal(plan) {
                        let mut p = self.pending.lock().unwrap();
                        p.preparing -= 1;
                        self.wake.notify_one();
                        return;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::transfer_clock::{UploadClock, INTERVAL};
    use std::sync::mpsc;
    use std::time::{Duration, Instant};

    #[test]
    fn one_thread_can_claim_all_four_stages_and_the_ordered_writer() {
        let queue = WorkQueue::<Publication>::new(1, 1, 1);
        queue.share_writer(1);
        let (send, receive) = mpsc::channel();
        let record = move |stage| {
            send.send((stage, std::thread::current().id())).unwrap();
        };
        let source = record.clone();
        queue.inventory(Arc::new(move |_| {
            source("inventory");
            let capture = source.clone();
            Some(Box::new(move || capture("capture")))
        }));
        let worker = queue.clone();
        let thread = std::thread::spawn(move || {
            worker.run(
                &UploadAdmission::default(),
                &AtomicBool::new(false),
                |seal| {
                    seal();
                    true
                },
            );
        });
        let _close = Close(&queue);
        let expect = |stage| {
            assert_eq!(
                receive.recv_timeout(Duration::from_secs(5)).unwrap(),
                (stage, thread.thread().id())
            )
        };
        expect("inventory");
        expect("capture");
        let journal = record.clone();
        queue.persist(Box::new(move || journal("persist"))).unwrap();
        expect("persist");
        let codec = record.clone();
        queue.submit(Box::new(move || codec("codec"))).unwrap();
        expect("codec");
        assert!(queue
            .try_publish(Box::new(move || record("publish")))
            .is_ok());
        expect("publish");
        queue.close();
        thread.join().unwrap();
        assert!(queue.submit(Box::new(|| panic!("closed queue"))).is_err());
    }

    #[test]
    fn publication_borrows_only_idle_lanes() {
        let queue = WorkQueue::<()>::new(0, 0, 1);
        let (send, receive) = mpsc::channel();
        let offer = || {
            let send = send.clone();
            queue.try_publish(Box::new(move || {
                send.send(std::thread::current().id()).unwrap()
            }))
        };
        offer().err().expect("no workers yet")();
        assert_eq!(receive.recv().unwrap(), std::thread::current().id());
        let worker = queue.clone();
        let thread = std::thread::spawn(move || {
            worker.run(&UploadAdmission::default(), &AtomicBool::new(false), |_| {
                true
            })
        });
        let _close = Close(&queue);
        let start = Instant::now();
        while offer().is_err() {
            assert!(start.elapsed() < Duration::from_secs(5));
            std::thread::yield_now();
        }
        assert_eq!(
            receive.recv_timeout(Duration::from_secs(5)).unwrap(),
            thread.thread().id()
        );
        queue.close();
        thread.join().unwrap();
    }

    #[test]
    fn capture_threads_switch_to_sealing_before_provider_drain() {
        let admission = UploadAdmission::default();
        let mut clock = UploadClock::new(3, 8, 4, 4).with_width(4);
        let now = Instant::now();
        let queue = WorkQueue::new(3, 3, 4);
        let (tx, rx) = mpsc::channel();
        let (go, gates) = (0..3)
            .map(|_| mpsc::channel::<()>())
            .unzip::<_, _, Vec<_>, Vec<_>>();
        let gates = Mutex::new(gates);
        let started = tx.clone();
        queue.source(Arc::new(move |_| {
            let gate = gates.lock().unwrap().pop().unwrap();
            started.send(std::thread::current().id()).unwrap();
            gate.recv_timeout(Duration::from_secs(5)).unwrap();
        }));
        let stop = AtomicBool::new(false);
        let receive = || rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(
            clock.sample_work(&admission, now, false, false, 0, 0, 0, 0),
            [3, 8, 1, 4]
        );
        std::thread::scope(|scope| {
            let _close = Close(&queue);
            for _ in 0..4 {
                scope.spawn(|| {
                    queue.run(&admission, &stop, |gate: mpsc::Receiver<()>| {
                        tx.send(std::thread::current().id()).unwrap();
                        gate.recv_timeout(Duration::from_secs(5)).unwrap();
                        true
                    })
                });
            }
            let readers = [receive(), receive(), receive()];
            let mut release = Vec::new();
            let mut submit = || {
                let (done, wait) = mpsc::channel();
                queue.submit(wait).unwrap();
                release.push(done);
            };
            submit();
            assert!(!readers.contains(&receive()));
            // Demand changes while every lane is occupied. No live claim is
            // revoked. The next two reader completions become codec workers.
            assert_eq!(
                clock.sample_work(&admission, now + INTERVAL, false, true, 1, 1, 0, 2),
                [1, 8, 3, 2]
            );
            submit();
            submit();
            for gate in &go[..2] {
                gate.send(()).unwrap();
                assert!(readers.contains(&receive()));
            }
            go[2].send(()).unwrap();
            assert_eq!(
                clock.sample_work(&admission, now + INTERVAL, true, false, 3, 1, 2, 1),
                [0, 8, 4, 4]
            );
            submit();
            assert!(readers.contains(&receive()));
            for gate in release {
                gate.send(()).unwrap();
            }
        });
    }

    struct Close<'a, T>(&'a WorkQueue<T>);
    impl<T> Drop for Close<'_, T> {
        fn drop(&mut self) {
            self.0.close();
        }
    }
}
