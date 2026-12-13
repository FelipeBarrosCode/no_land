# RA-S01-F001 Publish and resume a durable backup

## Evidence

- Section: [RA-S01 · Durable backup](README.md).
- `state-agent/crates/noland-state-agent/src/backup/capture_pipeline.rs:778-861`: synthetic interrupted partial capture, no marker before retry, persisted capture reuse, content hashes, source-change preservation, lease cleanup.
- `state-agent/crates/noland-state-agent/src/backup/capture_pipeline/streaming/tests.rs:1134-1265`: cancellation after plan fsync but before acknowledgement and retry.
- `state-agent/crates/noland-state-agent/src/backup/packing.rs:1402-1477`: cancelled upload joins work and reuses completed pack receipts.
- `state-agent/crates/noland-storage/src/commit.rs:683-775,928-959`: pack upload, ordinary metadata, final `COMMITTED` marker, reader rejects missing marker.
- Contract/provider implementations: `state-agent/crates/noland-storage/src/transfer.rs:64-98,395-410`; Rclone's separate final marker call at `rclone.rs:1848-1860`; session wrapper delegates at `noland-state-agent/src/session_storage.rs:253-255`.
- Recovery: `state-agent/crates/noland-state-agent/src/lib.rs:170-240`; existing seeded recovery assertion at `703-761`.
- Test fixtures: `state-agent/crates/noland-testkit/src/lib.rs:10-63` is synthetic local data; capture tests also have their own temporary fixture.
- Workspace CI: `.github/workflows/_tests.yml:78-92`; not executed.

## Behavior

- **Observed R01:** capture streams are persisted in durable local receipts; retries can reuse completed capture/pack work rather than recapturing it.
- **Observed R02:** `commit_bundle_metadata` uploads packs, prepares index/manifest/hash, then writes `COMMITTED` last. Providers must finish ordinary entries before the marker. `read_committed_manifest` rejects a missing marker.
- **Observed R03:** cancellation can retain an already fsynced plan while preventing unacknowledged work from being consumed; retry reads that plan.
- **Observed R04:** `recover` marks unfinished operations `INTERRUPTED`, records retry mode based on completed upload journal entries, and preserves progress.
- **Durable commit point:** the remote bundle's `COMMITTED` marker is the observed visibility boundary. This does not itself prove provider power-loss durability or resolve a response lost after marker publication.
- **Expected data:** tests use only synthetic local saves and temporary storage. A changed source after interruption remains unchanged; committed file hashes must match the captured payload.

## Coverage

| ID | Model | Coverage | Cases |
| --- | --- | --- | --- |
| B01 | State transition / interruption | active capture → failure/cancellation before commit → retained receipt → retry | T001/T002 |
| B02 | Contract / visibility | ordinary metadata success before marker; readers reject absent marker | T003/T004 |
| B03 | Equivalence/failure point | fail an ordinary metadata write before marker; partial metadata must remain invisible; retry | T004 |
| B04 | Restart/recovery | close agent with unfinished upload journal → new boot/recover → interrupted/retry metadata retained | T005 |
| B05 | Integrity | chunk hashes and synthetic contents are preserved; newer post-interruption source is not overwritten | T001 |

Nonapplicable to these local tests: live cloud credentials, paid storage, real game saves, hardware, audio, and provider SLA/performance thresholds. Power-loss durability and marker-response ambiguity are unresolved (GAP-003); do not claim they are covered by the cancellation gates.

## Tests

### RA-S01-F001-T001 Resume interrupted capture without recapturing completed sources

- **Plan** P1 / integration / failure recovery and integrity / reuse
- **Basis** R01/B01/B05. Existing Rust test `interrupted_partial_capture_overlaps_upload_and_resumes_without_recapturing_saved_files` in `backup/capture_pipeline.rs`.
- **Given** Existing fixture creates synthetic `.config/capture/save-*.dat` files and a provider that fails its first upload after another capture becomes durable.
- **When** Run backup to failure; verify no commit marker; change one source to newer bytes; reload prepared backup; retry to completion.
- **Then** Existing assertions require retained first/second capture files, no third partial receipt, no `COMMITTED` before retry, all expected manifest entries, every decoded chunk hash equals file hash, the newer local source bytes remain untouched, the old captured manifest hash is preserved, and capture/lease artifacts are cleaned after success.
- **Cleanup** Existing test removes its unique temporary root and checks capture directory/lease cleanup.
- **Implementation** Reuse the existing embedded async test and fixture. Proposed focused invocation: `cargo test --locked --manifest-path state-agent/Cargo.toml -p noland-state-agent interrupted_partial_capture_overlaps_upload_and_resumes_without_recapturing_saved_files`.

### RA-S01-F001-T002 Preserve a durable streaming plan across cancellation

- **Plan** P1 / integration / interruption boundary / reuse
- **Basis** R01/R03 and B01. Existing `cancellation_after_plan_fsync_before_ack_preserves_the_plan_and_retry_reuses_it` in `backup/capture_pipeline/streaming/tests.rs`.
- **Given** Existing synthetic fixture gates after the real encrypted plan write and fsync but before acknowledgement.
- **When** Cancel while acknowledgement is held, then retry from retained plan.
- **Then** Plan bytes remain identical; no remote calls or sealed output occur before acknowledgement; retry does not rewrite the plan; recovered source contents match expected hashes. This is not a power-loss test.
- **Cleanup** Reuse current test roots, gates, and cleanup. Do not call this a power-loss test.
- **Implementation** Reuse the existing embedded streaming test. Proposed invocation: `cargo test --locked --manifest-path state-agent/Cargo.toml -p noland-state-agent cancellation_after_plan_fsync_before_ack_preserves_the_plan_and_retry_reuses_it`.

### RA-S01-F001-T003 Publish the visibility marker last and read back the committed bundle

- **Plan** P1 / integration / metadata contract and round trip / reuse
- **Basis** R02 and B02. Existing `typed_metadata_commit_keeps_exact_hash_schema_and_marker_order` in `state-agent/crates/noland-storage/src/commit.rs`.
- **Given** Existing synthetic manifest/index and local provider fixture.
- **When** Run successful metadata commit, then load committed manifest and pack index; also attempt read with a wrong key.
- **Then** Publication order is `index.enc`, `manifest.enc`, `manifest.hash`, `COMMITTED`; manifest hash matches expected bytes; readback preserves manifest/index and wrong-key read fails.
- **Cleanup** Existing test removes its temporary provider root.
- **Implementation** Reuse the named test; do not duplicate the successful-order assertion. Proposed invocation: `cargo test --locked --manifest-path state-agent/Cargo.toml -p noland-storage typed_metadata_commit_keeps_exact_hash_schema_and_marker_order`.

### RA-S01-F001-T004 Keep an incomplete metadata publication invisible and retry it

- **Plan** P1 / integration / dependency failure and visibility boundary / new
- **Basis** R02 and B02/B03. `commit_bundle_metadata` writes marker last and reader checks marker; existing success test does not inject failure in ordinary metadata writes.
- **Given** Synthetic bundle and pack/index/manifest metadata in a temporary local provider. Configure provider to fail one ordinary metadata entry before the marker, then allow subsequent writes.
- **When** First call commit and receive the injected error; attempt `read_committed_manifest`; retry same immutable bundle/commit ID with provider healthy.
- **Then** First call errors; `COMMITTED` is absent and read returns `IncompleteCommit` (not an empty backup); retry writes marker only after all required entries and then returns a readable manifest/index. Assert exact metadata-call order and no marker after injected failure.
- **Cleanup** Remove unique temp provider root; no remote storage or credentials.
- **Implementation** Add a fail-once wrapper around the existing test provider in `state-agent/crates/noland-storage/src/commit.rs` tests. Keep the real commit/read functions under test. Proposed invocation: `cargo test --locked --manifest-path state-agent/Cargo.toml -p noland-storage incomplete_metadata`.

### RA-S01-F001-T005 Recover an unfinished upload after a real agent re-open

- **Plan** P1 / integration / restart and persisted-state contract / extend
- **Basis** R04 and B04. Existing `recover_preserves_unfinished_operations_as_interrupted` in `noland-state-agent/src/lib.rs` seeds a completed upload journal item but calls `recover` on the same `StateAgent`.
- **Given** Existing isolated agent fixture with synthetic backup operation, one completed pack upload journal item, and progress. Persist it, drop the agent, then boot a new `StateAgent` on the same isolated root.
- **When** Call `recover` on the reopened agent and read operation/progress/journal.
- **Then** State is `INTERRUPTED`; resume mode remains `UPLOAD_JOURNAL`; retry is available; completed item and `uploading` progress/completed units survive reopen. This assertion is limited to recovery metadata; it does not claim a full backup re-upload.
- **Cleanup** Drop reopened agent and remove the unique isolated root.
- **Implementation** Extend the named test in `state-agent/crates/noland-state-agent/src/lib.rs` with a drop/reboot boundary, using existing `AgentConfig::isolated` and DB fixture. Proposed invocation: `cargo test --locked --manifest-path state-agent/Cargo.toml -p noland-state-agent recover_preserves_unfinished_operations_as_interrupted`.

## Open questions

- GAP-003 — provider-specific durability after power loss and marker success with lost acknowledgement.
- GAP-001 — trace desktop/RPC caller, restore fidelity, deletion, locks, migration, and all other backup paths; do not infer these from this feature.
