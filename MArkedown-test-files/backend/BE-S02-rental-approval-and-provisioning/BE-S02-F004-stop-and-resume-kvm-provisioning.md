# BE-S02-F004 Stop and resume KVM provisioning

## Evidence

- Section: [BE-S02 · Rental approval and provisioning](README.md).
- `src-tauri/src/commands/mod.rs:2473-2519`: local environment preflight, pending Docker/KVM gates, active-stream stop, start command and safe-stage stop command.
- `src-tauri/src/services/orchestration.rs:261-497`: serialized request admission, queue/replacement cancellation, health check, background worker, completion cleanup, and stop flag.
- `src-tauri/src/services/orchestration.rs:604-934`: selected offer validation for approved rentals, pending-create recovery, SSH/provider create, binding the allocated target, persisted instance record and first checkpoints.
- `src-tauri/src/services/orchestration.rs:1725-1899,3599-3710`: explicit existing-instance resume and resume-step selection from persisted checkpoints.
- `src-tauri/src/services/orchestration.rs:4077-4092`: target binding and cancellation boundary.
- `src-tauri/src/main.rs:461-465`: startup calls `resume_if_needed`; that routine normalizes completed/pairing state and restores WireGuard, not a blanket rerun of every unfinished provisioning job.
- Existing `orchestration.rs` tests check future-size constraints only; no asynchronous start/stop journey test was found ([BASELINE](../../BASELINE.md)).

## Behavior

- **Observed R01:** ordinary KVM Play starts through a preflight command, then `request_start` reserves the orchestration guard and runs local health checks before spawning background work.
- **Observed R02:** if orchestration is already active, ordinary selected/existing-instance requests may replace the single pending request and set cancellation; an `ApprovedRental` request is rejected rather than queued.
- **Observed R03:** stop-after-current-stage sets the cancellation flag and emits a non-error progress transition. Pipeline code checks the flag at boundaries; the current awaited operation is not necessarily interrupted.
- **Observed R04:** once a provider create returns, the attempt callback checkpoints the confirmed ID. The instance is then bound to the provisioning target and persisted with server step markers; failures after charge must be recovered from the provider attempt, not by creating a second rental.
- **Observed R05:** explicit resume reloads state from disk, hydrates only the requested server record, restores its setup stage, then starts existing-instance orchestration unless interactive post-WireGuard setup is already in progress.
- **Observed R06:** `determine_resume_step` is a priority-ordered mapping over persisted checkpoint flags. Startup `resume_if_needed` has narrower behavior and is not equivalent to explicit resume.

## Coverage

| ID | Model | Coverage | Cases |
| --- | --- | --- | --- |
| B01 | State transition / concurrency | Active flow plus selected, existing, and approved-rental requests; queue and cancellation behavior | T001 |
| B02 | Cancellation boundary | Stop requested during a held stage; current step settles, next step is forbidden | T002 |
| B03 | Restart/state transition | Checkpoint combinations map to the correct explicit resume stage; unrelated instance record is untouched | T003 |

Not applicable: provider request response semantics are covered by F003; Docker job actions have a separate state machine in F005; detailed WireGuard/pairing/streaming stages remain pending under GAP-001.

## Tests

### BE-S02-F004-T001 Serialize starts and never queue an approved paid request

- **Plan** P0 / integration / concurrency decision table / new
- **Basis** R01/R02 and B01. Observed in `OrchestrationService::request_start`; no request-admission test was found.
- **Given** A controlled app/context with an active orchestration guard and provisioning target 42. Exercise `V01` ordinary selected-offer request, `V02` existing-instance request 43, and `V03` `ApprovedRental`.
- **When** Submit each request while the active flow is held, then release the held flow through a deterministic barrier.
- **Then** Ordinary requests set one pending replacement and request cancellation; a paid approved-rental request returns an error and is never queued. Assert the pending slot, cancellation flag, guard/target cleanup, and that no second create starts before the first worker releases its guard.
- **Cleanup** Release barriers and clear the pending request/guard.
- **Implementation** Add a Rust test in `src-tauri/src/services/orchestration.rs` using a Tauri test app only if it can construct `AppHandle` without launching the desktop. If not, isolate the admission state assertions in an existing unit-test scope and record the missing end-to-end seam. Proposed runner: `cargo test --locked --manifest-path src-tauri/Cargo.toml request_start`.

### BE-S02-F004-T002 Finish the current KVM stage, then stop before the next stage

- **Plan** P1 / unit / controlled-order concurrency / new
- **Basis** R03 and B02. `request_stop_after_current_stage` sets `cancel_requested`; stage boundaries call `ensure_not_cancelled`.
- **Given** A fake current stage blocked on a one-shot barrier and an untouched next-stage counter.
- **When** Request stop while the current stage is held, release the stage successfully, and let orchestration reach its next cancellation boundary.
- **Then** The in-flight stage's own completion is observed; the flow returns Cancelled before the next stage begins; next-stage/provider-call count is zero; no error transition is emitted; the target/guard is eventually released. The stop request is idempotent with respect to the boolean flag.
- **Cleanup** Release all channels and clear cancellation/guard state.
- **Implementation** Add an async unit test with oneshot barriers beside orchestration cancellation helpers. Do not use sleeps or a live SSH process. Proposed runner: `cargo test --locked --manifest-path src-tauri/Cargo.toml stop_after_current_stage`.

### BE-S02-F004-T003 Resume only the requested KVM rental from its persisted checkpoint

- **Plan** P1 / unit / state-transition table and instance isolation / new
- **Basis** R05/R06 and B03. `determine_resume_step` has no inspected assertion; command resume reloads from disk and selects the matching `instance_id`.
- **Given** Synthetic checkpoint rows `V01` no steps, `V02` instance created, `V03` instance ready, `V04` SSH connected, `V05` NVIDIA configured, `V06` Sunshine configured, `V07` WireGuard configured, `V08` awaiting pair PIN, `V09` pairing complete, and `V10` post-provision complete. Include an unrelated server record with distinct ID 43.
- **When** Evaluate `determine_resume_step` for each row; separately reload/resume instance 42 from state containing both records.
- **Then** Each row maps to the exact observed stage/message priority; the explicit command hydrates ID 42's machine/offer/SSH/WireGuard state without copying ID 43 fields. If post-WireGuard interactive work is already active for 42, it returns without spawning a duplicate existing-instance orchestration.
- **Cleanup** Remove temporary state and any synthetic configuration paths.
- **Implementation** Add table-driven Rust unit tests next to `determine_resume_step` and a local state test for the command's hydration helper. Any test needing `AppHandle` is contingent on GAP-008. Proposed runner: `cargo test --locked --manifest-path src-tauri/Cargo.toml determine_resume_step`.

## Open questions

- GAP-008 — The repository has no inspected harness for app-managed orchestration, SSH, and background worker ordering. Continue pure state and service tests; do not claim a full KVM provisioning e2e without an offline seam.
