# Implementation handoff

The following instruction applies to the implementation model:

> You are implementing tests for No Land. Read `MArkedown-test-files/README.md`, the relevant baseline, gaps, feature plans and linked source. Compare the current checkout with the recorded revision. Start with the first ready batch unless the user specifies a different scope. Work through all ready batches in dependency order. Reuse existing assertions, extend partial ones and create the missing tests. Preserve case IDs in names or adjacent comments. Use established project conventions and deterministic local doubles. Never target live accounts, paid machines, devices or user data. Do not change production behavior, install dependencies, weaken assertions or guess disputed requirements. If a test reveals a possible product defect, preserve the evidence and report it. If a seam, permission or dependency is missing, record the blocker and continue independent cases. Run the smallest safe relevant suites followed by feasible affected regression suites. For every ID report the test path, test name, command, actual outcome and any remaining blocker. Distinguish passed, failed, skipped, blocked, manual and unrun cases. Keep an implementation checkpoint so another session can resume.

## Ready queue

### Batch 1 — Backend lifecycle local fixture and destructive failure safety

- **Features:** [safe instance destruction](backend/BE-S01-safe-instance-lifecycle/BE-S01-F001-destroy-only-after-a-safe-stop-and-provider-confirmation.md).
- **Case IDs:** `BE-S01-F001-T004`, `BE-S01-F001-T005`.
- **Prerequisites:** Add a test-local `JsonStateStore` under a unique temporary root and a loopback-only scripted HTTP server for `VastApiClient`'s configurable base URL. Keep provider responses synthetic. Reuse the fixture for later backend lifecycle cases; ensure guards/temp roots are cleaned even on panic.
- **Target files:** proposed Rust unit-test module under `src-tauri/src/services/instance_lifecycle.rs`; optionally a narrowly scoped helper under an existing test-support module if one is discovered. Do not change production code.
- **Known runner:** proposed `cargo test --locked --manifest-path src-tauri/Cargo.toml instance_lifecycle`; CI's broader command is recorded in [BASELINE](BASELINE.md). Neither was run during planning.
- **Dependencies:** none on live Vast.ai, credentials, rental machines, or wall-clock sleeps.
- **Completion:** provider failure after reservation causes no teardown/local deletion and releases the reservation; destroying ID 43 while ID 42 provisions does not cancel or wait on ID 42, and sends exactly one DELETE for 43.

### Batch 2 — Backend acknowledgement, target-scoped cleanup, and account change

- **Features:** [safe instance destruction](backend/BE-S01-safe-instance-lifecycle/BE-S01-F001-destroy-only-after-a-safe-stop-and-provider-confirmation.md).
- **Case IDs:** `BE-S01-F001-T006`, `BE-S01-F001-T007`.
- **Prerequisites:** Batch 1's isolated state/provider fixture.
- **Target files:** same proposed lifecycle test module; preserve separate test names and case IDs.
- **Known runner:** proposed focused `cargo test --locked --manifest-path src-tauri/Cargo.toml instance_lifecycle`.
- **Dependencies:** synthetic 204 provider acknowledgement and a barrier-controlled loopback response; no physical WireGuard tunnel.
- **Completion:** local state changes only after positive DELETE confirmation; unrelated rentals/configuration remain; account-key change during an in-flight provider response suppresses stale-account local cleanup. Assert request count, bearer key, target ID, and teardown ordering.

### Batch 3 — Backup metadata failure and restart recovery

- **Features:** [durable backup publication](remote-agent/RA-S01-durable-backup/RA-S01-F001-publish-and-resume-a-durable-backup.md).
- **Case IDs:** `RA-S01-F001-T004`, `RA-S01-F001-T005`.
- **Prerequisites:** use existing synthetic `InventoryProvider`/capture fixtures; inspect their cleanup before extending. The existing writer keeps `COMMITTED` last.
- **Target files:** proposed extension to `state-agent/crates/noland-storage/src/commit.rs` tests and `state-agent/crates/noland-state-agent/src/lib.rs` recovery test.
- **Known runner:** proposed `cargo test --locked --manifest-path state-agent/Cargo.toml -p noland-storage commit` and `cargo test --locked --manifest-path state-agent/Cargo.toml -p noland-state-agent recover_preserves_unfinished_operations_as_interrupted`; CI's workspace command is in [BASELINE](BASELINE.md).
- **Dependencies:** local temporary files and injected provider failures only.
- **Completion:** an ordinary metadata failure leaves no visible committed manifest and retry publishes one; a close/boot recovery preserves the operation/journal and exposes the expected retry mode. Do not claim power-loss guarantees.

### Batch 4 — Frontend current-quote and storage boundaries

- **Features:** [storage validation](frontend/FE-S01-select-and-rent/FE-S01-F001-validate-requested-storage.md); [quote confirmation](frontend/FE-S01-select-and-rent/FE-S01-F002-confirm-only-a-current-docker-quote.md).
- **Case IDs:** `FE-S01-F001-T001`, `FE-S01-F001-T002`, `FE-S01-F002-T001`, `FE-S01-F002-T002`.
- **Prerequisites:** extend the existing `instance-controls.test.mjs` doubles; add deferred quote promises and deterministic effect cleanup. No React production changes.
- **Target files:** `scripts/instance-controls.test.mjs`; optionally a focused extension to `scripts/offer-loading.test.mjs` if the existing hook harness is the cleaner seam.
- **Known runner:** proposed `node --test scripts/instance-controls.test.mjs scripts/offer-loading.test.mjs`; full no-build command is `npm run test:scripts`.
- **Dependencies:** no sleeps or IPC/live backend.
- **Completion:** all 9 storage boundary and 11 capacity rows assert literal values; a 150 GB quote cannot rent after input changes to 151 GB while its replacement is pending; a late stale response never becomes current.

### Batch 5 — Provider create intent, ambiguity, and recovery

- **Features:** [paid provider creation](backend/BE-S02-rental-approval-and-provisioning/BE-S02-F003-preserve-and-recover-paid-creation.md).
- **Case IDs:** `BE-S02-F003-T001`, `BE-S02-F003-T002`, `BE-S02-F003-T003`, `BE-S02-F003-T004`.
- **Prerequisites:** temporary `JsonStateStore`, synthetic `AppContext`, loopback-only Vast HTTP server and counted request recorder. Keep all API keys/labels synthetic. Reuse the local provider fixture across this batch and Batch 6.
- **Target files:** `src-tauri/src/services/provider_creation.rs`; extend `src-tauri/src/services/vast_api.rs` loopback create test; `src-tauri/src/commands/feedback.rs` only if the command wrapper can use an offline Tauri test app.
- **Known runner:** proposed `cargo test --locked --manifest-path src-tauri/Cargo.toml provider_creation`; the extended create assertion can use `cargo test --locked --manifest-path src-tauri/Cargo.toml docker_create_reaches_exact_vast_endpoint`.
- **Dependencies:** no live provider, credentials, rental, or SSH machine. Use local fake state and HTTP only.
- **Completion:** a pending attempt is durable before PUT; changed approval sends zero PUTs; ambiguous/lost create responses retain the block; confirmed IDs survive failed detail hydration; recovery adopts only the unique matching allocation; explicit clear requires fresh confirmed absence.

### Batch 6 — Docker quote admission and no-paid-request failures

- **Features:** [Docker quote authorization](backend/BE-S02-rental-approval-and-provisioning/BE-S02-F002-authorize-a-docker-rental-from-a-current-quote.md).
- **Case IDs:** `BE-S02-F002-T003`, `BE-S02-F002-T004`.
- **Prerequisites:** reuse Batch 5's provider recorder and local `AppContext`; seed the native quote cache directly with synthetic approvals so no SSH binary/key generation is needed for rejection rows.
- **Target files:** proposed additions to `src-tauri/src/services/docker_test_rental.rs`.
- **Known runner:** proposed `cargo test --locked --manifest-path src-tauri/Cargo.toml rent_rejects_stale_or_replayed_quote` and `cargo test --locked --manifest-path src-tauri/Cargo.toml rent_rejects_competing_operation`.
- **Dependencies:** local in-memory quote/cache and lock/action fixtures; invalid approvals must fail before network or key setup.
- **Completion:** all five stale/replay/account/candidate/preference rows issue zero provider PUTs; orchestration/action contention does not consume the quote and is retryable after release.

### Batch 7 — Docker journal restart and operation-scoped actions

- **Features:** [Docker job resume](backend/BE-S02-rental-approval-and-provisioning/BE-S02-F005-run-and-resume-docker-provisioning.md).
- **Case IDs:** `BE-S02-F005-T001`, `BE-S02-F005-T002`, `BE-S02-F005-T003`.
- **Completed:** T001 and T002 passed in `services::docker_provisioning::jobs::tests` with unique temporary roots and scoped `JOBS` cleanup. T003 is blocked by GAP-008; the installed mock app uses `MockRuntime`, not the Wry `AppHandle` required by `after_rental`.
- **Target files:** `src-tauri/src/services/docker_provisioning_jobs.rs`; optionally the registered command test module for the forced admission-failure case.
- **Known runner:** `cargo test --locked --offline --target aarch64-apple-darwin --manifest-path src-tauri/Cargo.toml docker_provisioning::jobs::tests` (with the offline native-link environment in [RUN-LOG](appendices/RUN-LOG.md)).
- **Dependencies:** local filesystem only for journal cases; a managed mock app and held orchestration guard for post-rental admission.
- **Completion status:** active restart conversion, invalid/scoped journal preservation, and pure operation-ID guards pass. Confirmed-rental admission-failure behavior is not executed and remains blocked.

### Batch 8 — KVM selection and controlled stop/resume

- **Features:** [cached KVM selection](backend/BE-S02-rental-approval-and-provisioning/BE-S02-F001-select-only-a-current-kvm-offer.md); [KVM stop/resume](backend/BE-S02-rental-approval-and-provisioning/BE-S02-F004-stop-and-resume-kvm-provisioning.md).
- **Case IDs:** `BE-S02-F001-T001`, `BE-S02-F001-T002`, `BE-S02-F001-T003`, `BE-S02-F001-T004`, `BE-S02-F004-T001`, `BE-S02-F004-T002`, `BE-S02-F004-T003`.
- **Completed:** F001 T001–T004 and F004 T002–T003 passed. The selection tests use `tauri::test::mock_app()` with Cargo's existing `tauri/test` feature for managed `State<AppContext>`; these are direct function calls, not IPC/registered-handler tests. The Wry `AppHandle` admission case F004 T001 remains blocked by GAP-008.
- **Target files:** proposed command-level tests in `src-tauri/src/commands/mod.rs`; unit tests beside `determine_resume_step` and orchestration admission in `src-tauri/src/services/orchestration.rs`.
- **Known runners:** `cargo test --locked --offline --features tauri/test --target aarch64-apple-darwin --manifest-path src-tauri/Cargo.toml commands::select_offer_tests` and `cargo test --locked --offline --features tauri/test --target aarch64-apple-darwin --manifest-path src-tauri/Cargo.toml services::orchestration::tests` (offline native-link environment in [RUN-LOG](appendices/RUN-LOG.md)).
- **Dependencies:** local MockRuntime app, synthetic offers, and temporary state only; provider base URLs are restricted to closed loopback endpoints, and no provider request is made.
- **Completion status:** 8 storage rows, 4 cache-identity rows, Docker rejection, persisted KVM selection, the cancellation boundary, exact resume-state/messages, and requested-record hydration pass. Ordinary-vs-paid start admission and Wry worker/progress behavior remain unverified.

### Batch 9 — Protected onboarding state and restart

- **Features:** [protected state](backend/BE-S03-onboarding-credential-persistence/BE-S03-F002-protect-and-restore-onboarding-state.md).
- **Case IDs:** `BE-S03-F002-T001`, `BE-S03-F002-T002`.
- **Completed:** T001–T002 passed with unique temporary roots, synthetic credentials, a `MemorySecrets` backend, and fresh wrappers per simulated restart. Reused T003 also passed against the in-memory vault/write-failure doubles.
- **Target files:** extend the named tests in `src-tauri/src/services/state_secrets.rs`.
- **Known runner:** `cargo test --locked --offline --features tauri/test --target aarch64-apple-darwin --manifest-path src-tauri/Cargo.toml services::state_secrets::tests` (offline native-link environment in [RUN-LOG](appendices/RUN-LOG.md)).
- **Dependencies:** local filesystem and in-memory secrets only; no OS keychain access or Tauri app.
- **Completion status:** protected secret values remain absent from JSON, new wrappers restore exact credential fields and completion, and legacy credentials migrate/scrub across restart. Username is intentionally not a protected field and remains serialized.

### Batch 10 — Onboarding form and tutorial behavior

- **Features:** [form submission](frontend/FE-S02-onboarding-and-credentials/FE-S02-F001-submit-valid-onboarding-credentials.md); [tutorial navigation](frontend/FE-S02-onboarding-and-credentials/FE-S02-F002-navigate-the-onboarding-tutorial.md).
- **Case IDs:** `FE-S02-F001-T001`, `FE-S02-F001-T002`, `FE-S02-F001-T003`, `FE-S02-F002-T001`.
- **Completed:** all four families passed. Nine invalid rows, exact valid submit/busy guard, fake-adapter store rejection/retry, and tutorial navigation/reset are asserted.
- **Target files:** `scripts/onboarding.test.mjs`; reused validator evidence from `scripts/platform-credentials.test.mjs`.
- **Known runner:** `node --test scripts/onboarding.test.mjs scripts/platform-credentials.test.mjs` (18/18); `npm run test:scripts` (576 passed, one platform-specific skip).
- **Dependencies:** no browser, Tauri app, live provider, or wall-clock waits.
- **Boundary:** compiled TSX component/store harness with test-only UI/backend doubles; does not verify the real IPC adapter, native enrollment, secure-store composition, or desktop route.

### Batch 11 — Native onboarding validation and SSH-key enrollment

- **Features:** [native enrollment](backend/BE-S03-onboarding-credential-persistence/BE-S03-F001-enroll-credentials-and-managed-ssh-key.md).
- **Case IDs:** `BE-S03-F001-T001`, `BE-S03-F001-T002`.
- **Completed:** T001 and T002 passed. Seven invalid native payload rows and the valid 16-character key boundary pass; five Unix loopback service cases cover generation/repair/orphan cleanup, duplicate avoidance, and list failure.
- **Target files:** `src-tauri/src/commands/mod.rs`; `src-tauri/src/services/ssh_keys.rs`.
- **Known runners:** `cargo test --locked --offline --features tauri/test --target aarch64-apple-darwin --manifest-path src-tauri/Cargo.toml commands::onboarding_validation_tests`; `cargo test --locked --offline --features tauri/test --target aarch64-apple-darwin --manifest-path src-tauri/Cargo.toml services::ssh_keys::tests` (offline native-link environment in [RUN-LOG](appendices/RUN-LOG.md)).
- **Dependencies:** synthetic key material and local HTTP only; no command-level Tauri harness required for the pure validator and SSH service.
- **Boundary:** fake `ssh-keygen` is POSIX and the service test is Unix-gated; no OS keychain, actual provider, command side effects, or real credentials were used. T003 remains blocked on GAP-008; T004 remains blocked on GAP-011.

### Batch 12 — Pure network admission, profile, and scoring boundaries

- **Features:** [route admission](backend/BE-S04-network-transport-management/BE-S04-F001-admit-status-repair-and-route-preference.md); [automatic evaluation](backend/BE-S04-network-transport-management/BE-S04-F003-evaluate-paths-and-apply-automatic-selection.md); [host profile journal](remote-agent/RA-S02-network-agent-control/RA-S02-F002-journal-and-recover-connection-profiles.md); [control authentication](remote-agent/RA-S02-network-agent-control/RA-S02-F001-authenticate-control-and-constrain-rpc.md).
- **Case IDs:** `BE-S04-F001-T001`, `BE-S04-F003-T001`, `RA-S02-F001-T002`, `RA-S02-F002-T003`.
- **Prerequisites:** use pure backend admission helpers, synthetic HMAC secrets, unique temporary host-state directories, and `MemoryLinkController`; do not exercise a real tunnel, provider, vault, or clock-based wait.
- **Completed:** all four families passed. Admission fails closed; evaluator boundaries pass; six invalid auth rows reject; invalid host profiles preserve MTU/journal and MTU bounds pass.
- **Target files:** `src-tauri/src/commands/connection.rs` test module; `network-agent/tests/evaluation_contract.rs` public-contract test; `network-agent/src/remote_control.rs` and `network-agent/src/turn_manager.rs` test modules.
- **Known runners:** native admission uses the offline Tauri native-link environment in [RUN-LOG](appendices/RUN-LOG.md); `CARGO_NET_OFFLINE=true cargo test --locked --offline --manifest-path network-agent/Cargo.toml --test evaluation_contract preserves_runtime_threshold_freshness_availability_and_legacy_sample_boundaries`; `CARGO_NET_OFFLINE=true cargo test --locked --offline --manifest-path network-agent/Cargo.toml remote_control::tests`; `CARGO_NET_OFFLINE=true cargo test --locked --offline --manifest-path network-agent/Cargo.toml turn_manager::tests`.
- **Dependencies:** local-only values and temp files. Serialize or avoid process-global environment changes.
- **Runner adjustment:** standalone `network-contracts` test resolution needs uncached `syn 3.0.6` offline. No network fetch or lockfile edit was made; the evaluator is exercised through its public API with the network-agent lock.
- **Boundary:** no IPC, live provider/host/relay, OS vault, real interface mutation, or automatic-selection clock was used. FLOW-005 remains unverified; Batch 13 adds UI-only Connection settings coverage, not an end-to-end journey.

### Batch 13 — Connection-settings refresh and preference UI

- **Features:** [connection settings](frontend/FE-S03-connection-settings/FE-S03-F001-load-status-and-change-route-preference.md).
- **Case IDs:** `FE-S03-F001-T001`, `FE-S03-F001-T002`, `FE-S03-F001-T003`.
- **Completed:** all three families pass with the production Settings Connection TSX rendered in a deterministic harness. Status lifecycle, exact IPC requests and non-optimistic route changes, repair success/failure, and Docker live-sample boundaries are asserted.
- **Target files:** `scripts/connection-settings.test.mjs`; production UI remains unchanged.
- **Known runners:** `node --test scripts/connection-settings.test.mjs` (6/6); `npm run test:scripts` (582 passed, one platform-specific skip).
- **Dependencies:** no browser, app, rentals, native vault, sleeps, or external relay. Keep the backend-specific wording assertion blocked on GAP-014.
- **Boundary:** fake Tauri `invoke`, document visibility, timers and monotonic performance clock; no actual IPC or browser. `FE-S03-F001-T004` remains blocked on GAP-014. Batch 14 adds agent-only protocol coverage, not a composed desktop journey.

### Batch 14 — Loopback remote-agent control and host restart

- **Features:** [authenticated control](remote-agent/RA-S02-network-agent-control/RA-S02-F001-authenticate-control-and-constrain-rpc.md); [host profiles](remote-agent/RA-S02-network-agent-control/RA-S02-F002-journal-and-recover-connection-profiles.md).
- **Case IDs:** `RA-S02-F001-T003`, `RA-S02-F001-T004`, `RA-S02-F002-T002`.
- **Completed:** all three families pass. Authenticated RPC correlation, sequence/revision gates, oversize rejection, local socket mode/framing/error mapping and pending-profile restart rollback are covered.
- **Target files:** test-only additions in `network-agent/src/transport/websocket.rs`, `network-agent/src/control.rs`, and `network-agent/src/turn_manager.rs`; production behavior remains unchanged.
- **Known runners:** `CARGO_NET_OFFLINE=true cargo test --locked --offline --manifest-path network-agent/Cargo.toml transport::websocket::tests` (3/3); `... control::tests` (5/5); `... turn_manager::tests` (6/6); full network-agent suite (30 unit + 1 integration passed).
- **Dependencies:** no public listener, SSH, live host, credentials, TURN service, or system network-interface mutation.
- **Boundary:** WebSocket and Unix sockets bind only to loopback/unique temporary paths; the HMAC key, RPC values and host state are synthetic. Persistence-write failure and TURN bridge behavior remain blocked on their documented seams.

## Reuse

- `FE-S01-F002-T003` — existing duplicate-click suppression and single Docker rent call in `scripts/instance-controls.test.mjs`.
- `BE-S01-F001-T001` — existing `confirmed_destroy_reserves_a_busy_target_without_releasing_its_action` reservation test.
- `BE-S01-F001-T002` — existing `destruction_requires_a_positive_terminal_provider_acknowledgement` predicate test.
- `RA-S01-F001-T001` — existing interrupted partial capture/resume test in `backup/capture_pipeline.rs`.
- `RA-S01-F001-T002` — existing durable-plan cancellation/retry test in streaming tests.
- `RA-S01-F001-T003` — existing marker-order/manifest round-trip test in `noland-storage/src/commit.rs`.
- `BE-S02-F002-T001` — existing `quotes_are_independent_one_use_and_bound_to_account_candidate_and_all_preferences`.
- `BE-S02-F002-T002` — existing `quote_checks_exact_storage_limits_and_full_hourly_estimate`.
- `BE-S03-F002-T003` — existing secure-store memory-backend write/read-back failure test plus state-secrets assertion that failed vault saves leave JSON bytes unchanged.
- `RA-S02-F001-T001` — existing `control_auth_macs_round_trip_and_bind_every_field` in `network-contracts/src/control.rs`; **UNRUN** because its standalone lock needs uncached `syn 3.0.6`, and its plan prohibits copying the body into another crate.
- `RA-S02-F002-T001` — existing `profile_transaction_applies_aborts_commits_and_replays_idempotently` in `network-agent/src/turn_manager.rs`; **PASS**, included in the 6/6 module run.
- `RA-S02-F002-T005` — existing `restores_generation_but_not_credentials_or_allocation` in `network-agent/src/turn_manager.rs`; **PASS**, included in the 6/6 module run.
- `RA-S02-F003-T001` — existing four packet-codec assertions in `network-contracts/src/probe.rs`; **UNRUN** for the same offline-lock limitation; the plan prohibits copying the test bodies into another crate.

## Blocked

- `BE-S02-F004-T001` — request admission while another orchestration is active requires a Wry `AppHandle` and background-worker seam. Resolve [GAP-008](GAPS.md); do not spawn a real worker or use a live desktop.
- `BE-S02-F005-T003` — proving post-rental admission failure through `after_rental` needs an offline `AppHandle<Wry>` fixture; Tauri's built-in `mock_app()` returns `App<MockRuntime>`. Resolve [GAP-008](GAPS.md); do not initialize a live desktop runtime or invoke a rental.
- `BE-S01-F001-T003` — deterministic 180-second same-target safe-stop timeout. Resolve [GAP-002](GAPS.md) before claiming a runnable deterministic test; do not substitute an uncontrolled 180-second sleep.
- `BE-S02-F001-T005` — whether a cached KVM offer remains selectable after preferences change. Resolve [GAP-007](GAPS.md); characterize current behavior only until the product contract is decided.
- `FE-S02-F001-T004` — post-commit rental-list failure leaves stale in-memory onboarding state. Resolve [GAP-010](GAPS.md) before asserting desired UX.
- `BE-S03-F001-T003` — integrated command ordering/retry across keygen, provider and protected-state failures. Resolve the offline Tauri `State` harness in [GAP-008](GAPS.md).
- `BE-S03-F001-T004` — native onboarding API-key whitespace normalization. Resolve [GAP-011](GAPS.md); do not encode current behavior as the desired contract.
- `BE-S03-F002-T004` — actual OS keychain/Credential Manager/Secret Service round trip and denial. Resolve [GAP-012](GAPS.md) before using a platform test store.
- `BE-S03-F002-T005` — whether secret values may cross Tauri IPC into renderer state. Resolve [GAP-013](GAPS.md) and the offline IPC harness in GAP-008.
- `FE-S03-F001-T004` — route timing and active-stream copy differ between KVM and Docker. Resolve [GAP-014](GAPS.md).
- `BE-S04-F001-T002`–`T004` — native command side effects require managed-state, secure-store, tunnel/host, and local TURN fixtures (GAP-008, GAP-012, GAP-015, GAP-017).
- `BE-S04-F002-T001`–`T005` — KVM transition, rollback, repair, and distributed-commit recovery need a controllable local multi-endpoint seam (GAP-015); terminal-phase assertions also require GAP-018.
- `BE-S04-F003-T002`–`T003` — automatic dwell and emergency switching need clock and switch seams (GAP-016, GAP-015).
- `RA-S02-F002-T004` — host persistence write-failure injection needs a local state-store seam.
- `RA-S02-F003-T002` — probe expiry and rate-window boundary need the injectable clock in GAP-016.
- `RA-S02-F003-T003`–`T004` — valid allocation and bridge replacement require an offline TURN/bridge fixture (GAP-017).

## Manual

None specified in this reviewed subset. Hardware, paid-cloud, and live-provider procedures were not run or authorized; add manual cases only after the remaining campus discovery identifies a genuinely hardware-dependent assertion.
