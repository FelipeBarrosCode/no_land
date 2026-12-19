# Shared Storage upload critical path

## Observed KVM backup · 2026-12-19 UTC

Source: No Land's read-only `storage_operation_status` for Steam 553850,
operation `466ab05c-9e1c-4a42-811b-0ada039954c8`. Automatic mode, Google Drive.
This is one complete-application run, not a benchmark of other providers or
the separate Docker path. Sizes use decimal GB unless noted.

| Stage | Wall time | Evidence |
| --- | ---: | --- |
| Created → manifest start | 235.6 s | 03:47:09 → 03:51:04.584; includes streaming |
| Streaming within that interval | 187.2 s | 25.12 GB read, 12.89 GB prepared and transferred; 32/32 packs completed |
| Remainder before manifest | ~48.4 s | Difference, not attributed to a specific task |
| Manifest | 16.3 s | 4 rclone invocations, 957,958 B uploaded |
| Catalog | 23.3 s | 9 rclone invocations, 5,816 B uploaded |
| History | >534 s at 04:00:38 | Started 03:51:44.166; still `COMMITTING` |
| End to end | 957 s | `COMPLETED` at 04:03:06; 32 pack journal entries, 32 attempts |

Effective streaming rate: 68.9 MB/s (551 Mb/s), including preparation.
First upload at 735 ms; peak 16 active uploads, 12 ready packs, 7 codecs;
9.76 s reported slot starvation. Max ready-pack wait 81.3 s. Summed waits
across packs and workers overlap; do not add them to wall time. No pack
failures were reported. Completed pack count alone does not exclude retries.

At 04:00:38 history accounted for 66% of 809 seconds elapsed. Even doubling
streaming throughput with all other costs fixed would save only 94 seconds.
Three user-process samples at 03:59:40, 03:59:57 and 04:00:38 each showed a
different single `rclone cat --files-from-raw --no-traverse` reader. At
04:00:17 `storage_locks_inspect` found one exclusive claim for this operation,
one active operation and no pending deletion metadata. This is consistent
with inventory reads, not proof of a particular subphase. No shell diagnostics
were available while the backup held the operation guard.

For each live indexed bundle, each inventory reads the deletion receipt,
then manifest and index together, then the commit marker: four exact reads
in three sequential rounds. With both planning and execution passes this is
eight reads per bundle before fixed overhead. `rclone/fetch.rs` starts a
process per attempt. The two manifest-stage reads spent 3.29 s total waiting
for processes; the catalog-stage read spent 1.50 s. Do not extrapolate these
three samples into a measured history latency or assume a bundle count.

The terminal record did not retain the stage breakdown. History start to
completion was ~682 s, including later stages and release. The first journal
start to last pack completion spanned 184.878 s. This is a pre-change run.

## Implemented locally

Transfer starts now use one atomic journal upsert, preserving attempt counts,
diagnostics and monotonic progress. Restore plans use batches of 128 rows, and
decoder-confirmed EOF records real pack size and completion together. Pipe reads
coalesce up to 32 immediately available fragments within the existing 256 KiB
buffer. The last payload still participates in slow-peer detection.

Restore keeps inline hash state for the most expensive remaining readbacks.
Out-of-order files retain their contiguous prefix while a slot is available.
The `[first, second, first]` fixture now reads back 5 of 16 bytes and still checks
the complete digest. Loss of the hash state requires a full readback. These are
isolated work counts, not measured cloud rates.

- For KVM and Docker/hosted convergence, report planning progress and execution
  phases through the existing finalization stage. Phase starts are offsets in
  milliseconds from history start; repeated samples are rate limited.
  Terminal retention still follows the caller's analytics setting.
- Validate the replacement against the authenticated planning inventory; keep
  the second independent inventory before deletion. Read up to four small
  bundle pairs concurrently (8 requests, 32 MiB aggregate ciphertext). Decode
  one pair at a time. Large documents use an isolated pair. Read commit markers
  after authentication. Skip empty pack listings and unchanged retirement writes.
- Overlap independent publication checks and relevant catalog tombstone reads.
  Share root initialization within a pack upload session.
- Give a fitting ready pack a free slot when the queue head is byte-blocked
  for less than one second. Prioritize larger sealed packs when the tail
  exceeds the remaining slots. Keep the existing pack sizes and provider caps.
- Docker and hosted capture still establish the snapshot first. Sealing now
  overlaps immutable uploads under the transfer budget. Parent pack boundaries,
  scoped checks and publication after successful uploads are retained. Sealing
  and upload durations overlap.

## Original priorities and follow-up measurements

1. **Split history timing before changing concurrency.** In
   `noland-state-agent/src/backup.rs` the `History` stage wraps
   `noland_storage::converge_application(ReplaceAncestors)`. It can include
   publication checks, a repository-wide inventory, planning and physical
   reclamation. `noland-storage/src/reclamation/execution.rs` already emits
   phase reports through `DeletionObserver`, but automatic convergence calls
   `execute_full_deletion` with no observer. Thread an optional observer through
   both new and resumed convergence; retain a bounded latest snapshot under
   `finalization.stages.verifying_backup_history`. Include planning vs execution
   inventory, pack listing, receipt publication, metadata removal, pack removal,
   verification, and completion times. Record target and retained counts, command
   attempts, provider cooldown, last success and acknowledged absence. Coalesce
   progress writes; never persist credentials, raw command lines or filenames.
   Keep the stage visible through terminal progress cleanup.
2. **Reduce planning round trips.** `reclamation.rs` checks the committed
   replacement and loads the catalog before `inventory` authenticates the same
   bundle and loads the catalog again. Return the authenticated head and
   replacement digest from the same planning inventory; require the matching
   app, bundle, commit, marker, manifest and latest pointer. Reject missing or
   duplicate identities. Do not reuse planning evidence in the independent
   execution inventory. Skip the recursive `packs` listing when the candidate
   set is empty. For nonempty sets, compare recursive listing latency with
   bounded targeted lookups. Do not infer absence from an incomplete listing.
3. **Use the measured history breakdown to select the next change.**
   - Many live bundles: overlap bounded independent tombstone/marker requests;
     keep the current manifest/index memory bound and marker-after-read ordering.
   - Many obsolete objects: each currently costs a delete and two exact absence
     checks. Compare 4 vs 8 rolling workers on Drive with identical fixtures,
     shared rate-limit backoff and stop-admission/drain on failure. Count old
     objects from the frozen plan, not from the new upload. Keep both checks.
   - Many command launches but little data: prototype an operation-scoped
     metadata transport that amortizes provider setup. Retain exact-key behavior,
     duplicate detection, authentication, deadlines and scoped credentials.
4. **Then tune streaming.** Compare cold and incremental inputs separately.
   Deduplicate transfer samples by group ID. Measure active slots over time,
   retries, stage bytes, capture durability, refill delay and the last pack tail.
   Test pack sizes and worker limits one variable at a time. The observed
   worker ceiling is already 16; a larger queue alone does not address history.

## Validation and acceptance

- Use deterministic temporary fixtures: first backup, repeated backup with
  shared packs, many unrelated apps, old packs to reclaim, divergent history,
  missing marker, provider throttling, cancellation, ambiguous deletion and
  same-plan resume. Assert preserved unselected backups and restore equivalence.
- Keep exclusive admission, fresh destructive preflight, durable plan and pending
  receipt, tombstones before removal, completion verification and claim cleanup.
  Do not report success at the end of streaming or defer cleanup silently.
- Compare total time through verified release, per-stage p50/p95, provider
  commands, failures, CPU, peak memory and staging disk on matched workloads.
  First target: halve history wall time without increasing retries or reducing
  safety. Measure restore performance separately. No live benchmark or cleanup
  is required to run the fixture tests.
