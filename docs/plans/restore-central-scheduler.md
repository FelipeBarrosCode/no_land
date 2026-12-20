# Restore scheduling: separate placement from publication

Status: implemented for pipelined restores and streaming uploads in No Land
and QuickSave. The initial design and historical measurements follow below.

## Runtime contract

Each operation samples queue counters on a monotonic 50 ms clock, skipping
missed ticks. Terminal transitions can immediately return capacity. A single
atomic word publishes the four targets; claims and completions are event
driven. Upload coordinators wake at the next deadline even when every
current producer is blocked, independently of progress reporting.

Restore grants cover pack admission, placement, verification and publication.
All four use the same workers. A stream hands its ordered cipher state to
the next worker for at most one record, then takes it back before awaiting
plaintext space or more provider input. Each claim favors the largest
unfilled grant among runnable queues. Verification buffers follow claims,
not worker identities. Blocking sync claims have separate credits so even a
paused sync gate leaves the compute budget available. The owner disconnects
queued decode replies and joins the pool before rollback. `decoder_loans`
counts local claims beyond the original verifier width, not thread identities.

Removing a pending file leases its descriptor and hash cursor to one worker.
Fan-out shares one authenticated buffer. Completion returns the lease and
releases the payload. An outstanding publication cohort retains its file and
byte credits through the directory barrier. Only independent renames can
overlap; journal intents, receipt accounting and commit stay ordered.
Non-overlap hosts keep file sync cohorts separate from writes.

Streaming upload grants cover source readers, inventory/replay, codecs
and provider slots. Inventory and capture borrow unused source credits.
Inventory returns a continuation owning the authenticated range cursor,
prefix and lease. Any worker may resume that range. Automatic backups use
one admitted workspace budget for range and codec claims. One lane stays
available to drain plans even if every reader is
blocked on its receipt channel. Older frozen captures and explicit worker
limits retain their role ceilings. Upload futures keep their provider and
byte reservations. The former plan writer joins the pool without adding
a payload workspace. Ordered plan persistence and bounded journal intents
can run on any worker, with inline fallback for excess provider intents.
Two successive saturated samples reduce
upstream admission without revoking in-flight work. Durable plan lookahead
is an independent object limit. Journal writes stay ordered.

QuickSave leases native replay contexts by file (Unix) or range (Windows).
The same pool handles sealing and upload verification or acknowledgement.
The replay bridge owns the ordered cache and provider futures remain on
the async runtime. The operation joins workers before releasing pins. Unix retry
reconstructs local alias coordinates during authenticated recovery and
retires them after durable promotion and release. Windows indexes pending
file receipts by their next missing hash, then rechecks the original journal
ordinals and backing before publication.

Capture EOF checks exact ordinal coverage and
releases completion bits and the hash lookup set. Durable recovery evidence
remains owned by the transaction. The final range handoff carries its lease
in memory, including for empty files, avoiding a second lease-file scan.

### Shared pool validation (macOS, debug builds)

Run `cargo run --offline --locked -p noland-state-core --example transfer_shifts`
from `state-agent`. Both arms use four threads and 160 items. Every 40 items
the 6 ms service delay moves to another stage; other stages take 0.5 ms.
The example checks all 640 completions in per-item order. Three-run medians:

| Scheduling | Elapsed | Time inside simulated work | Thread role changes |
| --- | ---: | ---: | ---: |
| One thread per stage | 1,168 ms | 31.4% | 0 |
| Shared upload queue | 529 ms | 68.8% | 543 |

These delays simulate changing demand; occupancy includes sleep and is
not CPU utilization. The two projects use identical clock and queue code.
The following separate local fixtures ran serially in both projects with
three samples per setting. Times are medians in milliseconds. RSS is the
peak for the whole six-run test process, including fixture data and checks.

| Fixture | No Land baseline → shared | QuickSave baseline → shared | Peak RSS (NL / QS) |
| --- | ---: | ---: | ---: |
| Placement through commit, one → four placement lanes | 533 → 135 | 675 → 282 | 16.2 / 17.5 MiB |
| Frozen upload, fixed → elastic roles | 1,294 → 937 | 1,454 → 1,135 | 61.4 / 61.2 MiB |
| Source gap and provider hold, fixed → elastic | 1,213 → 1,262 | 1,835 → 1,743 | 70.8 / 74.1 MiB |

Both settings use the current implementation. Uploads checked restored
bytes. Frozen uploads reached two versus four concurrent codecs. Under
pressure both retained the two-transfer ceiling, with two versus three
codecs. Pressure results went in opposite directions; there is no consistent
speedup. Placement timings were variable and cover only the local part of
restore. None of these measurements estimates live-provider throughput.

### Publication waits

`publication_wait_profile` (ignored restore test) measures four placement
lanes, 1,024 files across 16 directories sharing 64 KiB, after preflight
and before commit. Three-run medians in ms, macOS debug; no network or DB:

| Mode | Elapsed | Verified-file wait | Full-window wait | Publication owner | Async join | Directory sync |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| No Land, default | 467 | 79.9 | 0 | 113 | 0 | 70 |
| No Land, forced overlap | 1,063 | 4.9 | 0 | 106 | 0.08 | 94 |
| QuickSave, default | 470 | 61.7 | 0 | 98 | 0 | 61 |
| QuickSave, forced overlap | 1,020 | 4.4 | 0 | 105 | 0.07 | 97 |

Full-window wait is part of verified-file wait. The rest is cohort drain,
including intermediate drains. Join and directory sync are part of owner
time. `publication_pause_us` and `rename_us` include overlapping work and
must not be added. Enabling overlapping file syncs also enables extra
durability credits. It cut visible waits but more than doubled elapsed time
here; this does not isolate a single cause or predict Linux storage behavior.

### Earlier local comparisons (macOS, debug builds)

`cargo test -p noland-restore --lib placement_lane_comparison -- --ignored --nocapture`
uses fresh roots, 256 files sharing one 64 KiB payload, four local workers.
In run order, one/four/four/one/one/four placement lanes took
304/109/113/307/286/110 ms from authenticated input through commit.
The four-lane runs reached four workers for placement and publication.

`cargo test -p noland-state-agent --lib upload_lane_comparison -- --ignored --nocapture`
uses twelve frozen 1 MiB incompressible inputs, four local workspaces and
four provider slots. Final isolated fixed/elastic/elastic/fixed/fixed/elastic
elapsed times were 897/644/648/901/943/732 ms, with two versus four peak codecs. Each
run verified the restored bytes outside the timed interval.

`upload_pressure_comparison` instead starts from fresh sources, holds one
range for 100 ms and holds provider completion for 150 ms with two slots.
Before early reader retirement the elastic median was 1364 ms versus 1283 ms
fixed. After allowing final range completions to release capacity before
receipt EOF, the isolated sequence took 1482/1823/1663/1711/1748/1551 ms.
Both modes reached two transfers. The ranges overlap and the median ordering
changed between runs; the pressure case is inconclusive. These workloads do
not establish end-to-end or live-provider performance.

## Original design notes

## Evidence and decision

The [Hookshot comparison](restore-durability-performance.md#candidate-2-full-restore-result)
is historical, not a benchmark of today's trees. With five decoders, five
verifiers, one assembler and seven dedicated sync workers, publication wait
fell from 562 to 114 seconds. In the 597-second pipeline the assembler waited
343 seconds for input, wrote for 41 seconds and hashed inline for 6 seconds.
Input wait includes scheduling and decoding gaps. Neither that timer nor
cumulative producer wait identifies a saturated writer. Reducing downloads
from five to three in the earlier combined-worker experiment cut publication
wait but increased end-to-end time. Optimize elapsed time, not queue occupancy.

Before this change, `noland-restore/src/pipeline.rs` ran `consume` (placement, writes,
inline hashing) and `tick`/`publish_ready` (results, validation, rename, directory
barriers, transaction accounting) on the same thread. Verification and, on
overlap-enabled hosts, file sync already run separately. `queue_completed` can
block placement at the unpublished limit. `pipeline/scheduler.rs` ranks packs;
it does not allocate resources. Keep it as a source of ordering hints.

**First experiment:** one independent placement lane, one transaction owner
and a nonblocking scheduling loop. Test two writers separately. Do not start
with a thread per file, a global lock, or wider queues. The split can hide
publication latency even when a second writer would have no useful work.

## Ownership and handoffs

| Owner | Exclusive state and decisions |
| --- | --- |
| Per-restore coordinator | Existing resource admission, hash-to-placement deduplication, file leases, outstanding credits, queue priority, progress, cancellation and finalization state. No filesystem calls in the scheduling loop. |
| Placement lanes | One active owner per partial file, including cursor, incremental hash, remaining placements, handle and last-write identity. Seek, write, update hash and return completion or error. |
| Existing verification and durability pools | Accept only closed-to-writes partials. Keep suffix verification, metadata checks, mandatory file barriers and identity validation. |
| Single transaction owner | Preflight and journal, ordered publication batches, directory barriers, receipts, tombstones, commit and rollback. Keep the transaction on its current thread; exchange owned work/results, never share mutable transaction state. |

Preflight hands off only eligible partial-file state after journaling. If state
borrows the plan, use scoped lifetimes or immutable shared plan references.
The coordinator admits each authenticated hash once even across stream retries.
Retain one shared plaintext buffer per chunk until its last placement returns.
Walk large fan-outs incrementally; never allocate one buffer or queued job per
destination. Preserve per-file arrival order, including repeated chunk placements.
Return scheduling feedback on actual placement, not dispatch. Evict only idle
handles/hash state under the existing global limits; never evict a running lease.

Reserve unpublished file and logical byte credits **before** dispatching a
file's final placement. Include reservations, assembled, verifying, syncing,
ready and publishing work in one ledger. Release credits on durable publication
acknowledgement, not submission. Keep the existing 256-file / 64 MiB limits
and admit one oversized completion alone. Preserve 128-file / 32 MiB batching
and the 100 ms publication deadline. Count stacks, shared buffers, mailboxes,
handles and hashers once across the whole operation, not once per lane.

## Central checker

Implement a deterministic `snapshot + event + policy -> decisions` function
separate from execution. Wake on input, completion, error, cancellation, credit
return or the next deadline. Never wait for a full downstream queue while
holding the only route for returning results. Reserve result capacity per job;
always service completions, publication deadlines and errors before new input.
Keep progress delivery bounded and cancellation observable even under pressure.

1. Start from existing `PipelineOptions::admit`, provider and platform limits.
   Charge new coordinator/lane costs before launch. Use the existing path if the
   minimal split does not fit. Bound CPU work separately from blocking disk I/O.
2. With input queued and spare downstream credits, grant a writer permit only
   for an independent runnable file. When verification queues grow, favor
   verification. When sync latency rises and durable throughput stalls, back
   off new sync admissions and prioritize ready batches, not more writers.
3. Adjust permits, not thread counts per chunk. Start with fixed widths; then
   trial one permit change per sustained pressure interval with a cooldown.
   Reclaim at task boundaries only. Keep a forward-progress floor for each
   required stage. Never count a blocked worker's memory as free.
4. On confirmed producer retirement, lend released CPU capacity to remaining
   placement or verification work within measured memory and explicit limits.
   An empty input queue or a pack `Flush` is not end-of-stream. Keep disk
   concurrency independently capped. If only one file or commit remains,
   additional writers are idle by design.
5. `Finalize` closes input, drains admitted placements and all downstream
   acknowledgements, then checks complete consumer/file coverage. Only then
   allow tombstones, prerequisites and the existing commit handshake. On any
   failure stop admission, wake blocked stages, join all work that can touch
   partials or destinations, and only then roll back. Never switch executor
   mid-restore or replay failed publication through the old path.

Keep staged APFS/non-overlap mode on the current executor initially. Preserve
the sync admission gate through namespace barriers; QuickSave native publication
also holds it through receipt accounting. Keep its no-replace, original capture,
authenticated journal and native identity checks in the transaction owner.

## Experiments and acceptance

1. **Baseline / shadow checker:** sample queue depth and oldest age, runnable
   independent files, occupancy by stage, blocking reason, permit changes,
   peak bytes/FDs and timestamps for last provider byte, last decoded chunk,
   last placement, last durable acknowledgement and commit. Compare with
   existing capacity/drain wait, sync latency buckets and readback bytes.
   Record per-stage busy vs blocked wall intervals separately from worker sums.
2. **Fixed split:** replay identical local packs into fresh isolated roots.
   Compare current path with one placement lane plus transaction owner under
   the same aggregate budget. Inject slow directory barriers to prove independent
   writes proceed until credits run out. Test slow sync separately: a full
   durability window must still backpressure the pipeline.
3. **Parallel placement:** compare one and two lanes, then four only if two help.
   Cover tiny files, mixed sizes, one huge file, unordered chunks, repeated
   hashes across many files, oversized completions and empty files. Reject
   gains paid for by unbounded buffering or materially increased readback.
4. **Adaptive policy:** compare with the best fixed width on alternating
   bursts, producer gaps and slow disks. Assert no starvation, oscillating
   grants, deadline misses caused by input saturation, or premature drain.
5. **Correctness gate:** inject full queues, panic, cancellation, ENOSPC,
   tampering, retries and crash/restart around each publication boundary.
   Require identical contents, metadata, recovery, no leaked workers or
   handles, and all existing durability/rollback tests in both trees.
6. **Performance gate:** alternate at least three matched pairs, report
   median and range for total time and last-byte-to-commit, plus peak resources.
   Proposed target: ≥10% faster median on a constrained workload with no
   repeatable >5% regression elsewhere. Require matched end-to-end validation
   before default enablement. If only the fixed split helps, ship just that.

Qualify No Land's overlap-enabled path first. Port the proven policy and
fixtures to QuickSave's fork, refresh fork provenance, and validate native
platform behavior independently. Retain the old executor as a startup fallback.
