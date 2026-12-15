# BE-S02-F005 Run and resume Docker provisioning

## Evidence

- Section: [BE-S02 · Rental approval and provisioning](README.md).
- `src-tauri/src/commands/mod.rs:2267-2289,2297-2318`: Docker job command and post-rental start call.
- `src-tauri/src/services/docker_provisioning_jobs.rs:33-103,116-181`: action/status schema, account-fingerprinted per-instance journal, validation, restart-to-Interrupted conversion, and persistence.
- `src-tauri/src/services/docker_provisioning_jobs.rs:184-318`: status/stop/start/resume admission, operation-ID checks, locks, epoch, persisted job start, and background worker.
- `src-tauri/src/services/docker_provisioning_jobs.rs:321-357`: accepted rental remains an allocation if job admission fails; journal becomes retryable Failed.
- `src-tauri/src/services/docker_provisioning_jobs.rs:368-475`: authorization, safe stage boundaries, stage history, cancellation/error redaction, and terminal status.
- `src-tauri/src/services/docker_provisioning_jobs.rs:495-537`: lease release, interrupted worker detection, orchestration target reset, and queued KVM handoff.
- `src-tauri/src/services/docker_provisioning.rs:78-384,402-545`: Docker worker stages, rental/SSH checks, artifact setup, pairing, and cleanup. Remote effects are not yet exhaustively specified.
- Existing job test `v1_journal_without_compatibility_runtime_remains_readable` is summarized in [BASELINE](../../BASELINE.md).

## Behavior

- **Observed R01:** journal path is scoped by trimmed provider-key fingerprint and instance ID; the key itself is not stored. Version, instance ID, size, JSON shape, and status are checked; invalid/oversized journals are preserved and rejected.
- **Observed R02:** loading an active `Running`/`StopRequested` journal after the process no longer owns an active job changes it to `Interrupted`, increments revision, records a retryable error, and attempts an atomic save.
- **Observed R03:** `Status` does not start remote work. `Stop`/`Resume` require the exact current operation ID. Start is admitted only for a `NotStarted` job; resume creates a new operation and does not seed completed stages from historical success.
- **Observed R04:** a job leases the orchestration guard and exact rental target. Competing stream, orchestration, quit cleanup, destroying target, or active instance action blocks admission.
- **Observed R05:** `Run::stage` checks account authorization and stop/cancel/destroy boundaries before and after a stage. Remote mutating work is allowed to settle; completed stages are recorded only after work succeeds, and cancellation prevents the next stage.
- **Observed R06:** account credential change invalidates authorization; terminal journal errors redact Vast key and desktop password. A worker panic is recorded as Interrupted and can be explicitly resumed.
- **Observed R07:** after provider acceptance, setup admission failure is recorded as retryable `Failed` with instructions to resume that rental; it does not trigger a replacement paid request.
- **Observed R08:** successful Docker test provisioning stops its temporary relay; streaming is a separate path. Detailed artifact, SSH, and container behavior remains a broader feature queue (GAP-001/GAP-009).

## Coverage

| ID | Model | Coverage | Cases |
| --- | --- | --- | --- |
| B01 | Persistence/partition | Active, old-version, wrong-scope, corrupt and oversized journals | T001 |
| B02 | State transition/authorization | Operation ID, Start/Resume/Stop/Status and duplicate action matrix | T002 |
| B03 | Paid-rental recovery | Setup admission failure retains rental identity and exposes retryable same-rental resume | T003 |

Not applicable in this journal feature: quote arithmetic and paid provider-create semantics are in F002/F003; remote desktop/artifact stage guarantees require a separate offline remote executor (GAP-009).

## Tests

### BE-S02-F005-T001 Mark an abandoned active journal Interrupted without crossing account scope

- **Plan** P1 / integration / persistence partition and restart / extend
- **Basis** R01/R02 and B01. Existing `docker_provisioning_jobs.rs::v1_journal_without_compatibility_runtime_remains_readable` covers old successful journal decoding and a newly added stage name, not restart conversion or account isolation.
- **Given** Temporary app-data roots with `V01` an active Running journal for account A/instance 42; `V02` an active StopRequested journal; `V03` a terminal Succeeded journal; `V04` a journal whose embedded ID differs; `V05` malformed JSON; `V06` an oversized file; and `V07` account B attempting to open account A's journal path.
- **When** Load each job under the exact account/instance key; also load account A's file using account B's key.
- **Then** Active journals become Interrupted, revision increases once, and a retryable error is stored; terminal history remains unchanged. Wrong-scope, malformed, oversized, or account-B lookups do not overwrite account-A bytes or mutate app state.
- **Cleanup** Remove the temporary tree and any static job-map entries created by the test.
- **Implementation** Extend the embedded tests in `src-tauri/src/services/docker_provisioning_jobs.rs`; use unique temporary roots and a test-only way to isolate the module's static `JOBS` map. Proposed runner: `cargo test --locked --manifest-path src-tauri/Cargo.toml docker_provisioning_jobs`.

### BE-S02-F005-T002 Require the current operation ID for Stop and Resume

- **Plan** P1 / unit / state-transition decision table / new
- **Basis** R03/R04 and B02. `require_operation` is present but no assertion was found.
- **Given** A synthetic journal with operation ID `op-current`; rows are `V01` Status with no ID, `V02` Stop with `op-current`, `V03` Stop with an old/wrong ID, `V04` Resume with `op-current`, `V05` Resume with an old/wrong ID, and `V06` duplicate Start while active.
- **When** Apply the action to the in-memory job state.
- **Then** Status is read-only; exact Stop marks StopRequested only for an active job; wrong IDs return an error and leave revision/status unchanged; exact Resume on an inactive job starts a new operation with a fresh operation ID; an active job does not spawn a second worker. Duplicate Start is a no-op outside NotStarted.
- **Cleanup** Release test-local locks and remove the temporary journal.
- **Implementation** Add table-driven unit tests for `require_operation` and command admission. Use a Tauri mock app only for the branch that spawns work; keep pure invalid-ID rows independent. Proposed runner: `cargo test --locked --manifest-path src-tauri/Cargo.toml require_operation`.

### BE-S02-F005-T003 Keep an accepted Docker rental resumable when provisioning admission fails

- **Plan** P0 / integration / partial-effect recovery / new
- **Basis** R07 and B03. The command ignores setup-start failure after rental confirmation by design, while `after_rental` writes a retryable Failed journal when admission fails.
- **Given** A confirmed synthetic instance ID 81 and matching account key; force Docker job admission to fail by holding the orchestration guard before `after_rental` runs.
- **When** Call `after_rental` through the registered command path.
- **Then** Rental ID 81 remains returned/persisted and visible; no second provider PUT or destroy occurs; the journal is `Failed`, `retryable=true`, includes same-rental Resume guidance, and receives a new operation ID. A later Resume must target 81, not allocate another rental.
- **Cleanup** Release guard, remove journal/state files, and dispose of the local app fixture.
- **Implementation** Add an async Rust test in `docker_provisioning_jobs.rs` or the registered command test module with a local Tauri test app and temporary state. Confirm the harness before relying on `AppHandle`; no remote SSH is needed for the forced-admission-failure branch. Proposed runner: `cargo test --locked --manifest-path src-tauri/Cargo.toml after_rental`.

## Open questions

- GAP-009 — Docker worker stages invoke real SSH/process/artifact code and the inspected tests have no injectable remote executor. Add a deterministic local seam before claiming stage-by-stage remote success/failure coverage.
