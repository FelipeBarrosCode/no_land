// SPDX-License-Identifier: GPL-3.0-only
//! Isolated scheduler comparison: four dedicated lanes versus three shared
//! preparation workspaces and one journal stack. Both arms use four threads.
//! Service times are sleeps, not CPU work. Occupancy measures time in claims.
//! Every 40 items, the slow stage moves from inventory to capture to codec
//! to publication. Check each item's stage order and exactly-once completion.
use noland_state_core::transfer_clock::{
    PublicationExecutor, UploadAdmission, UploadClock, WorkQueue,
};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed},
        mpsc, Arc,
    },
    thread,
    time::{Duration, Instant},
};
type Job = Box<dyn FnOnce() + Send>;
const N: usize = 160;
fn run(shared: bool) {
    let pool = WorkQueue::<Job>::new(N, 3, N);
    pool.share_writer(3);
    let admit = Arc::new(UploadAdmission::default());
    let mut clock = UploadClock::new(3, N, 3, 4).with_width(3);
    let (tx, rx) = mpsc::channel();
    let job = move |i: usize, r: usize| -> Job {
        let tx = tx.clone();
        Box::new(move || {
            let start = Instant::now();
            thread::sleep(Duration::from_micros(if i / 40 == r { 6000 } else { 500 }));
            tx.send((i, r, thread::current().id(), start.elapsed()))
                .unwrap()
        })
    };
    let mut lanes = vec![];
    let mut workers = vec![];
    for _ in 0..4 {
        let (send, recv) = mpsc::channel::<Job>();
        lanes.push(send);
        let (pool, admit) = (pool.clone(), admit.clone());
        workers.push(thread::spawn(move || {
            if shared {
                pool.run(&admit, &AtomicBool::new(false), |f| {
                    f();
                    true
                })
            } else {
                for f in recv {
                    f()
                }
            }
        }));
    }
    let start = Instant::now();
    let mut done = [0usize; 4];
    let mut mask = [0usize; N];
    let mut last = HashMap::new();
    let mut changes = 0;
    let mut busy = Duration::ZERO;
    let mut backlog = std::collections::VecDeque::new();
    let mut sealing = 0;
    if shared {
        let inventory = job.clone();
        let index = AtomicUsize::new(0);
        let a = admit.clone();
        clock.sample_work(&admit, start, false, false, 0, 0, 0, 0);
        pool.inventory(Arc::new(move |_| {
            let _permit = a.inventory();
            let i = index.fetch_add(1, Relaxed);
            inventory(i, 0)();
            let a = a.clone();
            let f = inventory(i, 1);
            Some(Box::new(move || {
                let _permit = a.enter();
                f()
            }))
        }));
    } else {
        for i in 0..N {
            lanes[0].send(job(i, 0)).unwrap();
        }
    }
    while done[3] < N {
        let (i, r, id, t) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(mask[i], (1 << r) - 1);
        mask[i] |= 1 << r;
        busy += t;
        done[r] += 1;
        if last.insert(id, r).is_some_and(|x| x != r) {
            changes += 1;
        }
        if !shared {
            if r < 3 {
                lanes[r + 1].send(job(i, r + 1)).unwrap();
            }
            continue;
        }
        if r == 1 {
            backlog.push_back(i);
        }
        if r == 2 {
            sealing -= 1;
            assert!(pool.try_publish(job(i, 3)).is_ok());
        }
        let before = admit.current();
        clock.remaining_readers(pool.remaining_readers());
        let grants = clock.sample_work(
            &admit,
            Instant::now(),
            done[1] == N,
            !backlog.is_empty(),
            sealing,
            0,
            0,
            backlog.len(),
        );
        if before != admit.current() {
            pool.changed();
        }
        while sealing < grants[2] {
            let Some(i) = backlog.pop_front() else { break };
            pool.submit(job(i, 2)).unwrap();
            sealing += 1;
        }
    }
    let elapsed = start.elapsed();
    assert_eq!(done, [N; 4]);
    assert_eq!(last.len(), 4);
    println!(
        "shared={shared} elapsed={elapsed:?} occupied={:.1}% switches={changes}",
        busy.as_secs_f64() * 25. / elapsed.as_secs_f64()
    );
    drop(lanes);
    pool.close();
    for t in workers {
        t.join().unwrap();
    }
}
fn main() {
    for shared in [false, true, true, false, false, true] {
        run(shared)
    }
}
