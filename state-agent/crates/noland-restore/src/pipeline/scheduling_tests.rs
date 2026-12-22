use super::*;
use crate::tests::{block_on, test_dir, test_file, test_manifest, test_plan};
use noland_state_core::{
    AppIdentity, ChunkRef, FileStateTrust, ManifestFile, PersistenceClass, SemanticRole,
};
use noland_storage::{Health, LocalStorage, RemoteEntry, RemoteMeta};
use scheduler::{Mode, Scheduler, Stats};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::atomic::AtomicUsize;

fn file(name: &str, chunks: &[Vec<u8>]) -> ManifestFile {
    let mut file = test_file(
        name,
        PersistenceClass::PersistentState,
        SemanticRole::UserState,
        &chunks.concat(),
    );
    file.mode = Some(0o640);
    file.chunks = chunks
        .iter()
        .map(|chunk| ChunkRef {
            hash: noland_cas::blake3_hex(chunk),
            size: chunk.len() as u64,
        })
        .collect();
    file
}

fn synthetic(root: &Path, layout: &[Vec<usize>]) -> (RestorePlan, Vec<PackIndexEntry>) {
    let bytes = |number: usize| (number as u64).to_le_bytes().to_vec();
    let plan = test_plan(
        root,
        test_manifest(
            layout
                .iter()
                .enumerate()
                .map(|(index, chunks)| {
                    file(
                        &format!("game/{index:04}"),
                        &chunks
                            .iter()
                            .map(|&number| bytes(number))
                            .collect::<Vec<_>>(),
                    )
                })
                .collect(),
        ),
    );
    let entries = layout
        .iter()
        .flatten()
        .copied()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .map(|number| PackIndexEntry {
            chunk_hash: noland_cas::blake3_hex(&bytes(number)),
            pack_id: format!("pack-{number:04}"),
            offset: 0,
            ciphertext_len: 24,
            plaintext_len: 8,
            compression: Default::default(),
            nonce: vec![0; 24],
        })
        .collect();
    (plan, entries)
}

fn jobs(plan: &RestorePlan, index: &[PackIndexEntry], eligible: &[usize]) -> Vec<PackJob> {
    pack_jobs(plan, &plan.priority_plan(), index, None, |index| {
        eligible.binary_search(&index).is_ok()
    })
    .unwrap()
}

fn number(job: PackJob) -> usize {
    job.id.strip_prefix("pack-").unwrap().parse().unwrap()
}

fn drain(scheduler: &mut Scheduler) -> Vec<usize> {
    std::iter::from_fn(|| scheduler.next().map(number)).collect()
}

fn snapshot(stats: &Stats) -> PipelineIoMetrics {
    let mut io = PipelineIoMetrics::default();
    stats.snapshot(&mut io);
    io
}

#[test]
fn busy_file_yields_to_independent_placement_and_drains_before_finalize() {
    let root = test_dir("assembly-lookahead");
    let (plan, index) = synthetic(&root, &[vec![0, 1, 2], vec![3]]);
    let roots = LogicalRootMap::from_home(root.join("home"));
    let mut tx = RestoreTransaction::new(&plan, &roots, None);
    let mut pipe = Pipeline::with_io(&mut tx, 4, Default::default(), |_| Ok(())).unwrap();
    pipe.writes.limit = 4;
    let (send, mut rx) = tokio::sync::mpsc::channel(4);
    let mut held = VecDeque::new();
    pipe.schedule_chunk(&index[0].chunk_hash, 0u64.to_le_bytes().to_vec())
        .unwrap();
    for i in 1..=3 {
        assert!(send
            .try_send(AssemblyMessage::Chunk(
                index[i].chunk_hash.clone(),
                (i as u64).to_le_bytes().to_vec(),
                decode::Fence::fixture()
            ))
            .is_ok());
    }
    assert!(send.try_send(AssemblyMessage::Finalize).is_ok());
    let Some(AssemblyMessage::Chunk(hash, bytes, fence)) =
        pipe.next_placement(&mut held, &mut rx).unwrap()
    else {
        panic!("no independent write")
    };
    assert_eq!(hash, index[3].chunk_hash);
    assert_eq!(held.len(), 2);
    pipe.schedule_record(&hash, bytes, Some(fence)).unwrap();
    loop {
        match pipe.next_placement(&mut held, &mut rx).unwrap() {
            Some(AssemblyMessage::Chunk(hash, bytes, fence)) => {
                pipe.schedule_record(&hash, bytes, Some(fence)).unwrap()
            }
            Some(AssemblyMessage::Finalize) => break,
            _ => panic!("lost finalize"),
        }
    }
    assert!(held.is_empty());
    let report = pipe.finish().unwrap();
    tx.commit().unwrap();
    assert_eq!(report.io.assembly_bypasses, 1);
    assert_eq!(report.io.readback_bytes, 0);
    assert_eq!(report.restore.published_entries, 2);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn gap_hints_prefer_only_the_missing_queued_pack() {
    let root = test_dir("gap-order");
    let (plan, index) = synthetic(&root, &[vec![0, 1, 2, 4], vec![0, 3]]);
    for (cursor, expected) in [(Some(8), 1), (Some(0), 3), (None, 3)] {
        let mut scheduler = Scheduler::new(
            jobs(&plan, &index, &[0, 1]),
            &plan,
            [0, 1].into_iter(),
            Mode::FileAware,
            scheduler::WORKING_BYTES,
            Arc::default(),
        );
        let feedback = scheduler.feedback().unwrap();
        assert_eq!(number(scheduler.next().unwrap()), 0);
        feedback.observe(1, false, false);
        feedback.observe_gap(0, false, false, Some(8));
        feedback.observe_gap(0, false, false, cursor);
        assert_eq!(number(scheduler.next().unwrap()), expected);
        assert_eq!(drain(&mut scheduler).len(), 3);
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn reverse_order_checks_digest_even_after_budget_fallback() {
    for budget in [0, 4096, 65536] {
        for corrupt in [false, true] {
            let root = test_dir("gap-integrity");
            let (plan, _) = synthetic(&root, &[vec![0, 1, 2, 3, 4]]);
            let roots = LogicalRootMap::from_home(root.join("home"));
            let mut tx = RestoreTransaction::new(&plan, &roots, None);
            let mut pipeline = Pipeline::with_io(
                &mut tx,
                2,
                PipelineIoMetrics {
                    reorder_budget_bytes: budget,
                    ..Default::default()
                },
                |_| Ok(()),
            )
            .unwrap();
            for i in (0u64..5).rev() {
                let bytes = i.to_le_bytes();
                let hash = noland_cas::blake3_hex(&bytes);
                pipeline
                    .consume(&hash, if corrupt && i == 4 { &[9; 8] } else { &bytes })
                    .unwrap();
            }
            let result = pipeline.finish();
            if corrupt {
                assert!(matches!(result, Err(StateError::Integrity(_))));
            } else {
                let io = result.unwrap().io;
                assert!(io.reorder_peak_bytes <= budget);
                if budget == 65536 {
                    assert_eq!((io.reorder_recovered_bytes, io.readback_bytes), (32, 0));
                    assert_eq!(io.inline_verified_bytes, 40);
                } else {
                    assert!(io.readback_bytes > 0);
                    assert_eq!(io.reorder_budget_exhaustions, 1);
                }
                tx.commit().unwrap();
            }
            fs::remove_dir_all(root).unwrap();
        }
    }
}

#[test]
fn split_leaf_restore_verifies_inline_or_reads_back_the_whole_file() {
    let chunks = vec![vec![1; 700_001], vec![2; 11], vec![3; 512_003]];
    let size = chunks.iter().map(Vec::len).sum::<usize>() as u64;
    for budget in [512, 65_536] {
        let root = test_dir("split-leaf");
        let plan = test_plan(&root, test_manifest(vec![file("game/blob", &chunks)]));
        let roots = LogicalRootMap::from_home(root.join("home"));
        let mut tx = RestoreTransaction::new(&plan, &roots, None);
        let mut pipeline = Pipeline::with_io(
            &mut tx,
            2,
            PipelineIoMetrics {
                reorder_budget_bytes: budget,
                ..Default::default()
            },
            |_| Ok(()),
        )
        .unwrap();
        for i in [0, 2, 1] {
            pipeline
                .consume(&noland_cas::blake3_hex(&chunks[i]), &chunks[i])
                .unwrap();
        }
        let io = pipeline.finish().unwrap().io;
        assert!(io.tree_hash.peak_bytes <= budget);
        if budget == 512 {
            assert_eq!(io.tree_hash.fallbacks, 1);
            assert_eq!(io.readback_bytes, size);
        } else {
            assert_eq!(io.tree_hash.disordered_verified_bytes, size);
            assert_eq!(io.readback_bytes, 0);
        }
        tx.commit().unwrap();
        assert_eq!(
            fs::read(root.join("home/.local/share/game/blob")).unwrap(),
            chunks.concat()
        );
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
#[ignore = "isolated 32 MiB reorder benchmark"]
fn benchmark_disordered_windows() {
    let chunks: Vec<_> = (0..32u8).map(|n| vec![n; 1024 * 1024]).collect();
    for budget in [0, 32 * 1024 * 1024] {
        let root = test_dir("reorder-bench");
        let plan = test_plan(&root, test_manifest(vec![file("game/blob", &chunks)]));
        let roots = LogicalRootMap::from_home(root.join("home"));
        let mut tx = RestoreTransaction::new(&plan, &roots, None);
        let mut pipeline = Pipeline::with_io(
            &mut tx,
            2,
            PipelineIoMetrics {
                reorder_budget_bytes: budget,
                ..Default::default()
            },
            |_| Ok(()),
        )
        .unwrap();
        pipeline.writes.limit = 2;
        let start = Instant::now();
        for window in plan.manifest.files[0].chunks.chunks(8) {
            for chunk in window.iter().rev() {
                let index = plan.manifest.files[0]
                    .chunks
                    .iter()
                    .position(|c| c.hash == chunk.hash)
                    .unwrap();
                pipeline
                    .schedule_chunk(&chunk.hash, chunks[index].clone())
                    .unwrap();
            }
        }
        let io = pipeline.finish().unwrap().io;
        tx.commit().unwrap();
        println!(
            "budget={budget} elapsed={:?} peak={} readback={} recovered={}",
            start.elapsed(),
            io.reorder_peak_bytes,
            io.readback_bytes,
            io.reorder_recovered_bytes
        );
        assert_eq!(io.readback_bytes == 0, budget != 0);
        assert_eq!(
            fs::read(root.join("home/.local/share/game/blob")).unwrap(),
            chunks.concat()
        );
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn dynamic_closes_shared_partial_before_opening_more_work_with_deterministic_ties() {
    for _ in 0..8 {
        let root = test_dir("scheduling-order");
        let (plan, index) = synthetic(&root, &[vec![0, 1, 0, 2], vec![0, 3], vec![4]]);
        for (mode, expected) in [
            (Mode::Baseline, vec![0, 1, 2, 3, 4]),
            (Mode::FileAware, vec![0, 3, 1, 2, 4]),
        ] {
            let stats = Arc::new(Stats::default());
            let mut scheduler = Scheduler::new(
                jobs(&plan, &index, &[0, 1, 2]),
                &plan,
                [0, 1, 2].into_iter(),
                mode,
                scheduler::WORKING_BYTES,
                Arc::clone(&stats),
            );
            assert_eq!(drain(&mut scheduler), expected);
            let io = snapshot(&stats);
            assert_eq!(io.scheduling_decisions, 5);
            if mode == Mode::FileAware {
                assert_eq!(
                    io.scheduling_files, 2,
                    "single-pack files need no graph node"
                );
                assert_eq!(
                    io.scheduling_edges, 5,
                    "repeated hashes/packs have one incidence"
                );
                assert_eq!(io.scheduling_incidence_visits, 5);
                assert_eq!(io.scheduling_reordered_decisions, 1);
                assert!(io.scheduling_build_peak_bytes <= scheduler::WORKING_BYTES);
                assert!(io.scheduling_score_updates <= 2 * io.scheduling_edges);
            }
        }
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
fn distinct_hashes_in_the_same_pack_share_one_file_incidence() {
    let root = test_dir("scheduling-multiple-records");
    let (plan, mut index) = synthetic(&root, &[vec![0, 1, 2], vec![1, 3], vec![0, 1]]);
    index[1].pack_id = index[0].pack_id.clone();
    index[1].offset = 64;
    let jobs = jobs(&plan, &index, &[0, 1, 2]);
    assert_eq!(jobs.len(), 3);
    assert_eq!(jobs[0].entries.len(), 2);
    assert_eq!(jobs[0].selected_chunk_references, 5);
    let stats = Arc::new(Stats::default());
    let mut scheduled = Scheduler::new(
        jobs,
        &plan,
        [0, 1, 2].into_iter(),
        Mode::FileAware,
        scheduler::WORKING_BYTES,
        Arc::clone(&stats),
    );
    assert_eq!(drain(&mut scheduled), vec![0, 2, 3]);
    let io = snapshot(&stats);
    assert_eq!(io.scheduling_files, 2);
    assert_eq!(io.scheduling_edges, 4);
    assert_eq!(io.scheduling_incidence_visits, 4);
    fs::remove_dir_all(root).unwrap();
}

#[test]
#[ignore = "opt-in 186k-file/360-pack metadata-only scheduling workload"]
fn large_sparse_scheduling_workload() {
    // A typical mostly single-pack inventory fits. A pathological all-split
    // inventory must fall back rather than growing the graph beyond budget.
    for split in [12_000, 186_664] {
        sparse_workload(split);
    }
}

fn sparse_workload(split: usize) {
    let root = test_dir("scheduling-large-sparse");
    let count = 186_664;
    let layout = (0..count)
        .map(|index| {
            if index < split {
                vec![index % 360, (index + 1) % 360]
            } else {
                vec![index % 360]
            }
        })
        .collect::<Vec<_>>();
    let (plan, index) = synthetic(&root, &layout);
    let eligible = scheduler::Eligibility::new(count, 0..count);
    let jobs = pack_jobs(&plan, &plan.priority_plan(), &index, None, |index| {
        eligible.contains(index)
    })
    .unwrap();
    let stats = Arc::new(Stats::default());
    stats.preflight(&eligible);
    let mut scheduled = Scheduler::new(
        jobs,
        &plan,
        eligible.iter(),
        Mode::Coordinated,
        scheduler::GRAPH_BYTES,
        Arc::clone(&stats),
    );
    assert_eq!(scheduled.feedback().is_some(), split < count);
    assert_eq!(
        drain(&mut scheduled)
            .into_iter()
            .collect::<BTreeSet<_>>()
            .len(),
        360
    );
    let io = snapshot(&stats);
    let tracked = if split < count { split as u64 } else { 0 };
    assert_eq!(io.scheduling_files, tracked);
    assert_eq!(io.scheduling_edges, tracked * 2);
    assert_eq!(io.scheduling_incidence_visits, io.scheduling_edges);
    assert!(io.scheduling_build_peak_bytes <= scheduler::GRAPH_BYTES);
    assert!(io.scheduling_preflight_bytes < 24 * 1024);
    assert!(io.scheduling_score_updates < 360 * 16);
    println!(
        "RESTORE_SCHEDULING_SPARSE {}",
        serde_json::json!({ "files": count, "packs": 360, "io": io })
    );
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn hints_prefer_live_inline_hashers_but_never_change_priority_or_replay_graph_edges() {
    let root = test_dir("scheduling-hints");
    let (plan, index) = synthetic(&root, &[vec![0, 1, 2], vec![0, 3]]);
    let stats = Arc::new(Stats::default());
    let mut scheduler = Scheduler::new(
        jobs(&plan, &index, &[0, 1]),
        &plan,
        [0, 1].into_iter(),
        Mode::FileAware,
        scheduler::WORKING_BYTES,
        Arc::clone(&stats),
    );
    let feedback = scheduler.feedback().unwrap();
    assert_eq!(number(scheduler.next().unwrap()), 0);
    for _ in 0..1024 {
        feedback.observe(0, false, false);
    }
    // File 0 is actually hashing; file 1 has only predicted progress. Protect
    // the live hasher's next pack before the merely predicted closing pack.
    assert_eq!(number(scheduler.next().unwrap()), 1);
    feedback.observe(0, true, false); // eviction/out-of-order is irreversible
    feedback.observe(0, false, false); // retry cannot restore inline state
    feedback.observe(1, false, false);
    assert_eq!(drain(&mut scheduler), vec![3, 2]);
    let io = snapshot(&stats);
    assert_eq!(io.scheduling_incidence_visits, 5);
    assert!(io.scheduling_coalesced_hints >= 1023);
    assert_eq!(io.scheduling_dropped_hints, 0);
    assert!(io.scheduling_hints <= 4);

    let mut prioritized = jobs(&plan, &index, &[0, 1]);
    for job in &mut prioritized {
        if job.id == "pack-0003" {
            job.priority = RestorePriority::Background;
        }
    }
    let mut scheduler = Scheduler::new(
        prioritized,
        &plan,
        [0, 1].into_iter(),
        Mode::FileAware,
        scheduler::WORKING_BYTES,
        Arc::default(),
    );
    assert_eq!(number(scheduler.next().unwrap()), 0);
    scheduler.feedback().unwrap().observe(1, false, false);
    assert_eq!(drain(&mut scheduler), vec![1, 2, 3]);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn fair_dispatch_bounds_bypass_without_a_priority_completion_barrier() {
    let root = test_dir("scheduling-fairness");
    let mut layout = vec![vec![0, 1, 2]];
    layout.extend((3..35).map(|tail| vec![0, tail]));
    let (plan, index) = synthetic(&root, &layout);
    let eligible = (0..layout.len()).collect::<Vec<_>>();
    let stats = Arc::new(Stats::default());
    let mut scheduled = Scheduler::new(
        jobs(&plan, &index, &eligible),
        &plan,
        eligible.iter().copied(),
        Mode::Coordinated,
        scheduler::WORKING_BYTES,
        Arc::clone(&stats),
    );
    let order = drain(&mut scheduled);
    assert_eq!(order[0], 0);
    assert_eq!(order[7], 1, "oldest non-closing pack must not starve");
    assert!(order.iter().position(|&pack| pack == 2).unwrap() <= 15);
    assert_eq!(order.iter().copied().collect::<BTreeSet<_>>().len(), 35);
    let io = snapshot(&stats);
    assert_eq!(io.scheduling_fairness_decisions, 4);
    assert_eq!(io.scheduling_incidence_visits, io.scheduling_edges);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn bounded_graph_and_overflowing_coalesced_hints_fall_back_without_losing_jobs() {
    let root = test_dir("scheduling-bounds");
    let layout = (0..2048)
        .map(|number| vec![0, number + 1])
        .collect::<Vec<_>>();
    let (plan, index) = synthetic(&root, &layout);
    let eligible = (0..layout.len()).collect::<Vec<_>>();
    let baseline = jobs(&plan, &index, &eligible)
        .into_iter()
        .map(number)
        .collect::<Vec<_>>();
    for budget in [0, 64 * 1024, 2 * 1024 * 1024] {
        let stats = Arc::new(Stats::default());
        let mut scheduler = Scheduler::new(
            jobs(&plan, &index, &eligible),
            &plan,
            eligible.iter().copied(),
            Mode::Coordinated,
            budget,
            Arc::clone(&stats),
        );
        assert!(scheduler.feedback().is_none());
        assert_eq!(drain(&mut scheduler), baseline);
        let io = snapshot(&stats);
        assert_eq!(io.pack_scheduling, "baseline_metadata_budget");
        assert!(io.scheduling_build_peak_bytes <= budget);
    }
    let stats = Arc::new(Stats::default());
    let mut scheduler = Scheduler::new(
        jobs(&plan, &index, &eligible),
        &plan,
        eligible.iter().copied(),
        Mode::Coordinated,
        scheduler::WORKING_BYTES,
        Arc::clone(&stats),
    );
    assert_eq!(number(scheduler.next().unwrap()), 0);
    let feedback = scheduler.feedback().unwrap();
    for index in 0..layout.len() {
        feedback.observe(index, false, false);
        feedback.observe(index, false, false);
    }
    let first = scheduler.next().unwrap();
    let after_one = snapshot(&stats);
    assert_eq!(
        after_one.scheduling_hints, 512,
        "one decision has bounded hint work"
    );
    assert_eq!(after_one.scheduling_dropped_hints, 1536);
    assert!(after_one.scheduling_coalesced_hints >= layout.len() as u64);
    let mut order = vec![0, number(first)];
    order.extend(drain(&mut scheduler));
    order.sort_unstable();
    assert_eq!(order, (0..=2048).collect::<Vec<_>>());
    let io = snapshot(&stats);
    assert_eq!(io.scheduling_incidence_visits, 4096);
    assert!(io.scheduling_build_peak_bytes <= scheduler::WORKING_BYTES);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn bitmap_and_fallback_select_one_record_for_repeated_chunk() {
    let root = test_dir("bitmap-fallback");
    let (plan, index) = synthetic(&root, &[vec![0, 0], vec![1], vec![0]]);
    let precise = jobs(&plan, &index, &[0, 2]);
    let needed = BTreeSet::from([plan.manifest.files[0].chunks[0].hash.clone()]);
    let fallback = pack_jobs(&plan, &plan.priority_plan(), &index, Some(&needed), |_| {
        true
    })
    .unwrap();
    for selected in [precise, fallback] {
        assert_eq!(selected.len(), 1);
        assert_eq!(selected[0].selected_chunk_references, 3);
        assert_eq!(selected[0].entries.len(), 1);
        assert!(needed.contains(&selected[0].entries[0].chunk_hash));
    }
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn reused_preflight_files_do_not_supply_priority_or_pressure_even_with_shared_hashes() {
    let root = test_dir("scheduling-reused");
    let (mut plan, index) = synthetic(&root, &[vec![0, 1], vec![0, 2]]);
    plan.manifest.files[0].semantic_role = SemanticRole::AppContent;
    let jobs = jobs(&plan, &index, &[1]);
    assert_eq!(jobs.len(), 2);
    assert!(jobs
        .iter()
        .all(|job| job.priority == RestorePriority::Critical));
    assert!(jobs.iter().all(|job| job.first_use.0 == 1));
    assert!(jobs.iter().all(|job| job.selected_chunk_references == 1));
    let stats = Arc::new(Stats::default());
    let mut scheduler = Scheduler::new(
        jobs,
        &plan,
        [1].into_iter(),
        Mode::FileAware,
        scheduler::WORKING_BYTES,
        Arc::clone(&stats),
    );
    scheduler.feedback().unwrap().observe(0, false, false);
    assert_eq!(drain(&mut scheduler), vec![0, 2]);
    assert_eq!(snapshot(&stats).scheduling_files, 1);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn preflight_bitmap_is_compact_precise_and_has_a_hard_allocation_ceiling() {
    let eligible = scheduler::Eligibility::new(186_664, [0, 63, 64, 186_663].into_iter());
    assert!(eligible.precise());
    assert_eq!(
        eligible.iter().collect::<Vec<_>>(),
        vec![0, 63, 64, 186_663]
    );
    assert!(eligible.contains(63));
    assert!(!eligible.contains(65));
    assert!(!eligible.contains(186_664));
    assert!(eligible.bytes() < 24 * 1024);
    let empty = scheduler::Eligibility::new(0, std::iter::empty());
    assert_eq!(empty.bytes(), 0);
    assert_eq!(empty.iter().count(), 0);
    let oversized = scheduler::Eligibility::new(usize::MAX, std::iter::empty());
    assert!(!oversized.precise());
    assert_eq!(oversized.bytes(), 0);
    assert_eq!(oversized.iter().count(), 0);
    assert!(
        oversized.contains(123),
        "overflow retains baseline needed-hash filtering"
    );
}

#[tokio::test]
async fn immediate_download_refills_do_not_bypass_an_admitted_failure() {
    let polled = Mutex::new(Vec::new());
    let error = run_weighted((0..32).map(|id| (id, 1)).collect(), 3, 3, |id| {
        let polled = &polled;
        async move {
            polled.lock().unwrap().push(id);
            if id == 1 {
                return Err(StateError::Storage("peer failed".into()));
            }
            Ok(())
        }
    })
    .await
    .unwrap_err();
    assert!(error.to_string().contains("peer failed"));
    assert_eq!(*polled.lock().unwrap(), [0, 1]);
}

#[test]
fn scored_downloads_refill_immediately_behind_a_slow_pack_and_keep_byte_bounds() {
    let root = test_dir("scheduling-slow-pack");
    let (plan, index) = synthetic(&root, &[vec![0, 1, 2], vec![0, 3]]);
    let mut scheduler = Scheduler::new(
        jobs(&plan, &index, &[0, 1]),
        &plan,
        [0, 1].into_iter(),
        Mode::FileAware,
        scheduler::WORKING_BYTES,
        Arc::default(),
    );
    let started = AtomicUsize::new(0);
    let active = AtomicUsize::new(0);
    let peak = AtomicUsize::new(0);
    let order = Mutex::new(Vec::new());
    block_on(run_admitted(
        8,
        4,
        2,
        |available| {
            (available >= 2)
                .then(|| scheduler.next())
                .flatten()
                .map(|job| (job, 2))
        },
        |job| {
            let (started, active, peak, order) = (&started, &active, &peak, &order);
            async move {
                let id = number(job);
                order.lock().unwrap().push(id);
                started.fetch_add(1, Ordering::Relaxed);
                let count = active.fetch_add(1, Ordering::Relaxed) + 1;
                peak.fetch_max(count, Ordering::Relaxed);
                let mut polls = 0;
                poll_fn(|cx| {
                    polls += 1;
                    assert!(polls < 100, "scheduler waited for the slowest active pack");
                    if id != 0 || started.load(Ordering::Relaxed) == 4 {
                        Poll::Ready(())
                    } else {
                        cx.waker().wake_by_ref();
                        Poll::Pending
                    }
                })
                .await;
                active.fetch_sub(1, Ordering::Relaxed);
                Ok(())
            }
        },
    ))
    .unwrap();
    assert_eq!(*order.lock().unwrap(), vec![0, 3, 1, 2]);
    assert_eq!(
        peak.load(Ordering::Relaxed),
        2,
        "byte admission remains independent of slots"
    );
    assert_eq!(active.load(Ordering::Relaxed), 0);
    fs::remove_dir_all(root).unwrap();
}

#[tokio::test]
async fn invalid_and_oversized_admission_starts_nothing_and_errors_drop_active_futures() {
    let started = AtomicUsize::new(0);
    for (limit, budget, weight) in [(0, 4, 2), (2, 0, 0), (2, 4, 5), (2, 4, u64::MAX)] {
        assert!(run_admitted(
            limit,
            budget,
            weight,
            |_| Some(((), weight)),
            |_| async {
                started.fetch_add(1, Ordering::Relaxed);
                Ok(())
            },
        )
        .await
        .is_err());
    }
    // A large non-leading job is rejected before even the small head starts.
    assert!(run_weighted(vec![((), 1), ((), 5)], 2, 4, |_| async {
        started.fetch_add(1, Ordering::Relaxed);
        Ok(())
    })
    .await
    .is_err());
    assert_eq!(started.load(Ordering::Relaxed), 0);
    assert!(run_admitted(
        2,
        4,
        2,
        |_| Some(((), 5)),
        |_| async {
            started.fetch_add(1, Ordering::Relaxed);
            Ok(())
        },
    )
    .await
    .is_err());
    assert_eq!(started.load(Ordering::Relaxed), 0);

    struct Owned(Arc<AtomicUsize>);
    impl Drop for Owned {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::Relaxed);
        }
    }
    let owned = Arc::new(AtomicUsize::new(0));
    let mut jobs = vec![0, 1].into_iter();
    let result = run_admitted(
        2,
        4,
        2,
        |_| jobs.next().map(|job| (job, 2)),
        |job| {
            owned.fetch_add(1, Ordering::Relaxed);
            let guard = Owned(Arc::clone(&owned));
            async move {
                let _guard = guard;
                if job == 0 {
                    std::future::pending::<()>().await;
                }
                Err(StateError::Storage("injected transfer failure".into()))
            }
        },
    )
    .await;
    assert!(result.unwrap_err().to_string().contains("injected"));
    assert_eq!(
        owned.load(Ordering::Relaxed),
        0,
        "failed admission loop retains no active future"
    );
    let mut jobs = vec![0, 1].into_iter();
    let cancelled = tokio::time::timeout(
        Duration::from_millis(1),
        run_admitted(
            2,
            4,
            2,
            |_| jobs.next().map(|job| (job, 2)),
            |_| {
                owned.fetch_add(1, Ordering::Relaxed);
                let guard = Owned(Arc::clone(&owned));
                async move {
                    let _guard = guard;
                    std::future::pending::<Result<()>>().await
                }
            },
        ),
    )
    .await;
    assert!(cancelled.is_err());
    assert_eq!(owned.load(Ordering::Relaxed), 0);
}

struct ReplayStorage {
    local: LocalStorage,
    objects: BTreeMap<String, Vec<u8>>,
    starts: Mutex<Vec<String>>,
    active: AtomicUsize,
}

struct Active<'a>(&'a AtomicUsize);
impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

#[async_trait::async_trait]
impl SharedStorageProvider for ReplayStorage {
    async fn health_check(&self) -> Result<Health> {
        self.local.health_check().await
    }
    async fn ensure_root(&self) -> Result<()> {
        self.local.ensure_root().await
    }
    async fn stat(&self, key: &RemoteKey) -> Result<Option<RemoteMeta>> {
        self.local.stat(key).await
    }
    async fn upload_immutable(&self, path: &Path, key: &RemoteKey) -> Result<RemoteMeta> {
        self.local.upload_immutable(path, key).await
    }
    async fn download(&self, key: &RemoteKey, path: &Path) -> Result<()> {
        self.local.download(key, path).await
    }
    async fn list_prefix(&self, prefix: &RemoteKey) -> Result<Vec<RemoteEntry>> {
        self.local.list_prefix(prefix).await
    }
    async fn put_small_versioned(
        &self,
        bytes: bytes::Bytes,
        key: &RemoteKey,
    ) -> Result<RemoteMeta> {
        self.local.put_small_versioned(bytes, key).await
    }
    fn supports_streaming_downloads(&self) -> bool {
        true
    }
    async fn download_stream_observed(
        &self,
        key: &RemoteKey,
        _scratch: &Path,
        consumer: &dyn DownloadStreamConsumer,
        _observer: Option<&(dyn DownloadObserver + '_)>,
    ) -> Result<()> {
        self.active.fetch_add(1, Ordering::Relaxed);
        let _active = Active(&self.active);
        self.starts.lock().unwrap().push(key.as_str().to_string());
        let bytes = &self.objects[key.as_str()];
        consumer.restart().await?;
        consumer.write(bytes).await?;
        // Replay a fully authenticated prefix after a simulated transport retry.
        consumer.restart().await?;
        consumer.write(bytes).await?;
        consumer.finish().await
    }
}

fn encrypted_fixture(
    root: &Path,
) -> (
    MasterKey,
    RestorePlan,
    Vec<PackIndexEntry>,
    ReplayStorage,
    Vec<Vec<u8>>,
) {
    let master = MasterKey::generate();
    let chunks = (0..6)
        .map(|number| format!("authenticated-chunk-{number}").into_bytes())
        .collect::<Vec<_>>();
    let layout = [vec![0, 1, 2], vec![0, 3], vec![4, 5, 4], vec![0, 3]];
    let files = layout
        .iter()
        .enumerate()
        .map(|(index, layout)| {
            file(
                &format!("game/{index}"),
                &layout
                    .iter()
                    .map(|&number| chunks[number].clone())
                    .collect::<Vec<_>>(),
            )
        })
        .collect();
    let payloads = layout
        .iter()
        .map(|layout| {
            layout
                .iter()
                .flat_map(|&number| chunks[number].clone())
                .collect()
        })
        .collect();
    let plan = test_plan(&root.join("restore"), test_manifest(files));
    let mut index = Vec::new();
    let mut objects = BTreeMap::new();
    for (number, chunk) in chunks.into_iter().enumerate() {
        let pack = noland_pack::pack_chunks(
            &root.join(format!("built-{number}")),
            &master,
            vec![(noland_cas::blake3_hex(&chunk), chunk)],
            |_| false,
        )
        .unwrap()
        .remove(0);
        objects.insert(pack_key(&pack.pack_id), fs::read(pack.path).unwrap());
        index.extend(pack.entries);
    }
    (
        master,
        plan,
        index,
        ReplayStorage {
            local: LocalStorage::new(root.join("unused-remote")),
            objects,
            starts: Mutex::new(Vec::new()),
            active: AtomicUsize::new(0),
        },
        payloads,
    )
}

fn fixture_resources() -> WorkerResources {
    WorkerResources {
        logical_cpus: 16,
        available_memory: Some(4 * 1024 * 1024 * 1024),
        io_pressure: false,
    }
}

#[tokio::test]
async fn baseline_and_dynamic_authenticated_retry_shared_repeated_and_reused_files_are_equivalent()
{
    for mode in [Mode::Baseline, Mode::FileAware, Mode::Coordinated] {
        let root = test_dir("scheduling-equivalence");
        let (master, plan, index, storage, payloads) = encrypted_fixture(&root);
        let home = root.join("home");
        let game = home.join(".local/share/game");
        fs::create_dir_all(&game).unwrap();
        fs::write(game.join("3"), &payloads[3]).unwrap();
        fs::set_permissions(game.join("3"), fs::Permissions::from_mode(0o640)).unwrap();
        let db = StateDb::open_in_memory().unwrap();
        db.upsert_app(&AppIdentity::new(
            plan.manifest.app.app_id.clone(),
            "Scheduling",
        ))
        .unwrap();
        let mut final_progress = PipelineProgress::default();
        let report = restore_pipelined_with_scheduler(
            &storage,
            &master,
            &plan,
            &index,
            &LogicalRootMap::from_home(home),
            Some(&db),
            None,
            PipelineOptions {
                max_parallel_packs: 1,
                overlap_file_syncs: true,
                ..PipelineOptions::default()
            },
            fixture_resources(),
            mode,
            |sample| {
                final_progress = sample;
                Ok(())
            },
        )
        .await
        .unwrap();
        assert_eq!(report.restore.reused_entries, 1);
        assert_eq!(report.restore.published_entries, 3);
        assert_eq!(report.packs_downloaded, 6);
        assert_eq!(report.io.transfer.packs_started, 6);
        assert_eq!(report.io.transfer.packs_decoded, 6);
        assert_eq!(report.io.transfer.packs_assembled, 6);
        assert_eq!(
            storage.starts.lock().unwrap().len(),
            6,
            "scheduling creates no extra requests"
        );
        assert_eq!(storage.active.load(Ordering::Relaxed), 0);
        assert_eq!(
            report.io.file_syncs, 3,
            "retry must not verify/sync a placement twice"
        );
        assert_eq!(
            final_progress.assembled_bytes,
            payloads[..3]
                .iter()
                .map(|bytes| bytes.len() as u64)
                .sum::<u64>()
        );
        assert_eq!(
            final_progress.verified_bytes,
            final_progress.assembled_bytes
        );
        // [4, 5, 4] can hash the retained repeated placement after 5 arrives.
        assert_eq!(report.io.readback_bytes, 0);
        assert!(report.io.reorder_recovered_bytes >= payloads[2].len() as u64 / 3);
        assert!(report.io.transfer.delivered_bytes > 0);
        assert!(report.io.transfer.last_byte_us >= report.io.transfer.first_byte_us);
        assert_eq!(
            report.io.readback_out_of_order_bytes,
            report.io.readback_bytes
        );
        assert_eq!(report.io.readback_hash_eviction_bytes, 0);
        assert_eq!(report.io.readback_missing_hash_bytes, 0);
        assert_eq!(report.io.readback_bytes, final_progress.readback_bytes);
        assert_eq!(report.io.scheduling_preflight_bytes, 8);
        assert!(report.io.estimated_working_set_bytes >= scheduler::WORKING_BYTES);
        assert_eq!(report.io.coordinated_scheduling, mode == Mode::Coordinated);
        if mode != Mode::Baseline {
            assert_eq!(report.io.pack_scheduling, "file_aware");
            assert_eq!(
                report.io.scheduling_files, 3,
                "reused file has no graph node"
            );
            assert_eq!(report.io.scheduling_edges, 7);
            assert_eq!(report.io.scheduling_incidence_visits, 7);
            assert!(
                report.io.scheduling_build_peak_bytes <= report.io.scheduling_memory_budget_bytes
            );
        } else {
            assert_eq!(report.io.pack_scheduling, "baseline_requested");
        }
        assert!(report.io.peak_active_hashers <= MAX_ACTIVE_HASHERS as u64);
        assert!(report.io.peak_assembly_handles <= MAX_ASSEMBLY_HANDLES as u64);
        assert!(report.io.peak_unpublished_files <= MAX_UNPUBLISHED_FILES as u64);
        assert!(report.io.peak_unpublished_bytes <= MAX_UNPUBLISHED_BYTES);
        assert_eq!(report.io.unfinished_files, 0);
        assert_eq!(report.io.unfinished_bytes, 0);
        let states = db
            .list_file_states(&plan.manifest.app.app_id, None)
            .unwrap();
        assert_eq!(states.len(), 4);
        assert!(states
            .iter()
            .all(|state| state.trust == FileStateTrust::Trusted));
        for (index, payload) in payloads.iter().enumerate() {
            assert_eq!(fs::read(game.join(index.to_string())).unwrap(), *payload);
        }
        assert!(!plan.staging.exists());
        assert!(!plan.pack_cache.exists());
        fs::remove_dir_all(root).unwrap();
    }
}

#[tokio::test]
async fn baseline_and_dynamic_corruption_and_cancellation_join_then_restore_originals() {
    for mode in [Mode::Baseline, Mode::FileAware, Mode::Coordinated] {
        for outcome in ["authentication", "full_hash", "cancellation"] {
            let root = test_dir("scheduling-rollback");
            let (master, mut plan, index, mut storage, payloads) = encrypted_fixture(&root);
            if outcome == "authentication" {
                *storage
                    .objects
                    .values_mut()
                    .next()
                    .unwrap()
                    .last_mut()
                    .unwrap() ^= 1;
            } else if outcome == "full_hash" {
                plan.manifest.files[2].file_hash = noland_cas::blake3_hex(b"wrong full-file hash");
            }
            let home = root.join("home");
            let game = home.join(".local/share/game");
            fs::create_dir_all(&game).unwrap();
            for number in 0..payloads.len() {
                fs::write(game.join(number.to_string()), format!("original-{number}")).unwrap();
            }
            fs::write(game.join("unrelated"), b"never touch").unwrap();
            let mut cancelled = false;
            let error = restore_pipelined_with_scheduler(
                &storage,
                &master,
                &plan,
                &index,
                &LogicalRootMap::from_home(home),
                None,
                None,
                PipelineOptions {
                    max_parallel_packs: 2,
                    overlap_file_syncs: true,
                    ..PipelineOptions::default()
                },
                fixture_resources(),
                mode,
                |sample| {
                    if outcome == "cancellation" && sample.completed_entries != 0 {
                        cancelled = true;
                        Err(StateError::Storage("cancel scheduled restore".into()))
                    } else {
                        Ok(())
                    }
                },
            )
            .await
            .unwrap_err();
            if outcome == "cancellation" {
                assert!(cancelled);
                assert!(error.to_string().contains("cancel"));
            } else if outcome == "full_hash" {
                assert!(error.to_string().contains("file hash mismatch"), "{error}");
            }
            assert_eq!(storage.active.load(Ordering::Relaxed), 0);
            for number in 0..payloads.len() {
                assert_eq!(
                    fs::read(game.join(number.to_string())).unwrap(),
                    format!("original-{number}").as_bytes()
                );
            }
            assert_eq!(fs::read(game.join("unrelated")).unwrap(), b"never touch");
            assert!(
                !plan.staging.exists(),
                "workers must join and rollback before return"
            );
            for number in 0..payloads.len() {
                assert!(
                    !destination_partial_path(&game.join(number.to_string()), plan.restore_id)
                        .unwrap()
                        .exists()
                );
            }
            fs::remove_dir_all(root).unwrap();
        }
    }
}

#[test]
fn synthetic_baseline_dynamic_equivalence_reduces_eviction_readback_and_unfinished_pressure() {
    let mut results = Vec::new();
    // Pack 1's shared chunk starts another hash-budget-sized fanout. Static
    // manifest ordering puts it before pack 3, which closes the first fanout.
    // Dynamic admission closes that live group first, without retaining data.
    let mut layout = vec![vec![0, 1, 2]];
    layout.extend((0..64).map(|_| vec![0, 3]));
    layout.extend((0..MAX_ACTIVE_HASHERS - 1).map(|_| vec![1, 4]));
    for mode in [Mode::Baseline, Mode::FileAware] {
        let root = test_dir("scheduling-pressure-equivalence");
        let (plan, index) = synthetic(&root, &layout);
        let roots = LogicalRootMap::from_home(root.join("home"));
        let mut transaction = RestoreTransaction::new(&plan, &roots, None);
        let mut pipeline = Pipeline::new(&mut transaction, 2, |_| Ok(())).unwrap();
        pipeline.overlap_file_syncs = true;
        let eligible = pipeline.pending.keys().copied().collect::<Vec<_>>();
        let stats = Arc::new(Stats::default());
        let mut scheduled = Scheduler::new(
            jobs(&plan, &index, &eligible),
            &plan,
            eligible.iter().copied(),
            mode,
            scheduler::WORKING_BYTES,
            Arc::clone(&stats),
        );
        pipeline.scheduling_stats = stats;
        pipeline.scheduling_feedback = scheduled.feedback();
        let mut order = Vec::new();
        while let Some(job) = scheduled.next() {
            let number = number(job);
            order.push(number);
            let plain = (number as u64).to_le_bytes();
            pipeline
                .consume(&noland_cas::blake3_hex(&plain), &plain)
                .unwrap();
            // Retrying the same authenticated chunk has no assembly, pressure
            // or feedback effect, including after the partial was published.
            pipeline
                .consume(&noland_cas::blake3_hex(&plain), &plain)
                .unwrap();
            pipeline.dispatch_assembled().unwrap();
            pipeline.tick().unwrap();
        }
        let report = pipeline.finish().unwrap();
        transaction.commit().unwrap();
        assert_eq!(report.restore.published_entries, layout.len());
        assert_eq!(report.io.file_syncs, layout.len() as u64);
        assert!(report.io.peak_active_hashers <= MAX_ACTIVE_HASHERS as u64);
        assert!(report.io.peak_assembly_handles <= MAX_ASSEMBLY_HANDLES as u64);
        assert_eq!(
            report.io.readback_hash_eviction_bytes,
            report.io.readback_bytes
        );
        assert_eq!(report.io.readback_out_of_order_bytes, 0);
        assert_eq!(report.io.readback_missing_hash_bytes, 0);
        assert_eq!(report.io.unfinished_files, 0);
        assert_eq!(report.io.unfinished_bytes, 0);
        for (index, chunks) in layout.iter().enumerate() {
            let expected = chunks
                .iter()
                .flat_map(|&number| (number as u64).to_le_bytes())
                .collect::<Vec<_>>();
            assert_eq!(
                fs::read(root.join(format!("home/.local/share/game/{index:04}"))).unwrap(),
                expected
            );
        }
        println!(
            "RESTORE_SCHEDULING {}",
            serde_json::json!({
                "mode": format!("{mode:?}"), "files": layout.len(), "order": order, "io": report.io,
            })
        );
        results.push(report.io);
        fs::remove_dir_all(root).unwrap();
    }
    assert_eq!(results[0].hash_state_evictions, 64);
    // The three-chunk file survives pressure; all 64 victims have two chunks.
    assert_eq!(results[0].readback_bytes, 64 * 2 * 8);
    assert_eq!(results[1].hash_state_evictions, 0);
    assert_eq!(results[1].readback_bytes, 0);
    assert_eq!(results[0].peak_unfinished_files, 192);
    assert_eq!(results[1].peak_unfinished_files, 128);
}

#[test]
fn coordinated_uses_assembly_progress_and_redirects_around_a_slow_head() {
    let root = test_dir("window-redirect");
    let (plan, index) = synthetic(&root, &[vec![0, 1, 2], vec![3, 4, 5], vec![6, 7, 8]]);
    let stats = Arc::new(Stats::default());
    let mut s = Scheduler::new(
        jobs(&plan, &index, &[0, 1, 2]),
        &plan,
        0..3,
        Mode::Coordinated,
        scheduler::WORKING_BYTES,
        stats.clone(),
    );
    s.limits(4, 16);
    let feedback = s.feedback().unwrap();
    assert_eq!(number(s.next().unwrap()), 0);
    // Pack 0 is still in flight; don't dispatch the rest of that file.
    assert_eq!(number(s.next().unwrap()), 3);
    feedback.assembled(1, false, false, 8, 0);
    assert_eq!(number(s.next().unwrap()), 4);
    feedback.assembled(0, false, false, 8, 128);
    feedback.assembled(1, false, false, 16, 512);
    assert_eq!(number(s.next().unwrap()), 5, "release the larger gap");
    assert_eq!(number(s.next().unwrap()), 1);
    feedback.assembled(0, false, false, 8, 128);
    assert_eq!(
        number(s.next().unwrap()),
        6,
        "do not keep feeding an in-flight gap"
    );
    assert_eq!(drain(&mut s).len(), 3);
    let io = snapshot(&stats);
    assert!(io.scheduling_redirects >= 2);
    assert_eq!(io.scheduling_gap_dispatches, 2);
    assert!(io.scheduling_peak_blocked_files >= 1);
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn coordinated_pressure_has_hysteresis_and_does_not_cross_tiers() {
    let root = test_dir("window-pressure");
    let (plan, index) = synthetic(&root, &[vec![0, 1, 2], vec![3, 4], vec![5, 6]]);
    let mut packs = jobs(&plan, &index, &[0, 1, 2]);
    for job in &mut packs[3..] {
        job.priority = RestorePriority::Background;
    }
    let stats = Arc::new(Stats::default());
    let mut s = Scheduler::new(
        packs,
        &plan,
        0..3,
        Mode::Coordinated,
        scheduler::WORKING_BYTES,
        stats.clone(),
    );
    let mut io = PipelineIoMetrics {
        reorder_budget_bytes: 100,
        ..Default::default()
    };
    for used in [75, 68, 55, 74, 50] {
        io.reorder_current_bytes = used;
        stats.pressure(&mut io, false);
    }
    assert_eq!(io.scheduling_pressure_events, 1);
    for expected in 0..3 {
        assert_eq!(number(s.next().unwrap()), expected);
    }
    assert_eq!(snapshot(&stats).scheduling_speculative, 2);
    io.reorder_current_bytes = 49;
    stats.pressure(&mut io, false);
    assert_eq!(drain(&mut s), vec![3, 4, 5, 6]);
    fs::remove_dir_all(root).unwrap();
}

// Reproducible rolling four-stream replay. Model slow first packs without
// sleeps; real writes, hash verification, memory admission and publication.
#[test]
#[ignore = "isolated scheduler comparison with delayed pack delivery"]
fn benchmark_coordinated_restore() {
    let mut previous = None;
    let layout = (0..12)
        .map(|file| (file * 6..file * 6 + 6).collect::<Vec<_>>())
        .collect::<Vec<_>>();
    for mode in [
        Mode::FileAware,
        Mode::Files,
        Mode::Packs,
        Mode::Combined,
        Mode::Coordinated,
    ] {
        let root = test_dir("coordinated-replay");
        let (mut plan, mut index) = synthetic(&root, &layout);
        const BYTES: usize = 256 * 1024;
        let payload = |id: usize| vec![id as u8; BYTES];
        for (i, row) in layout.iter().enumerate() {
            plan.manifest.files[i] = file(
                &format!("game/{i:04}"),
                &row.iter().map(|&id| payload(id)).collect::<Vec<_>>(),
            );
        }
        for (id, entry) in index.iter_mut().enumerate() {
            entry.chunk_hash = noland_cas::blake3_hex(&payload(id));
            entry.plaintext_len = BYTES as u32;
        }
        let roots = LogicalRootMap::from_home(root.join("home"));
        let mut tx = RestoreTransaction::new(&plan, &roots, None);
        let budget = 4 * BYTES as u64;
        let mut pipe = Pipeline::with_io(
            &mut tx,
            2,
            PipelineIoMetrics {
                reorder_budget_bytes: budget,
                ..Default::default()
            },
            |_| Ok(()),
        )
        .unwrap();
        let ids = (0..layout.len()).collect::<Vec<_>>();
        let mut scheduler = Scheduler::new(
            jobs(&plan, &index, &ids),
            &plan,
            0..layout.len(),
            mode,
            scheduler::WORKING_BYTES,
            pipe.scheduling_stats.clone(),
        );
        scheduler.limits(4, budget);
        pipe.scheduling_feedback = scheduler.feedback();
        let mut active = BTreeSet::new();
        let mut tick = 0;
        let mut delivered = 0;
        loop {
            while active.len() < 4 {
                let Some(job) = scheduler.next() else { break };
                let id = number(job);
                active.insert((tick + if id % 6 == 0 { 5 } else { 1 }, id));
            }
            let Some((arrival, id)) = active.pop_first() else {
                break;
            };
            tick = arrival;
            pipe.schedule_chunk(&index[id].chunk_hash, payload(id))
                .unwrap();
            delivered += 1;
        }
        let report = pipe.finish().unwrap();
        tx.commit().unwrap();
        assert_eq!(delivered, index.len());
        assert_eq!(report.restore.published_entries, layout.len());
        assert!(report.io.reorder_peak_bytes <= budget);
        if mode == Mode::FileAware {
            previous = Some(report.io.readback_bytes);
        } else if mode == Mode::Coordinated {
            assert!(report.io.readback_bytes < previous.unwrap());
        }
        println!(
            "REPLAY {mode:?} ticks={tick} readback={} fallbacks={} peak={} decisions_us={}",
            report.io.readback_bytes,
            report.io.reorder_budget_exhaustions,
            report.io.reorder_peak_bytes,
            report.io.scheduling_decision_us
        );
        fs::remove_dir_all(root).unwrap();
    }
}

#[test]
#[ignore = "mixed-size, repeated and inherited chunks with two physical pack layouts"]
fn benchmark_coordinated_layout() {
    // One large file, short multi-pack files, single-record saves and a
    // repeated shared chunk. The last file reuses only the parent pack.
    let mut rows = vec![(0..64).collect::<Vec<_>>()];
    rows.extend((64..96).step_by(4).map(|i| vec![i, i + 1, 0, i + 2, i + 3]));
    rows.extend((96..144).map(|i| vec![i]));
    rows.push(vec![144, 145, 144]);
    let payload = |id: usize| vec![id as u8; if id < 64 { 1 << 20 } else { 4096 }];
    for ordered in [false, true] {
        let root = test_dir("coordinated-layout");
        let (mut plan, mut index) = synthetic(&root, &rows);
        for (i, row) in rows.iter().enumerate() {
            plan.manifest.files[i] = file(
                &format!("game/{i:04}"),
                &row.iter().copied().map(payload).collect::<Vec<_>>(),
            );
        }
        for (id, entry) in index.iter_mut().enumerate() {
            let bytes = payload(id);
            entry.chunk_hash = noland_cas::blake3_hex(&bytes);
            entry.plaintext_len = bytes.len() as u32;
            entry.ciphertext_len = entry.plaintext_len + 16;
        }
        let mut order = (0..144).collect::<Vec<usize>>();
        if !ordered {
            order.sort_unstable_by_key(|&id| &index[id].chunk_hash);
        }
        order.extend([144, 145]);
        for (position, &id) in order.iter().enumerate() {
            index[id].pack_id = format!("pack-{:04}", position / 8);
            index[id].offset = ((position % 8) as u64) << 21;
        }
        let roots = LogicalRootMap::from_home(root.join("home"));
        let mut tx = RestoreTransaction::new(&plan, &roots, None);
        let budget = 8 << 20;
        let mut pipe = Pipeline::with_io(
            &mut tx,
            2,
            PipelineIoMetrics {
                reorder_budget_bytes: budget,
                ..Default::default()
            },
            |_| Ok(()),
        )
        .unwrap();
        let ids = (0..rows.len()).collect::<Vec<_>>();
        let mut scheduler = Scheduler::new(
            jobs(&plan, &index, &ids),
            &plan,
            0..rows.len(),
            Mode::Coordinated,
            scheduler::WORKING_BYTES,
            pipe.scheduling_stats.clone(),
        );
        scheduler.limits(4, budget);
        pipe.scheduling_feedback = scheduler.feedback();
        let mut seen = BTreeSet::new();
        while let Some(job) = scheduler.next() {
            let pack = number(job);
            for &id in &order[pack * 8..order.len().min(pack * 8 + 8)] {
                assert!(seen.insert(id));
                pipe.schedule_chunk(&index[id].chunk_hash, payload(id))
                    .unwrap();
            }
        }
        let report = pipe.finish().unwrap();
        tx.commit().unwrap();
        assert_eq!(seen.len(), index.len());
        assert_eq!(report.restore.published_entries, rows.len());
        assert!(report.io.reorder_peak_bytes <= budget);
        println!(
            "LAYOUT ordered={ordered} readback={} peak={} fallbacks={}",
            report.io.readback_bytes,
            report.io.reorder_peak_bytes,
            report.io.reorder_budget_exhaustions
        );
        fs::remove_dir_all(root).unwrap();
    }
}
