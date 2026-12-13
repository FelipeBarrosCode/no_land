# BE-S02-F002 Authorize a Docker rental from a current quote

## Evidence

- Section: [BE-S02 · Rental approval and provisioning](README.md).
- `src-tauri/src/services/docker_test_rental.rs:32-36,73-90,137-180,183-236`: market/quote TTLs, account+preferences binding, independent approvals, one-use consumption, and bounded quote cache.
- `src-tauri/src/services/docker_test_rental.rs:247-349`: market cache, Docker template resolution, offer pricing, country availability, and page output.
- `src-tauri/src/services/docker_test_rental.rs:351-407,414-483`: current market and exact offer checks before quote insertion; estimated hourly cost is rounded up to integer micro-USD.
- `src-tauri/src/services/docker_test_rental.rs:518-633`: rent admission, quote consumption, SSH public-key sync, fresh template/offer/price checks, durable create intent, provider submission, and Docker allocation recording.
- `src-tauri/src/commands/mod.rs:2233-2265,2297-2318`: registered quote/rent command receivers; rental returns its confirmed instance ID even if subsequent setup admission cannot start.
- `src-tauri/src/services/vast_api.rs:1751-1911`: existing loopback test exercises market paging and exact custom-storage quote.
- Existing quote-cache and pricing assertions are listed in [BASELINE](../../BASELINE.md).

## Behavior

- **Observed R01:** market results bind to provider-account fingerprint and all server preferences; market and quote entries are fresh for 180 seconds.
- **Observed R02:** quote requests must name the current market, listed candidate, and a storage amount within the template minimum and offer capacity/hard maximum. The native service re-fetches the exact offer and rejects substitution.
- **Observed R03:** quoted price is `ceil(max(hourly_price, compute + storage) * 1,000,000)`; current price may not exceed the approved amount.
- **Observed R04:** quote IDs are independent, candidate/account/preferences-bound, bounded by `MAX_QUOTES`, and consumed once. A market refresh does not itself authorize a new quote.
- **Observed R05:** rent is rejected while another rental/instance operation or quit cleanup is active, and while a previous provider create remains unresolved. Those admission checks happen before quote consumption.
- **Observed R06:** before the paid request, rent syncs the public key, re-resolves the saved Docker template, re-fetches the exact candidate and price, and saves a `ProviderCreationAttempt`.
- **Observed R07:** after provider acceptance, Docker allocation metadata is recorded and the registered command attempts to start the resumable provisioning job. Setup-start failure does not convert a confirmed paid rental into a retryable rental request.

## Coverage

| ID | Model | Coverage | Cases |
| --- | --- | --- | --- |
| B01 | State/data integrity | Quote binding, uniqueness, one-use, expiry, and eviction | T001 |
| B02 | Boundary and pricing | Storage floor/cap and full hourly estimate, including ceiling and max-price rejection | T002 |
| B03 | Failure-point matrix | Expired, replayed, wrong-account, wrong-candidate, or preference-stale approval produces zero paid PUTs | T003 |
| B04 | Concurrency/admission | Busy orchestration or active instance action rejects before quote consumption | T004 |

Not applicable: ordinary KVM selection and KVM Play are covered by F001/F004; UI stale-response behavior is covered by [FE-S01-F002](../../frontend/FE-S01-select-and-rent/FE-S01-F002-confirm-only-a-current-docker-quote.md).

## Tests

### BE-S02-F002-T001 Preserve quote binding, independent responses, and one-use semantics

- **Plan** P0 / unit / state partition and replay / reuse
- **Basis** R01/R04 and B01. Existing Rust assertion: `docker_test_rental.rs::quotes_are_independent_one_use_and_bound_to_account_candidate_and_all_preferences`.
- **Given** The existing synthetic `PersistedAppState`, two quotes for the same offer at 175 GB and 80 GB, then a refreshed market; vary account, one preference, candidate key, consumed quote ID, and exact matching binding.
- **When** Call `DockerTestCache::take_quote` for each variation.
- **Then** Wrong market/candidate/account/preferences and replay fail; the matching 175 GB and 80 GB quotes remain independent and each can be consumed once. The response preserves exact `quoteId`, `storageGb`, and approved price.
- **Cleanup** None; cache is in-memory.
- **Implementation** Reuse the existing unit test in `src-tauri/src/services/docker_test_rental.rs`; do not add a duplicate cache test. Proposed runner: `cargo test --locked --manifest-path src-tauri/Cargo.toml quotes_are_independent_one_use`.

### BE-S02-F002-T002 Reject an invalid storage amount or a quote above the full hourly ceiling

- **Plan** P0 / unit / boundary-value and derived-price check / reuse
- **Basis** R02/R03 and B02. Existing Rust assertion: `docker_test_rental.rs::quote_checks_exact_storage_limits_and_full_hourly_estimate`.
- **Given** The existing synthetic 200 GB offer, 32 GB template minimum, compute price $0.150/hour, storage price $0.010/hour, and max-price preference.
- **When** Evaluate the existing rows for 31/32/175/200/201/10,000/10,001 GB and a $0.15/$0.17 maximum.
- **Then** Preserve the existing literal assertions: 31 and 201 (or 10,001 at the hard cap) are rejected; 32, 175 and 200 are accepted where eligible; full estimate is 160,000 micro-USD and a $0.15 limit rejects it while $0.17 permits it. The approved default storage is unchanged.
- **Cleanup** None; pricing helper is pure.
- **Implementation** Reuse the existing Rust test. Proposed runner: `cargo test --locked --manifest-path src-tauri/Cargo.toml quote_checks_exact_storage_limits`.

### BE-S02-F002-T003 Make every stale or replayed quote fail before provider creation

- **Plan** P0 / integration / failure-point and contract matrix / new
- **Basis** R01/R04/R05/R06 and B03. Existing tests cover quote-cache rejection and provider payload separately, but no `rent` assertion proves zero paid PUT for a rejected approval.
- **Given** A fresh synthetic Docker market and loopback Vast server; run isolated rows `V01` expired quote, `V02` consumed quote replay, `V03` wrong candidate, `V04` changed account, and `V05` changed preference. Configure local-only state/provider fixtures so the test never reaches a real account.
- **When** Invoke `docker_test_rental::rent` with the row's quote UUID and candidate key.
- **Then** Every row errors before `PUT /api/v0/asks/{offer_id}/`; assert zero PUTs and unchanged `pending_provider_creation`. For pre-admission failures, the quote remains unconsumed only when the failure occurs before `take_quote`; after quote validation, do not assert restoration unless the implementation guarantees it.
- **Cleanup** Stop the loopback server, remove synthetic key/state files, and drop the context.
- **Implementation** Add an integration-style Rust test in `src-tauri/src/services/docker_test_rental.rs`, reusing the existing `AppContext`/`JsonStateStore` and loopback pattern in `vast_api.rs`. Count requests explicitly. Proposed runner: `cargo test --locked --manifest-path src-tauri/Cargo.toml rent_rejects_stale_or_replayed_quote`.

### BE-S02-F002-T004 Reject a competing operation before consuming the Docker quote

- **Plan** P1 / unit / lock-contention ordering / new
- **Basis** R05 and B04. `rent` obtains `orchestration_guard.try_lock()` and calls `ensure_actions_idle()` before `take_quote`.
- **Given** A valid unexpired quote bound to the current synthetic account/preferences; hold the orchestration guard for row V01, and register a conflicting instance action for row V02.
- **When** Attempt the rental, then release the blocker and inspect/consume the same quote from the test cache.
- **Then** Both attempts fail before provider PUT; after releasing the blocker the quote remains available exactly once. Assert no mutation to pending-create state.
- **Cleanup** Release the held guard/action reservation and remove temporary state even on assertion failure.
- **Implementation** Add a focused Rust test beside `rent`; use test-local guard/action fixtures and an unreachable provider endpoint. Proposed runner: `cargo test --locked --manifest-path src-tauri/Cargo.toml rent_rejects_competing_operation`.

## Open questions

- GAP-008 — Confirm the local Tauri/provider test harness needed for end-to-end admission and allocation tests; the pure cache/pricing cases remain independently actionable.
