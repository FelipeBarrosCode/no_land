# BE-S01-F001 Destroy only after a safe stop and provider confirmation

## Evidence

- Section: [BE-S01 · Safe instance lifecycle](README.md).
- UI/store: `src/store/appStore.ts:2837-2861`, `destroyInstance`; IPC adapter `src/lib/backend.ts:1093-1095`.
- Tauri command: `src-tauri/src/commands/mod.rs:5764-5782`, `destroy_instance`.
- Reservation and effect: `src-tauri/src/services/instance_lifecycle.rs:765-890`, `reserve_destroy`, `destroy_instance`.
- Provisioning target/cancellation and completion cleanup: `src-tauri/src/services/orchestration.rs:292-350,416-455`.
- Provider request/acknowledgement: `src-tauri/src/services/vast_api.rs:719-749,1484`; existing predicate test at `2419-2444`.
- Quit caller: `src-tauri/src/services/app_exit.rs:169-259`; destroy-all behavior is not the same feature expectation and remains partly pending.
- Existing evidence: `src-tauri/src/services/instance_lifecycle.rs` reservation tests; `scripts/manual-destroy.test.mjs`; relevant assertions are detailed in [BASELINE](../../BASELINE.md).

## Behavior

- **Observed R01:** target ID 0 is invalid. A per-instance destroy reservation blocks new actions and rejects duplicate destruction; it is distinct from the old action guard.
- **Observed R02:** if the same target is currently provisioning, reserve sets `cancel_requested`, drops pending starts, and waits up to 180 seconds for that target's provisioning ID to clear. Timeout returns a safe-stop error before the provider DELETE call.
- **Observed R03:** unrelated target destruction does not wait for the other provisioning ID; a queued start for the exact destroy target is removed.
- **Observed R04:** lifecycle destroy compares the expected provider key to current state, rejects an empty key, and sends DELETE only after those checks.
- **Observed R05:** only positive terminal acknowledgement is confirmed (`200 success:true` or `204`; not `202`, missing success, or false success). Provider failure returns before teardown and local state mutation.
- **Observed R06:** after confirmed DELETE, teardown runs, then local state reconciliation is scoped to the original provider key and instance ID; same config paths referenced by other records are not removed.
- **Caller behavior:** store clears `destroyingInstanceId` in `finally` and removes the selected rental only on successful IPC. Progress overlays are not replaced.
- **Specified behavior:** README says destroy attempts backup when configured, while explicit “Destroy without backup” skips it. This feature covers only the no-backup explicit destroy path. Do not infer backup policy for the other routes without tracing each caller.
- **State/effects:** provider DELETE is destructive and irreversible; tests must use a local fake server and synthetic state, never real credentials/rentals.

## Coverage

| ID | Model | Coverage | Cases |
| --- | --- | --- | --- |
| B01 | State transitions / reservation | acquire, duplicate, conflicting action, release, unrelated target | T001 |
| B02 | Equivalence partitions / response decision table | positive terminal response vs false/missing/accepted-only response | T002 |
| B03 | Timeout and failure boundary | target remains provisioning through safe-stop deadline; no DELETE; reservation release | T003 |
| B04 | Target isolation / concurrency | target 43 destroy while target 42 provisions; exact pending-start behavior | T004 |
| B05 | Error recovery | provider error after reservation; no teardown/state loss; safe retry | T005 |
| B06 | Contract, data integrity, account isolation | provider ack then selected-target cleanup; account switch during request | T006/T007 |

Nonapplicable to this feature: storage-capacity partitions, backup restoration itself, audio/video quality, localization, and hardware behavior. The timeout's exact scheduling race requires deterministic clock support or remains blocked (GAP-002).

## Tests

### BE-S01-F001-T001 Keep the destroy reservation while the prior target action drains

- **Plan** P1 / unit / state-transition and admission / reuse
- **Basis** R01 and B01. Existing embedded tests `confirmed_destroy_reserves_a_busy_target_without_releasing_its_action` and `cloud_deletion_overlaps_compatible_actions_in_either_order` in `src-tauri/src/services/instance_lifecycle.rs`.
- **Given** Target 42 has an exclusive action; then acquire a destroy reservation for 42. Also exercise cloud-deletion/stream/workspace compatibility in both acquisition orders using the existing test rows.
- **When** Attempt duplicate destroy and new actions while the prior action ends; release the destroy reservation and retry admission.
- **Then** Duplicate destroy fails; target remains blocked by destroy reservation after the original action is removed; ID 43 remains independent; releasing destroy admits 42. Existing compatibility test continues to reject destroy during cloud deletion.
- **Cleanup** Existing in-memory reservation map is dropped; use unique state if this test is extended.
- **Implementation** Reuse the embedded Rust tests; no additional copy of the same predicate. Proposed focused invocation: `cargo test --locked --manifest-path src-tauri/Cargo.toml instance_lifecycle`.

### BE-S01-F001-T002 Count only a positive terminal provider response as deletion confirmation

- **Plan** P1 / unit / decision table / reuse
- **Basis** R05 and B02. Existing `destruction_requires_a_positive_terminal_provider_acknowledgement` in `src-tauri/src/services/vast_api.rs`.
- **Given** Existing status/body rows: `200 + {"success":true}`, `204 + null`, `200 + {"success":false}`, `200 + {}`, and `202 + {"success":true}`.
- **When** Call `provider_delete_confirmed(status, body)` for each row.
- **Then** Results are `true, true, false, false, false`; HTTP acceptance without terminal success must not authorize local cleanup.
- **Cleanup** None; pure predicate.
- **Implementation** Reuse the named helper test. Proposed focused invocation: `cargo test --locked --manifest-path src-tauri/Cargo.toml destruction_requires_a_positive_terminal_provider_acknowledgement`.

### BE-S01-F001-T003 Do not send DELETE when same-target provisioning misses the safe-stop deadline

- **Plan** P0 / integration / deadline and no-side-effect boundary / blocked
- **Basis** R02 and B03. Observed `reserve_destroy` uses a 180-second timeout and returns before `destroy_instance`; no verified virtual clock support exists (GAP-002).
- **Given** Synthetic target 42 is still marked provisioning; a local fake provider records DELETEs; initial persisted rental/state is present.
- **When** Advance a deterministic test clock through the observed 180-second wait while the provisioning target remains 42.
- **Then** Return the safe-stop timeout error; fake provider records zero DELETEs; persisted rental remains; no teardown runs; a later safe retry can reserve after the active target clears. Do not assert behavior at the exact scheduler deadline until its ordering is specified.
- **Cleanup** Release any test gate/reservation, stop loopback server, and remove unique temporary state.
- **Implementation** Blocked until GAP-002 is resolved. `src-tauri/Cargo.toml` currently lacks verified Tokio `test-util`; do not add a real 180-second sleep and do not claim the test is runnable.

### BE-S01-F001-T004 Destroying an unrelated rental does not cancel current provisioning

- **Plan** P0 / integration / target-isolation decision / new
- **Basis** R02/R03 and B04. Observed same-target predicate in `reserve_destroy`; no runtime assertion joins it to provider DELETE.
- **Given** App context has provisioning target 42, orchestration active, `cancel_requested=false`, and a synthetic account. ID 43 exists. A loopback provider returns a terminal success for DELETE.
- **When** Reserve and destroy ID 43 while provisioning remains on 42.
- **Then** Exactly one DELETE targets 43; no wait for 42 is required; `cancel_requested` stays false; provisioning target stays 42; no state for 42 is cleared.
- **Cleanup** Drop reservation/context, stop fake HTTP server, and remove temporary state.
- **Implementation** Add a Rust service-level test with temporary `JsonStateStore`, unique IDs, and loopback-only HTTP server at the configured fake base URL. Proposed focused invocation: `cargo test --locked --manifest-path src-tauri/Cargo.toml unrelated_rental`.

### BE-S01-F001-T005 Provider failure after reservation leaves local state intact and allows retry

- **Plan** P0 / integration / dependency failure and recovery / new
- **Basis** R04/R05 and B05. Observed `destroy_instance` awaits provider DELETE before teardown/local update; no service-level failure test was found.
- **Given** Synthetic target 42 and matching provider key; provider responds with `200 {"success":false}` or a server error. Teardown future sets a test flag only if polled.
- **When** Call service destroy with a valid reservation.
- **Then** Return an error; teardown flag remains false; rental/provisioning/WireGuard state remains unchanged; provider request count is one; reservation drops so a subsequent reservation attempt for 42 succeeds.
- **Cleanup** Drop any retry reservation, stop fake server, and remove the temporary state directory.
- **Implementation** Use the Batch 1 local `JsonStateStore` and HTTP fixture. Keep provider method real against loopback; do not substitute a fake that skips response parsing. Proposed focused invocation: `cargo test --locked --manifest-path src-tauri/Cargo.toml provider_failure`.

### BE-S01-F001-T006 Confirmed delete reconciles only the selected target

- **Plan** P0 / integration / contract and state integrity / new
- **Basis** R05/R06 and B06. Observed provider-before-teardown ordering and instance/account-scoped state mutation at `instance_lifecycle.rs:837-890`; existing `manual-destroy.test.mjs` checks source order only.
- **Given** Synthetic state contains active target 42, unrelated rental 43, target-specific provisioned record, and a loopback server prepared to return `204 No Content`.
- **When** Destroy 42 and observe request, teardown callback, and resulting persisted/in-memory state.
- **Then** One DELETE for 42 with the synthetic bearer; teardown begins only after 204; target 42's record/session state is cleared; rental 43 remains; no other account/state is removed; command returns success.
- **Cleanup** Use empty WireGuard path for this assertion, drop the reservation/context, stop local server, and remove temporary state.
- **Implementation** Extend the local lifecycle fixture. Keep OS tunnel teardown out of this test; add a separate isolated test only if that helper's contract is reviewed. Proposed focused invocation: `cargo test --locked --manifest-path src-tauri/Cargo.toml confirmed_delete`.

### BE-S01-F001-T007 Do not apply old-account local cleanup after credentials change in flight

- **Plan** P0 / integration / concurrency and account isolation / new
- **Basis** R04/R06 and B06. Observed a pre-request exact-key check and post-request latest-key guard; no barrier-controlled test was found.
- **Given** Target 42 belongs to synthetic key A; fake provider receives DELETE authorized with A and holds its response; state is changed to synthetic key B before provider returns 204.
- **When** Release the provider response and let destroy finish.
- **Then** Request used key A and target 42 exactly once; old-account local cleanup is skipped after the key changes; B's rental/state is unchanged; no key value is written to logs or test output.
- **Cleanup** Release barrier, drop guard/context, stop local server, and remove temporary state.
- **Implementation** Use the lifecycle fixture and a deferred loopback response. Assert only nonsecret synthetic labels/IDs in recorded data. Proposed focused invocation: `cargo test --locked --manifest-path src-tauri/Cargo.toml account_changes_during_destroy`.

## Open questions

- GAP-002 — safe-stop timeout needs deterministic virtual time; exact-deadline race is separate.
- GAP-005 — confirm every other destroy caller's backup policy and trace MCP/quit-all/automatic-stop callers.
- GAP-001 — additional lifecycle-related flows (pause, destroy-all, quit, backup-before-destroy) remain to be discovered.
