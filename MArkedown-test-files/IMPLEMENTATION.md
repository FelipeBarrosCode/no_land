# Test implementation checkpoint

**Status: IN PROGRESS.** Batches 1–14 have implementation and execution evidence. The reviewed subset has no remaining new/extend families queued; two reusable contract families remain unrun because their standalone lock requires an uncached dependency. Keep documented product/fixture gaps blocked.

## Snapshot and guardrails

- Repository: `/Users/felipebarros/Code/no_land`
- Revision/branch: `77575c3fbfb03614612c352a80ec6d4a0e4f56b5` / `dev`
- Platform: macOS 26.6.1, Darwin 25.6.0, arm64
- Tools: Node v26.7.0, npm 11.19.0, rustc 1.100.0, Cargo 1.100.0
- Pre-existing modified paths, preserved: `.gitignore`, `runtime-images/ubuntu24/packages.txt`, `scripts/provisioning-packages.test.mjs`, `src-tauri/scripts/bootstrap_provisioning_packages.sh`
- The planning map was already untracked at the start of implementation. No branch changes, commits, pushes, dependency installs, lockfile edits, production-behavior edits, live provider calls, paid rentals, or device use were made.

## Scope reconciliation

The map lists 79 canonical families across Frontend (14), Backend (47), and Remote Agent (18). Their declared dispositions are 44 `new`/`extend`, 13 `reuse`, and 22 `blocked`. The planning checkpoint's broader denominator is 242 case/parameter rows (P0: 51, P1: 156, P2: 35); not every partition row has its own stable variant ID. The ledger indexes all canonical family headings and every explicit `-V##` ID, while the original feature files remain authoritative for unlabelled decision-table rows.

The handoff's 14 ready batches contain all 44 `new`/`extend` family IDs: **44/44 reconciled, no unqueued family found**. Batch IDs and outcomes are in [the case ledger](appendices/CASE-LEDGER.md); execution details and failure history are in the [run log](appendices/RUN-LOG.md).

## Completed batches

### Batches 1–2 · Safe instance destruction

- Added a `#[cfg(test)]` loopback HTTP provider and unique temporary `JsonStateStore` fixture in `src-tauri/src/services/instance_lifecycle.rs`.
- `BE-S01-F001-T004`: passed. Destroying 43 does not cancel or wait on provisioning 42; the queued start for 43 is removed and state for 42 remains.
- `BE-S01-F001-T005`: passed for both planned provider-failure shapes (HTTP 200 with `success:false`, and HTTP 503). Teardown is not polled, durable/in-memory state remains intact, and a new reservation succeeds.
- `BE-S01-F001-T006`: passed. A held local 204 proves provider acknowledgement precedes teardown; cleanup removes only rental 42 and persists the unrelated rental 43.
- `BE-S01-F001-T007`: passed. A held response allows switching from synthetic account A to B; the request retains A's synthetic bearer and B's saved state survives the late acknowledgement.
- Reused `BE-S01-F001-T001` and `T002`: passed, including the reservation compatibility and provider acknowledgement decision-table assertions.
- `BE-S01-F001-T003`: remains blocked by GAP-002; no 180-second sleep or unverified virtual-clock claim was introduced.
- The first parallel test attempt exposed a test-fixture collision on the process-global reservation map; the account-change case now uses an isolated synthetic rental ID. The final focused module run passes.

### Batch 3 · Durable backup publication and recovery

- Extended `InventoryProvider` with a one-shot failure for a selected metadata key and added `RA-S01-F001-T004` in `state-agent/crates/noland-storage/src/commit.rs`. The test proves a failed ordinary metadata write leaves no marker/readable manifest, then retry publishes ordinary entries before `COMMITTED` and returns a readable manifest/index.
- Extended `recover_preserves_unfinished_operations_as_interrupted` in `state-agent/crates/noland-state-agent/src/lib.rs` for `RA-S01-F001-T005`: drops the first agent, boots a new one on the same isolated root, and verifies interrupted state, retry metadata, the completed upload receipt, and progress survive reopening.
- Reused `RA-S01-F001-T001`–`T003`: all passed. These remain state-agent/storage subsystem checks, not desktop-to-live-storage E2E.

### Batch 4 · Frontend storage boundaries and current Docker quotes

- Extended `scripts/instance-controls.test.mjs` with all 9 `FE-S01-F001-T001` storage-bound rows and 11 `FE-S01-F001-T002` capacity-clamp rows; the pre-existing assertions remain intact.
- Added `FE-S01-F002-T001` to the component harness. Changing 150 GB to 151 GB while replacement pricing is pending disables confirmation; even a retained stale handler issues no rent call; the current quote submits only `quoteId` and `candidateKey`.
- Added `FE-S01-F002-T002` to `scripts/offer-loading.test.mjs` using deterministic fake timers and deferred quote promises. A late prior-key response is ignored; only the current quote is exposed.
- Reused `FE-S01-F002-T003` via the existing Docker/KVM route and duplicate-click assertion.
- Focused frontend test files pass: `instance-controls.test.mjs` 26/26 and `offer-loading.test.mjs` 8/8. These tests use compiled TS/TSX with test doubles; they do not exercise a running webview or native quote authorization.

### Batch 5 · Paid provider creation intent and recovery

- Added a test-only scripted loopback Vast HTTP server and `tempfile::TempDir`/`JsonStateStore` fixture in `src-tauri/src/services/provider_creation.rs`.
- `BE-S02-F003-T001`: passed KVM account/storage/template drift rows and the Docker full-preference drift row. Each attempt is verified in durable state before submit; every changed-approval row sends zero requests.
- `BE-S02-F003-T002`: passed six response variants (HTTP 400, 408, 503, successful response without ID, lost response, and accepted ID 81 followed by GET 503). Definite rejection clears the unconfirmed attempt; ambiguous results retain it; accepted ID is persisted before failed hydration and no second PUT occurs.
- `BE-S02-F003-T003`: passed six provider-inventory variants (unique match, absent, duplicate label, wrong machine, confirmed-ID precedence over another matching label, and backend mismatch). Only exact valid allocations are adopted; no PUT is sent.
- `BE-S02-F003-T004`: passed seven clear-authorization variants. Only explicit confirmation with a fresh empty provider list clears pending state; preflight failures make no GET and all cases make zero PUTs.
- Focused offline arm64 run passed 4/4 Batch 5 tests. These service/provider tests use loopback HTTP and synthetic state; they do not verify the registered command, full desktop IPC, billing, or live-provider behavior.

### Batch 6 · Docker quote admission and operation contention

- Added a loopback request recorder, isolated JSON state, in-memory quote seeding, and temporary app-data fixture in `src-tauri/src/services/docker_test_rental.rs`.
- `BE-S02-F002-T003`: passed all five stale/replay rows (expired, consumed, wrong candidate, changed account, changed preference). All reject before provider I/O or SSH key setup; pending-create state remains unchanged.
- `BE-S02-F002-T004`: passed both held-orchestration and active-instance-action rows. Each rejects before quote consumption; after releasing the blocker, the same quote is consumable exactly once.
- Reused `BE-S02-F002-T001` and `T002`: passed the existing quote-binding/one-use and storage/full-hourly-price assertions.
- The focused Docker rental test module passes 9/9. The admitted-rental happy path is intentionally not exercised here because it would require SSH key enrollment/provider setup; the test recorder refuses all requests.

### Batch 7 · Docker journal restart and operation IDs

- Moved the `JOBS` map to a module-level accessor and added test-only prefix cleanup so unique temporary app-data roots do not leak cached jobs between cases.
- `BE-S02-F005-T001`: passed active `Running` and `StopRequested` restart conversion, unchanged `Succeeded` history, wrong embedded instance ID, malformed and oversized journal preservation, and account-fingerprint isolation. State and journal assertions use synthetic keys and local files only.
- `BE-S02-F005-T002`: passed direct exact/missing/stale/empty operation-ID guard assertions and proved rejected IDs do not mutate the snapshot. Stop/Resume command transitions themselves were not run.
- `BE-S02-F005-T003`: blocked on GAP-008. Tauri's installed `mock_app()` uses `MockRuntime`, while `after_rental` and its worker/lease path require the default Wry `AppHandle`; no offline compatible handle fixture is available. No worker, paid request, or rental command was invoked.
- Focused journal module passed 3/3 tests, including the existing journal compatibility test.

### Batch 8 · KVM selection and controlled stop/resume

- Added local tests in `src-tauri/src/commands/mod.rs` and `src-tauri/src/services/orchestration.rs`; Cargo's existing `tauri/test` feature was selected on the command line (no dependency or lockfile changes).
- `BE-S02-F001-T001`–`T004`: passed eight storage boundaries, four cache-identity rows, Docker rejection, and valid KVM persistence/reload. A Tauri `MockRuntime` manages the test `AppContext` for direct `select_offer` function calls; this does not invoke IPC or prove handler registration.
- `BE-S02-F004-T002`: passed a one-shot barrier test: the in-flight stage settles after cancellation is requested, the actual cancellation-boundary helper rejects the next stage, and its counter stays zero.
- `BE-S02-F004-T003`: passed ten exact resume-state/message rows and temporary-store hydration for rental 42 while preserving unrelated rental 43. The Wry command's duplicate-resume admission is not exercised.
- `BE-S02-F001-T005` remains blocked on GAP-007. `BE-S02-F004-T001` remains blocked on GAP-008 because orchestration admission requires a Wry `AppHandle`; no background worker or provider operation was started.
- Focused selection tests passed 4/4; focused orchestration tests passed 5/5, including the two existing future-size checks.

### Batch 9 · Protected onboarding state and restart

- Extended the named `state_secrets.rs` tests to use unique `TempDir` roots, fresh `KeychainBackedStateStore` wrappers, and the same isolated `MemorySecrets` backend across simulated restarts.
- `BE-S03-F002-T001`: passed onboarding completion and exact username/password/Vast key/SSH password rehydration from a fresh wrapper; protected values are absent from JSON.
- `BE-S03-F002-T002`: passed legacy plaintext migration and a second reopen; completion and exact credentials survive, protected fields remain scrubbed.
- Reused `BE-S03-F002-T003`: both the state-store failure transaction and lower-level memory-vault write/read-back failure tests passed.
- `BE-S03-F002-T004` remains blocked on GAP-012 (real OS vault isolation/cleanup); `T005` remains blocked on GAP-013 and the IPC privacy decision.
- Focused `state_secrets::tests` passed 5/5; the focused `secure_store` failure test passed 1/1. No OS keychain, real credentials, or frontend process was used.

### Batch 10 · Onboarding form and tutorial behavior

- Added `scripts/onboarding.test.mjs`, which renders the production `OnboardingScreen` and `TutorialModal` with deterministic React/JSX hooks and test-only UI/backend doubles.
- `FE-S02-F001-T001`: all nine invalid-field rows fail independently, render the corresponding error, and make zero submit calls.
- `FE-S02-F001-T002`: passed the exact payload contract (unchanged username/password, trimmed API key); the pending callback and busy-disabled control prevent duplicate submission.
- `FE-S02-F001-T003`: the real Zustand `runOnboarding` action, with its backend adapter replaced by an in-memory double, retains failed-attempt form values and onboarding state, surfaces the synthetic error, skips rental listing, and accepts a same-payload retry.
- `FE-S02-F002-T001`: all nine tutorial titles/counters advance in order; first-step Back and Close boundaries, final close, Help reopen, and fresh-mount reset pass.
- `FE-S02-F001-T004` remains blocked on GAP-010; no post-commit rental-list failure behavior was asserted.
- Focused onboarding + existing validator tests passed 18/18. At that checkpoint, `npm run test:scripts` passed 576 tests across 52 suites with one platform-specific skip; no browser, native IPC, live provider, or external account was used.

### Batch 11 · Native onboarding validation and SSH-key enrollment

- Added a pure `validate_onboarding_payload` unit case in `src-tauri/src/commands/mod.rs`; seven invalid rows reject independently, the 16-character valid key succeeds, and rejected passwords/API keys are not echoed.
- Added a POSIX fake `ssh-keygen` plus mutex-serialized environment override and loopback Vast-compatible server in `src-tauri/src/services/ssh_keys.rs`.
- `BE-S03-F001-T002`: five cases pass: fresh pair generation, repair of a stale public half, replacement of a public-only orphan, normalized provider duplicate avoidance without POST, and provider list failure without POST. The test verifies keygen arguments, local key agreement, exact bearer, HTTP counts, and public-only upload body.
- `BE-S03-F001-T003` remains blocked on GAP-008 (command `State`/ordering seam); `T004` remains blocked on GAP-011 (native API-key whitespace contract).
- Focused native validator and SSH service cases each passed 1/1 on offline arm64 macOS. The SSH fake test is Unix-gated; all key values and provider requests are synthetic/local.

### Batch 12 · Network admission, evaluation, authentication, and host-profile validation

- `BE-S04-F001-T001`: the pure native admission helper accepts confirmed KVM and returns distinct actionable errors for Docker and unknown backends. No command side effects are involved.
- `BE-S04-F003-T001`: exact runtime ±0.12 thresholds, just-below/just-above hysteresis, minimum sample/freshness failures, availability precedence, and legacy v1 sample-count fallback pass with reason assertions. The standalone contracts lock requires uncached `syn 3.0.6`; no dependency was fetched or lockfile changed. The case runs against the public contracts API through `network-agent/tests/evaluation_contract.rs` and its cached lock.
- `RA-S02-F001-T002`: six malformed/stale/replayed authentication hello rows reject via direct `authenticate` calls; errors do not expose the synthetic HMAC secret. No socket or RPC dispatch.
- `RA-S02-F002-T003`: table cases V01–V08 preserve the manager state, durable JSON, and in-memory MTU on rejection, including preservation of pending operation A against competing B. Direct MTU boundaries 576/1500 are accepted and aborted using `MemoryLinkController`.
- Focused tests pass: native admission 1/1, public evaluator contract 1/1, remote-control module 2/2, and turn-manager module 5/5. No actual interface mutation, relay, host, provider, vault, clock wait, or real secret was used.

### Batch 13 · Connection-settings refresh, route preference, and relay freshness

- Added `scripts/connection-settings.test.mjs`, a deterministic Node/TypeScript harness rendering the production Settings Connection branch with fake Tauri `invoke`, fake document visibility, fake intervals, deferred results, and a controlled `performance.now`.
- `FE-S03-F001-T001`: first load all KVM/Docker IDs; mismatched ID and rejected status remove only the failed row; concurrent/hidden polls skip; subsequent polling targets Docker only; unmount removes listeners/timers and ignores late status.
- `FE-S03-F001-T002`: real backend wrappers are exercised through the fake Tauri invoke recorder. Auto/Direct/TURN payloads and repair ID payload are exact; pending UI retains prior selection, success accepts returned state, and rejection preserves old state, displays the native error, and clears the busy marker.
- `FE-S03-F001-T003`: sample age 4,999 ms is Live, 5,000 ms Stale; stopped supervisor, non-active sample, and issue rows are Not live/historical. Copy identifies outbound QUIC loss without claiming inbound video loss.
- Focused UI suite passed 6/6; `npm run test:scripts` passed 582, skipped 1, failed 0 across 53 suites. No browser, actual Tauri window, rental, provider or native host was used.
- `FE-S03-F001-T004` remains blocked under GAP-014; no normative KVM-versus-Docker route-timing copy was asserted.

### Batch 14 · Loopback control, local socket boundary, and host restart

- Added tests only in `network-agent/src/transport/websocket.rs`, `network-agent/src/control.rs`, and `network-agent/src/turn_manager.rs`; production behavior and dependencies remain unchanged.
- `RA-S02-F001-T003`: a loopback WebSocket uses the production handler and synthetic AuthHello/AuthOk. It checks correlated request/session/sequence responses, wrong-session and sequence/version rejection, stale-revision rejection before probe-session dispatch, sequence advancement, no-revision status reads, and the 64 KiB frame limit.
- `RA-S02-F001-T004`: the real local Unix listener runs under a unique short temporary path; mode 0600, newline parser cases, request-ID preservation and unsupported-method mapping pass. No-secret WebSocket handshakes do not negotiate the privileged protocol; ordinary telemetry auth remains available.
- `RA-S02-F002-T002`: a temporary committed revision-1 profile and pending revision-2 journal start with memory MTU 1200 / previous MTU 1420. A new manager restores 1420 before returning, preserves the committed profile, clears pending IDs, and persists recovery.
- Reused `RA-S02-F002-T001` and `T005` also pass in the manager module. `RA-S02-F001-T001` and `RA-S02-F003-T001` remain UNRUN: their existing tests belong to `network-contracts`, whose standalone lock needs uncached `syn 3.0.6`; their plans prohibit copying those test bodies to another crate. No install or lock edit was attempted.
- Focused results: WebSocket module 3/3, control module 5/5, manager module 6/6. Full `CARGO_NET_OFFLINE=true cargo test --locked --offline --manifest-path network-agent/Cargo.toml` passed 30 unit tests plus the evaluator integration test (31 total). Sockets are loopback/temporary only, the link controller is in-memory, and no real control secret, TURN bridge, or host interface was used.

## Current result totals

| Campus | Passed families | Blocked families | Unrun families |
| --- | ---: | ---: | ---: |
| Frontend | 12 | 2 | 0 |
| Backend | 29 | 18 | 0 |
| Remote Agent | 12 | 4 | 2 |
| **Total** | **53** | **24** | **2** |

Passed families include 11 reused families and 42 created/extended families. The two response shapes for `BE-S01-F001-T005` are separately asserted but remain within that one canonical family. The 20 explicitly enumerated FE storage variants and nine onboarding invalid-input rows pass; variants are not counted as additional canonical families. These are family-level counts; they are not line or branch coverage and do not imply that all 242 broader partition rows have been implemented.

## E2E status

No journey has been verified end to end at the desktop-application boundary. `FLOW-002` has lifecycle-service integration coverage through the real provider client to a loopback server; `FLOW-003` has capture, metadata, and reopened-agent subsystem coverage. Neither crosses the full desktop/RPC/storage-provider boundaries. See [E2E-RESULTS.md](E2E-RESULTS.md).

## Next work

No ready new/extend families remain in the reviewed queue. The two unrun reuse families require the existing `network-contracts` test target and uncached `syn 3.0.6`; do not install or change locks to run them. Resolve the documented GAP items before retrying blocked assertions. The Settings UI and agent protocol now have subsystem harnesses, but there is still no settings-to-command-to-host-agent journey. Batch 7/8 Wry-dependent command/worker branches and Batch 11 command-level enrollment remain blocked under GAP-008. The map remains `PARTIAL`.
