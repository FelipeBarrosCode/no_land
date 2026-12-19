# Transfer review — No Land and QuickSave

Review started 2026-12-19. Track both implementations, including native
variants. Mark a row complete only with evidence and a fix or rationale.
Use isolated simulated data. Preserve the current uncommitted changes.
Felipe's later steering supersedes the original automated prompt: continue
without the weekly quota check or cutoff. Keep simulations bounded and serial.

| Area | No Land | QuickSave |
| --- | --- | --- |
| Restore: sync admission, publication stalls and directory barriers | reviewed | reviewed |
| Restore: request, preflight, manifest, reuse and planning | reviewed | reviewed |
| Restore: provider admission, refill, input starvation and decode | reviewed | reviewed |
| Restore: placement, shared chunks, verification and readback | reviewed | reviewed |
| Restore: transaction, commit, rollback and recovery | reviewed | reviewed |
| Upload: request, discovery, incremental inventory and replay | reviewed | reviewed |
| Upload: capture, chunking, hashing, deduplication and retirement | reviewed | reviewed |
| Upload: packing, compression, encryption and durable plans | reviewed | reviewed |
| Upload: provider admission, refill, retries and acknowledgements | reviewed | reviewed |
| Upload: publication, journal, final commit, cancellation and cleanup | reviewed | reviewed |
| Cross-cutting: scheduling, fairness, limits and peak memory | reviewed | reviewed |
| Matched scaled simulations, regression checks and final report | complete | complete |

## First investigation

See `restore-central-scheduler.md` for the measured baseline. On macOS,
forced sync overlap cut verification waits to about 5 ms but more than
doubled local elapsed time. `pipeline/verification.rs` measures sync
syscall latency separately from publication-gate waiting. `Queue::claim`
in `pipeline/dispatch.rs` uses a fixed admitted sync ceiling; governor
pressure currently responds to backlog and unpublished capacity.

`sync_width_profile` on No Land, 1,024 × 64 KiB placements with four write
lanes: one/three/six concurrent sync credits gave median 2112/1741/1068 ms
under forced overlap. Cutting flush width made contention worse. Instead,
`WritePressure` compares capped placement cost for comparable files with
and without active sync work. At a publication boundary, a sustained
slowdown temporarily stages writes for 500 ms, then probes overlap again.
Partial cohorts resume rolling progress. Existing non-overlap defaults stay
staged. Synthetic latency transitions and outlier rejection have unit coverage.

`adaptive_sync_profile` (same six flush credits, three paired runs per mode):
No Land 1018 → 575 ms; QuickSave 997 → 592 ms. Waiting alone rose from
6 → 45 ms and 8 → 54 ms respectively. Local macOS forced overlap only;
the previous staged default was faster still. No Linux performance inference.

## Planning

Both planners now borrow manifest strings and pack IDs. Priority encoding
moves JSON arrays. Legacy journal planning checks reused chunks once across
tiers and preserves duplicate-index selection without sorting a cloned index.
No Land `priority_profile` (16,384 entries): median hint encoding 56.5 →
27.1 ms, reading 35.6 → 28.7 ms after reserving the lookup. Restore suites
passed 112 and 149 tests before the final lookup reservation adjustment.

Final focused priority and alias checks passed in both trees. QuickSave
`priority_profile` measured 28.1 ms encoding and 29.5 ms reading. Agent
discovery precedes root resolution; both entry points share the planned
manifest. QuickSave now matches No Land's parallel cold metadata fetch above
one provider slot. Both futures finish before using the index. Cache hits
retain visibility/deletion checks, key and repository binding. Retain native
frozen revision, selection, destination identity, approval, recovery and
per-file path checks: skipping them on retry would trust stale authority.

## Provider and decoder

Rolling admission charges one record workspace per streaming transfer or
one maximum pack per scratch transfer. Keep the bounded active-future scan:
it only walks admitted slots and refills on completion or grant increase.
The stream reader coalesces available fragments, times network and consumer
waits separately and excludes consumer stalls from slow-peer decisions.
Keep the bounded input copy for borrowed provider buffers, which cannot
outlive the callback. A more invasive ownership change needs profiling.

Removed the duplicate selected index per active decoder in both projects.
`decoder_restart_profile` (16,384 synthetic entries, macOS debug): No Land
initial setup 5.13 → 0.43 ms; median eight restarts 21.12 → 0.085 ms.
QuickSave after: 0.40 and 0.053 ms. This measures dispatch and index setup,
not data transfer or authentication throughput. Real encrypted fixtures
reject corruption, require restart after failure, reset partial records and
accept valid replay. Across the two trees 72 focused metadata, streaming,
decode and rolling restore checks passed. No live or Windows runtime claims.

## Placement through commit

One authenticated payload now computes one digest across complete single-
placement destinations. This is scoped to the immutable bytes, never the
claimed hash. Every file still compares its own manifest digest. Finalize
ordered multipart hashes at placement and release the hasher; only borrow a
readback buffer for missing hashes, eviction or disorder. Preserve exclusive
file leases, suffix verification and full readback after eviction.

First serial profiles regressed (staged excluding commit 479 → 504 ms and
426 → 475 ms), so alternated existing binaries new/old/old/new, six samples
per mode and version. `publication_wait_profile`, 1024 × identical 64 KiB,
macOS debug, medians in ms including separately timed commit; no provider,
input starvation or database in this fixture:

| Staged | Placement through commit | Inline hash worker sum | Verified wait | Directory barrier | Commit |
| --- | --- | --- | --- | --- | --- |
| No Land | 558 → 494 | 918 → 7 | 94 → 174 | 79 → 69 | 25 → 35 |
| QuickSave | 554 → 543 | 920 → 9 | 110 → 200 | 93 → 77 | 26 → 34 |

1,023 hits, zero readback; staged joins zero. Forced fixed overlap including
commit 1338 → 1348 and 1516 → 1221 ms; noisy, no general speedup claim.
Keep the change for bounded memory and eliminated duplicate work. Keep
adaptive/platform defaults. Wait = capacity + drain, joins are within owner
time; overlapping worker sums are not additive. QuickSave measurements use
canonical TMPDIR after a noncanonical fixture invocation failed.

Commit retains destination guards at SQLite publication, durable decision
before DB, journal rearm on DB failure and deferred cleanup. Abort now uses
one snapshot for both persistence and rollback instead of cloning all paths
twice. QuickSave legacy Unix only; native Unix/Windows require authenticated
control, namespace flush, committed event and recovery recorder. Keep native
identity rechecks for replacements between publication and commit.
Full restore suites 113 + 150 passed; after snapshot change 15 + 19 focused
rollback, corruption, cancellation and recovery checks passed. Windows
cross-check still pending; no native Windows execution. Weekly usage 47%.

## Upload selection and replay

`backup.rs` fresh requests discover and drain observer events before trusting
identities. Authenticated prepared retries return before discovery. QuickSave
Unix permits a never-prepared restart only with the frozen path authority;
keep its scope, permission and logical-path checks before cache exclusions.
Both now use one ordered-map entry lookup during alias normalization, one
resolved path for inherited filters and one candidate key across the parent
and identity maps. Skip filtering if no policy applies. QuickSave adopts No
Land's conditional identity-index load, retaining separate receipt proof
even during reconciliation. Full capture and empty parents need no index.

Serial `inherited_inventory_profile`, 16,384 synthetic entries, five-run
debug medians, normalization through filtering: No Land 223.6 → 140.4 ms,
QuickSave 222.9 → 141.6 ms. Filter subset 28.7 → 10.2 and 28.7 → 10.4 ms.
10,240 retained and 1,024 cache exclusions each run. No provider, SQLite
or native proof timing in these numbers; not full upload improvements.

Shared `inventory_work` verifies lease, sequence, boundaries and file
identity before handing off incomplete ranges; completed ranges skip opens.
Unix retry claims skip completed IDs, then lease held sources and replay
verified prefixes. Windows fresh/retry queues claim frozen ranges and keep
held-handle cancellation and original ordinal checks. Keep Windows parent
commit matching for legacy absent indices and backing verification for
completed receipts: a catalog or local DB row alone cannot prove payloads.
Windows source review only. 13 No Land + 16 QuickSave focused scope,
incremental and replay tests passed, plus 42 QuickSave Unix retry tests.

## Capture, hashing, deduplication and retirement

Both streaming paths now borrow authenticated chunk records for same-batch
completion. Only incomplete files need owned prefixes after receipt handoff;
`PrefixReader` iterates the same immutable slice as the FastCDC boundary
check. Preserve order across receipts, including chunk-only segments followed
by file-only EOF. Keep verified CAS reads and full-file hashing: those prove
different things. Single-chunk EOF already uses the full-file digest. CAS
dedup clears at the segment checkpoint; the operation-wide seen set remains
necessary across ranges and plan boundaries. Retain held-descriptor identity
checks, Unix retry payload checks before durable references and Windows
ordinal/length/backing verification before discarding local inputs.

`capture_receipt_profile` (1,024 empty/duplicate tiny saves, five serial
debug medians): 32 validations 43.80 → 41.44 ms No Land and 44.49 → 41.06 ms
QuickSave. One encrypted replay through worker shutdown 74.62 → 73.83 ms
and 86.28 → 83.31 ms with zero source opens. Small timing deltas, not full
upload speeds. Mixed-completion test rejects a corrupted earlier prefix.
27 No Land and 35 QuickSave capture/CAS checks passed (excluding nested
child summaries). Windows consumes inherited entries in the legacy path
and moves both validated lists into separate backing/publication maps on
V4/V5. No on-disk change. Windows GNU `quicksave-noland --tests` check
passed with warnings; runtime and memory improvement not measured there.

## Sealing and durable plans

The shared writer serves normal and frozen capture including QuickSave's
Unix retry codec and Windows wave/retry storage. Use the existing library's
in-place XChaCha20-Poly1305 API on the disposable raw or zstd buffer, with
a fresh OS nonce per record, the same hash AAD, tag layout and checksums.
Skip entropy diagnostics for known skips. Avoid cloning completed packs
internally; public flush still returns a separate owned result. Keep distinct
source checks, bounded plan persistence, ordered durable ack before dispatch,
post-seal membership and cancellation checks. Preserve native held-input
verification. Sealing still copies the source path for the owned pack API;
the original plan is needed through ordered verification. No evidence for
changing compression level, plan ordering or durability.

Alternating new/old/old/new debug binaries, 10 samples each,
`durable_seal_profile` (8 MiB mixed raw/compressed plus 1,024 tiny records,
verified source reads through synced pack): No Land 527.8 → 536.2 ms,
QuickSave 537.7 → 537.0 ms. No clear speed gain. Whole test process RSS
about 12.7 MiB both versions No Land, 13.1 → 12.0 MiB QuickSave. Retain
for removal of the record-sized ciphertext allocation. This is not peak
memory for an entire operation.

Retry validation now borrows plan hashes, removing a full hash/path copy
and two sorted sets in favor of one set consumed by distinct entries.
`receipt_membership_profile` synthetic 16,384-entry medians: No Land
22.91 → 14.55 ms, QuickSave 22.92 → 14.53 ms. Prior membership alone
versus new membership including DB and a tiny local checksum, not upload
elapsed. Duplicate receipt substitution rejected; legacy aliases accepted.
25 + 28 focused correctness checks passed. QuickSave fixture initially
used a non-private directory; corrected to use private staging. Windows
GNU tests cross-check passed with warnings, no Windows execution.

## Provider credits, retries and acknowledgements

Both rolling windows now read coherent object/byte totals in one lock rather
than locking every active group per query. Credits retire once on success,
error or cancellation; late notices cannot debit a replacement. Keep one
process slot to child exit. Preserve poll order on removal: swapping the
newest task into the first slot could indefinitely starve a middle peer on
immediate refills. Moving at most 31 pinned handles is bounded. Callbacks
match submitted keys and use original paths (backend staging paths may
differ), reject foreign keys and deduplicate within/across callbacks. Reuse
journaled sizes for byte release, with separate network and reused bytes.
Keep final key/size checks, inventory once per operation, rclone retry
limits, Unix native ciphertext proof before acceptance and Windows ordered
finalization with held pins. Shared window also serves Windows recovery.

`rolling_refill_profile`, 4096 refill cycles with remaining peers held,
15 samples per build in alternating serial runs (debug medians in ms):

| Slots | No Land prior → current | QuickSave prior → current |
| --- | --- | --- |
| 2 | 2.43 → 2.10 | 2.42 → 2.07 |
| 8 | 7.17 → 2.25 | 6.95 → 2.25 |
| 32 | 23.99 → 3.12 | 24.10 → 3.16 |

Accounting and polling only, not provider throughput. Separate 12 MiB
`upload_pressure_comparison` after accounting change, before fair removal:
100 ms source gap, 150 ms provider hold, fixed vs elastic 1219 vs 1278 ms
No Land and 1731 vs 1756 ms QuickSave. Peak codecs 2 vs 3, uploads 2 both.
All outputs authenticated on restore; no clear benefit from extra codecs
under this pressure. No admission increase. 29 + 34 focused checks passed;
after fairness and byte accounting adjustment, 12 + 18 checks passed
(overlapping coverage), plus both profiles.

## Publication, cancellation and finalization

Followed `finish_prepared_backup` through the post-transfer cancellation
check, retry marker and authenticated document reads, visibility record,
catalog, history, metadata cache, evidence and checkpoint, completion and
pack cleanup. A checkpoint failure is recorded separately from a cloud
failure. Preserve recovery inputs on pre-commit errors and mark resumed
file identities for verification. Retain QuickSave's native publication
checks; Windows separately accepts capture, validates roots and publication
authority, verifies catalog membership and records committed evidence
before terminal progress. It calls shared metadata publication with no
local pack list, so the journal batch improvement does not apply there.

Both implementations now write the commit's confirmed-pack summary in one
transaction before the metadata batch, preserving independent per-object
provider receipts and the final COMMITTED phase. A failed member rolls
back the summary. Avoid cloning pack IDs for retirement checks; also reject
retired explicit pack inputs. Still parse legacy JSON. Reuse the retry
manifest digest, compare authenticated decoded indexes field-for-field in
order, borrow chunk rows for SQLite and release full indexes and trusted
states before checkpointing. `publication_journal_profile` (385 keys,
three on-disk debug samples per revision): median 15.92 → 1.41 ms No Land,
14.27 → 1.11 ms QuickSave. This isolates summary writes, not remote commit.

## Shared limits and scaled end-to-end check

Rechecked 50 ms clock, atomic grant snapshots, worker claim/wake rules,
provider pressure and terminal release. Restore grants weight runnable
queues, prioritize downstream on ties and bound sync separately so parked
flushes cannot consume all compute slots. Upload claims honor already
reserved plans, prioritize bounded publication and ordered persistence,
and constrain capture plus codec workspaces. Keep two-tick congestion
response and hard ceilings given the mixed provider-pressure measurements.
The earlier four-thread `transfer_shifts` simulation measured 1168 → 529 ms
and 31.4% → 68.8% occupied worker time, not CPU utilization or storage speed.

`scaled_application_roundtrip` uses separate source and clean target agents,
an isolated local provider, 512 files across 16 directories (4 × 4 MiB,
64 × 128 KiB, 444 × 1 KiB including 112 identical payloads). Timed complete
backup and restore calls; verified terminal restore and byte-compared every
destination outside the timers. Three serial runs before and three after
the **publication pass only**, debug medians in seconds:

| Project | Backup | Restore | Paired total |
| --- | --- | --- | --- |
| No Land | 4.468 → 4.515 | 3.967 → 3.945 | 8.436 → 8.448 |
| QuickSave | 4.715 → 4.618 | 4.092 → 4.074 | 8.808 → 8.692 |

Maximum whole-process RSS across two measured runs per side: No Land
53.0 → 52.5 MiB and QuickSave 58.4 → 58.5 MiB. No clear overall speed or
RSS change. The 25,620,480-byte fixture models a mixed file distribution,
not the historical 186,655-file VM or its pack count. No live provider,
Windows runtime or Linux/KVM performance inference.

## Final regression and native validation

Serial offline locked library runs (CAS, crypto, pack, restore, agent,
core, DB, storage; one test thread): No Land 841 passed, 27 ignored;
QuickSave shared 1,080 passed, 27 ignored. Both exercised failed summary
rollback and retry counts, committed ciphertext replay and pack cleanup.
Child-process test summaries excluded. QuickSave's non-test Unix library
initially failed because the retry adapter inherited `Mutex` only under
`cfg(test)`. Import it directly in `streaming/retry.rs`. After the fix,
`noland-testkit --test native_optimized_pipeline` passed 21 (1 ignored),
`quicksave-noland --lib` passed 116 (4 ignored) and three overlapping
Unix cancellation, failed-group and recovery unit checks passed again.
Total 2,058 passes and 59 opt-in skips across the main suites, excluding
focused reruns and separate profiles. No live services. Windows GNU
`quicksave-noland --tests` cross-check passed with four warnings; Unix-only
import excluded on Windows. No Windows execution or packaging validation.
Formatting and diff checks passed. Refreshed fork provenance; repository
verification passed (229 changes recorded, 295 fork files checked).

Review complete for both directions within the isolated local scope.
Retain platform sync defaults and independent resource limits. No further
scheduled passes; live throughput and native Windows performance remain
unmeasured.

## Architecture follow-up (separate from performance validation)

| Area | No Land | QuickSave shared and native |
| --- | --- | --- |
| Ownership, clock and admission | reviewed | reviewed |
| Handoff, lifetime and pressure | reviewed | reviewed |
| Publication, recovery and integration | reviewed | reviewed |

No competing builds at entry. Preserve existing work. Shared restore uses
`dispatch::Jobs` and `run_controlled`; idle receives and verification waits
currently use the publication timeout rather than the scheduler deadline.
Immediate download refills can also overtake active work via `swap_remove`.

1. `transfer_clock::Clock` exposes its deadline. Both restore coordinators
   use it during idle receive and blocked verification, sample on wake, keep
   publication due checks independent and exclude idle tick work from input
   waiting. `run_controlled` preserves poll order, including an early peer
   error during immediate refills. 32 focused checks per tree passed.
   Upload common, Unix retry and Windows capture/retry use `sample_work`,
   `WorkQueue` and bounded async provider slots. Retain independent sync,
   provider, native pin and frozen capture limits. The scheduler is cooperative:
   blocking filesystem calls are not preempted. Windows sealed recovery
   still had a wave barrier independent of its frozen limits; address below.
2. Precise restore preflight now hands off the pending bitmap without a
   second tree of owned hash strings. Mark first use in the borrowed index,
   retain all fan-out counts and keep exact fallback filtering on bitmap
   overflow. Streaming upload consumes one authenticated DB window by move
   across plan flushes; `seen` deduplicates across windows. Parallel point
   lookup retains its own cache. Shared handoff checks: 46 per project.
   Unix retry carries fixed-size receipt witnesses instead of cloned sealed
   indexes. Recheck the exact checkpoint digest under the owner lock, then
   move the pack at promotion. Preserve held ciphertext, copy cleanup and
   independent source checks. 46 Unix recovery/retry checks passed. Windows
   transfers ownership of the plan through the durable receipt rather than
   cloning it. Replaced the obsolete FIFO prefetch interface and its cache
   tests with owned-window coverage (oversize/empty, lifetime across point
   eviction, authenticated binding, invalidation and concurrent reads).
   Final window and integration checks: 16 per tree.
3. Both retry paths now use `read_committed_manifest_exact` before treating
   a publication as already committed. Reject a substituted marker even
   with correct authenticated documents; verify retry still works after
   restoring the original. Preserve general legacy manifest reads. Restore
   destination uniqueness, single-file placement leases, joined publication
   shards, native intent flush and directory barriers stay in place. Focused
   publication, rollback, metadata and recovery: 29 No Land, 32 QuickSave.
   Windows `retry_pipeline::drain_recovered` now refills after each ordered
   finalization, counting the finalizer against the frozen one/three wave
   ceiling. Unique checked ordinals identify the owner across refills. Keep
   a single ordered finalizer because only sealed payloads remain; no fresh
   source/encoder demand exists. Windows GNU test cross-check passed,
   including the gated fourth-plan test; Windows runtime unverified.
   Native Unix bridge: 27 passed, three installed-rclone fixtures skipped;
   three affected cases passed again after final window changes. Counts
   across steps overlap. Formatting, diff and fork verification passed
   (231 changes recorded, 295 fork files checked).

All three architecture areas addressed. No additional run scheduled.
No live-provider, Windows runtime or end-to-end speed claim from this pass.

Requested No Land rerun after the architecture changes: all eight serial
library suites passed (840 passed, 0 failed, 27 ignored, excluding the
nested CAS summary). Ran the opt-in `scaled_application_roundtrip`
separately: all 512 files matched, 25,620,480 bytes, 4.461 s backup +
3.991 s restore = 8.452 s. Single isolated debug run.

### No Land deletion follow-up — 2026-12-19

- Baseline: Hookshot remote-PC deletion completed 186,649 items in 25m39s
  (21:45:32–22:11:11 UTC), on the previous one-quarantine-per-leaf agent.
- Remote PC: retain full preflight, check ownership in bounded SQL batches,
  recheck stopped sessions every 128 items and use at most four joined
  workers for independent parents. One private quarantine per sibling group,
  verify after rename and before unlink, sync both directories before and
  after removal. Count only completed windows. Isolated debug fixture:
  385 leaves in 12 groups (48 directory syncs versus 1,540), 261 ms in
  one local run. A changed late leaf prevented any removal; a sibling
  introduced after confirmation survived.
- Cloud: bound total concurrent requests by detected provider/worker headroom
  (at most eight), with at most four destructive requests. Transfer a slot to
  an exact absence probe and refill when possible. Preserve phase barriers,
  independent verification, exclusive admission and pending-plan recovery.
  Scope small Drive execution listings to selected shards. A gated provider
  test requires delete five to start with the first four probes still held.
- Status: transition to RUNNING on lane admission. Display validation and
  deletion separately for the matching PC and plan. Local counts remain
  in memory. 45 focused Rust tests passed, one opt-in ignored; 23 UI tests,
  TypeScript, formatting and diff checks passed. No post-change live delete
  or measured production speedup.
