# BE-S02-F001 Select a cached KVM offer with valid storage

## Evidence

- Section: [BE-S02 · Rental approval and provisioning](README.md).
- `src-tauri/src/commands/mod.rs:2127-2231`: KVM search ranks and filters provider offers, pages them, and replaces `AppContext::offer_cache` with the displayed page.
- `src-tauri/src/commands/mod.rs:2427-2470`: `select_offer` resolves the candidate against that cache, requires the normal-rental backend, checks storage, then persists the selected offer and storage.
- `src-tauri/src/commands/mod.rs:2320-2361`: current preference predicate used by search.
- `src-tauri/src/services/runtime_backend.rs:21-28, 94-128`: Docker is rejected by the normal Play rental path; existing tests prove the backend helper rule.
- `src-tauri/src/services/app_context.rs:215-233`: state updates save before publishing the new in-memory state.
- `src/store/appStore.ts:1448-1463` and `src/lib/backend.ts:184-189`: store-to-IPC payload is `{candidateKey, storageGb}`.
- `src-tauri/src/main.rs:597-606`: `search_offers`, `select_offer`, and `start_play_flow` are registered.
- Existing backend predicate tests are summarized in [BASELINE](../../BASELINE.md). There is no inspected command-level assertion for `select_offer`.

## Behavior

- **Observed R01:** storage below 30 GB is rejected. Storage above `min(offer.available_storage_gb, 10000)` is rejected.
- **Observed R02:** selection must resolve to exactly one cached row. A supplied candidate key must match, and an optional offer ID further constrains it. A missing/ambiguous row returns NotFound.
- **Observed R03:** the standard selection path calls `require_new_rental`; Docker offers cannot proceed through ordinary Play.
- **Observed R04:** success persists the selected offer, storage preference, `ServerSelected` orchestration state, and clears `last_error`.
- **Observed R05:** normal search caches only the page returned to the UI. Search filtering applies current preferences before caching.
- **Open contract:** preference changes do not visibly invalidate `offer_cache`, and `select_offer` does not rerun the preference predicate. Whether an offer from an earlier search remains selectable is unresolved (GAP-007).

## Coverage

| ID | Model | Coverage | Cases |
| --- | --- | --- | --- |
| B01 | Boundary values | 30 GB floor, capacity maximum, and 10,000 GB hard cap; invalid input leaves persisted selection unchanged | T001 |
| B02 | Equivalence partitions | Current cached key, key/ID mismatch, absent key, and duplicate matching rows | T002 |
| B03 | Decision table | KVM allowed through normal Play; Docker refused before state mutation or provider work | T003 |
| B04 | State/data integrity | Valid selection persists exact offer/storage and expected orchestration state | T004 |
| B05 | Stale state / unresolved contract | Preferences changed after search while old offer remains cached | T005 / GAP-007 |

Not applicable at this command boundary: remote provisioning, provider retries, backup/restore, streaming hardware, and account recovery; these have separate feature owners.

## Tests

### BE-S02-F001-T001 Enforce the minimum and selected-offer storage ceiling

- **Plan** P2 / contract / boundary-value parameter family / new
- **Basis** R01 and B01. Observed in `commands::select_offer`; no native command assertion was found.
- **Given** A unique cached KVM offer in each row; `available_storage_gb` and requested `storageGb` are literal GB values.
- **When** Invoke `select_offer` for each row, with tuple order `(requested storage GB, offer available storage GB)`: `V01 (29,80)`, `V02 (30,80)`, `V03 (31,31)`, `V04 (30,29)`, `V05 (80,80)`, `V06 (81,80)`, `V07 (10000,12000)`, `V08 (10001,12000)`.
- **Then** Results are `error, success, success, error, success, error, success, error`, respectively. Each error leaves the saved selection and storage unchanged; each success saves the exact requested integer and selected offer. This catches accepting the global floor when the offer cannot provide it and failing to apply the 10,000 GB cap.
- **Cleanup** Remove the temporary state file/directory and drop the isolated context.
- **Implementation** Add a focused Rust test beside `select_offer` in `src-tauri/src/commands/mod.rs`, using synthetic `OfferCandidate` values and a temporary `JsonStateStore`. Confirm the existing Tauri test/runtime supports constructing `State<AppContext>`; no live provider is needed. Proposed runner: `cargo test --locked --manifest-path src-tauri/Cargo.toml select_offer`.

### BE-S02-F001-T002 Reject a selection not uniquely present in the current offer page

- **Plan** P1 / contract / equivalence partition and negative decision / new
- **Basis** R02 and B02. Observed in `select_offer`, which filters the in-memory page cache and requires exactly one result.
- **Given** Synthetic cache rows for candidate `vast:kvm:42:on-demand`/offer 42 and a second row with a distinct key; run four isolated inputs: `V01` exact key, `V02` exact key plus wrong ID 43, `V03` absent key, and `V04` two rows with the same matching key.
- **When** Invoke `select_offer` with the corresponding `candidate_key` and optional `offer_id`.
- **Then** Only the unique exact match succeeds and persists offer 42. The other three return NotFound and leave selection/storage unchanged; no provider-create endpoint is contacted.
- **Cleanup** Dispose of the temporary state/context.
- **Implementation** Add to the focused Rust command test module with a fake offer cache. Keep provider HTTP unreachable so an unexpected paid request fails immediately. Proposed runner: `cargo test --locked --manifest-path src-tauri/Cargo.toml select_offer`.

### BE-S02-F001-T003 Reject a Docker candidate during normal offer selection

- **Plan** P0 / contract / negative decision-table row / new
- **Basis** R03 and B03. `select_offer` calls `runtime_backend::require_new_rental`; its existing unit test only proves the helper, not the command's state effects.
- **Given** A unique cached Docker offer and otherwise valid storage.
- **When** Invoke `select_offer` with the Docker candidate key and valid storage.
- **Then** Selection returns an error before changing persisted selected offer/storage or reaching `create_instance`; assert zero provider PUTs. The existing `runtime_backend` test separately proves the normal-rental helper rejects Docker, but the full `start_play_flow` command gate still needs the offline harness in GAP-008. The Docker-only quote/rent route remains separate.
- **Cleanup** Drop the context and local HTTP fixture.
- **Implementation** Extend the command-level fixture in `src-tauri/src/commands/mod.rs`; use an unreachable or loopback-counted provider endpoint. Do not infer safety from `runtime_backend`'s helper test alone. Proposed runner: `cargo test --locked --manifest-path src-tauri/Cargo.toml select_offer`.

### BE-S02-F001-T004 Persist a valid KVM selection before Play starts

- **Plan** P1 / contract / state transition / new
- **Basis** R04 and B04. Observed through `select_offer` and `AppContext::update_state`.
- **Given** Default persisted state, a unique cached KVM offer 42 with capacity 80 GB, valid storage 50 GB, and a prior `last_error`.
- **When** Invoke `select_offer` and reload state from the same `JsonStateStore`.
- **Then** Both returned and reloaded states contain offer 42 and storage 50, orchestration state `ServerSelected`, and no `last_error`; credentials and unrelated preferences are unchanged. `start_play_flow` is not part of this persistence assertion.
- **Cleanup** Remove the temporary state file/directory.
- **Implementation** Add a Rust command test using a temporary `JsonStateStore`; compare explicit fields rather than serializing the whole default state. Proposed runner: `cargo test --locked --manifest-path src-tauri/Cargo.toml select_offer`.

### BE-S02-F001-T005 Resolve whether cached KVM offers expire on preference changes

- **Plan** P1 / contract / stale-state characterization / blocked
- **Basis** R05 and B05. `update_server_preferences` writes new preferences but the inspected code does not invalidate `offer_cache`; `select_offer` does not rerun the filter. Desired acceptance policy is not established (GAP-007).
- **Given** A cached KVM offer accepted under max price $0.50/hour; update preferences to max $0.10/hour without a new search.
- **When** Attempt to select the cached offer at the same storage amount.
- **Then** Do not encode either success or rejection as product truth until GAP-007 is decided. Record the current observed result as characterization only; after the decision, require either rejection before persistence/provider work or explicitly approved stale-page semantics.
- **Cleanup** Restore the isolated state and discard the cache.
- **Implementation** Hold this expectation blocked. Add the post-decision case to the focused `commands` Rust tests; no provider request is permitted in the test.

## Open questions

- GAP-007 — Decide whether changing search preferences invalidates previously returned KVM offers or whether a stale cached offer may still be selected.
- GAP-008 — Confirm an offline Tauri command harness for `AppHandle`/`State`; pure helper coverage is not a substitute for command side-effect assertions.
