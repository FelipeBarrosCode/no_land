# Gaps and decisions

Keep these IDs stable. No gap is treated as permission to guess a product requirement.

## GAP-001 · Repository-wide discovery is incomplete

- **Evidence:** snapshot contains 1,339 tracked paths across frontend, Tauri/backend, state-agent, network/runtime/microphone/native, scripts, docs, packaging, and vendored/generated material. Offer-to-provider and initial provisioning, onboarding credential persistence, KVM/Docker route control and host profile transactions, single-instance destruction, and backup-commit surfaces have reviewed slices; the inventory still has pending paths.
- **Impact:** route/command/worker/IPC registrations, alternate entrypoints, test assertions, exclusions, and cross-campus flows may remain undiscovered. The `pending` inventory rows are not reviewed or excluded.
- **Minimum next action:** continue from `PROGRESS.md`: classify pending paths; inspect every first-party behavior-bearing path and relevant tests; expand each campus's sections/features; reconcile surfaces and all eight journey starting points before changing status from PARTIAL.

## GAP-002 · Deterministic safe-stop timeout test

- **Evidence:** `InstanceLifecycleService::reserve_destroy` waits up to 180 seconds and must not send DELETE on timeout (`src-tauri/src/services/instance_lifecycle.rs:765-803`). `src-tauri/Cargo.toml:73` enables Tokio macros/runtime/time/process/fs/sync/net but does not list `test-util`. No virtual-time support was verified.
- **Impact:** a real 180-second test would be slow and scheduler-sensitive; do not promise a deterministic deadline test using `tokio::time::pause/advance` on the current manifest.
- **Minimum decision/seam:** confirm whether adding test-only Tokio `test-util` is acceptable in the implementation phase, or provide an existing injectable wait/clock seam. Then test before the deadline, the timeout result, zero provider DELETEs, retained rental state, released destroy reservation, and the separate exact-deadline scheduling race. No timing threshold beyond the observed 180 seconds is proposed.

## GAP-003 · Backup crash and ambiguous-commit guarantees

- **Evidence:** `COMMITTED` is written after ordinary metadata; the provider trait and Rclone implementation preserve this ordering. Existing streaming tests explicitly say their cancellation case is not a power-loss or OS-fsync-failure simulation. No reviewed test kills/reboots the process at the metadata marker boundary or simulates marker success with a lost response.
- **Impact:** source inspection establishes ordering and a visibility check, not remote durability under every provider's crash/response semantics or exactly-once retry behavior.
- **Minimum decision/seam:** establish provider-specific persistence/atomicity promises, then add failure injection before marker, during marker, and after marker publication but before acknowledgement. Verify visibility and safe same-operation retry without deleting or corrupting a committed backup.

## GAP-004 · Accepted storage-input syntax is unspecified

- **Evidence:** `isValidStorageAllocation` uses JavaScript `Number(input)` plus `trim`, integer, min, and max checks (`src/lib/storageAllocation.ts:9-13`). That accepts more numeric spellings than ordinary decimal digits (for example, exponent or hexadecimal forms), but no product requirement for accepted text syntax was found in the reviewed evidence.
- **Impact:** encoding current parsing as the desired UI contract could preserve surprising input behavior; rejecting it could also invent a new requirement.
- **Minimum decision:** specify the accepted user-entered grammar and whitespace policy. Until then, keep range checks actionable and add syntax characterization separately from desired UX.

## GAP-005 · Offer-to-provider runtime contracts remain unproven

- **Evidence:** the frontend, store, adapters, Tauri registrations, native quote/rent services, provider PUT, persisted create intent, KVM orchestration, Docker job journal, and recovery call sites are now traced in FLOW-001 and BE-S02. Existing tests prove selected pure predicates and one loopback Docker create/hydration case, not the integrated rent authorization or paid-create recovery journey.
- **Impact:** source ordering is mapped, but it does not prove that an invalid IPC payload causes zero paid requests, that every ambiguous outcome stays non-retryable, or that a restarted client recovers the same allocation.
- **Minimum next action:** implement BE-S02-F001 through F005 contract tests with local state/provider doubles; resolve GAP-007 through GAP-009 before claiming the contested KVM freshness or remote Docker-stage behavior.

## GAP-006 · Existing dirty files need targeted review

- **Evidence:** four tracked paths were already modified at snapshot time: `.gitignore`, `runtime-images/ubuntu24/packages.txt`, `scripts/provisioning-packages.test.mjs`, and `src-tauri/scripts/bootstrap_provisioning_packages.sh`. They were preserved; their diffs were not used as a basis for unrelated conclusions.
- **Impact:** changed package/bootstrap behavior and its local test assertions may be important. Do not reset or overwrite these edits.
- **Minimum next action:** inspect their current working-tree content and diffs while continuing the relevant remote provisioning/tooling inventory; map their assertions without altering them.

## GAP-007 · KVM offer freshness after preference changes is unspecified

- **Evidence:** `search_offers` filters results before storing only the displayed page in `AppContext::offer_cache` (`src-tauri/src/commands/mod.rs:2180-2218`). `update_server_preferences` persists new criteria, but `AppContext::update_state` only invalidates the Docker quote cache and storage catalog (`src-tauri/src/services/app_context.rs:215-267`). `select_offer` checks cache identity, backend, and storage, but does not rerun `offer_matches_server_preferences` (`commands/mod.rs:2427-2470`). KVM `settings_match` binds create intent to template and storage but not all search preferences (`provider_creation.rs:546-565`).
- **Impact:** it is not established whether a result found under old price/performance/location preferences remains authorized after settings change, or whether the KVM provider price must be re-quoted before the paid create. Do not encode success or rejection as intended behavior.
- **Minimum decision:** define when search results expire and whether price/preferences are revalidated before selection and before paid KVM submission. Until decided, keep the stale-cache scenario as characterization and block the desired assertion; independently test existing storage and exact-candidate rules.

## GAP-008 · Tauri command and orchestration test harness not confirmed

- **Evidence:** the installed Tauri test API can provide managed `AppContext` state for direct calls to `State<AppContext>` commands when Cargo is run with the existing `tauri/test` feature; the `select_offer` test module passes this way without manifest/lockfile changes. This is not a serialized IPC/registered-handler invocation. `tauri::test::mock_app()` returns `App<MockRuntime>`, while `docker_provisioning_jobs::after_rental` and orchestration worker/lease paths require the default Wry `AppHandle`, so the mock cannot exercise those branches. No live Wry app or desktop runtime was initialized.
- **Impact:** a pure service test does not prove command registration, serialized command effects, progress events, or frontend/native payload compatibility.
- **Minimum next action:** find or design a safe offline seam for Wry-dependent `AppHandle` branches (or split runtime-independent admission from worker spawning). Continue using the `tauri/test` mock only for direct state-command tests; do not claim IPC/registration coverage from those calls. Never use a live desktop/provider.

## GAP-009 · Docker worker has no verified offline remote-stage seam

- **Evidence:** `docker_provisioning.rs` performs real SSH subprocesses, artifact reads/uploads, remote install/startup, relay setup, and pairing. `docker_provisioning_jobs.rs` tests only journal compatibility; no injected `RemoteExec`/stage executor fixture was found in the inspected slice.
- **Impact:** journal state transitions can be tested locally, but they do not prove container identity checks, stage idempotency, remote partial-effect recovery, or cleanup of a real temporary relay.
- **Minimum next action:** identify an existing remote-command abstraction or design a local fake executor before specifying full stage tests. Until then, test journal/admission/cancellation independently and mark SSH/container/hardware-dependent assertions as manual or blocked; do not contact machines.

## GAP-010 · Post-commit rental refresh can leave onboarding UI stale

- **Evidence:** native `complete_onboarding` saves `onboarding_completed=true` through `AppContext::update_state` before returning (`src-tauri/src/commands/mod.rs:2044-2067`). The frontend store then awaits `getRentedInstances()` before publishing the returned app state (`src/store/appStore.ts:1367-1385`). If that second call rejects, `runBusyTask` sets an error and retains the old store state (`1044-1083`). A fresh `initialize` catches rental-list failure separately and still publishes loaded app state with instances marked unavailable (`1253-1292`).
- **Impact:** the current view may continue showing onboarding even though credentials and completion were committed; restart/reinitialize enters the dashboard. It is unclear whether the intended recovery is an immediate dashboard with unavailable inventory, a retry action, or retaining onboarding.
- **Minimum decision:** define the visible post-commit failure state. Until then, keep the current behavior as characterization and block the desired transition assertion.

## GAP-011 · Native onboarding API-key whitespace policy differs from UI

- **Evidence:** `OnboardingScreen.submitForm` trims the API key (`src/features/onboarding/OnboardingScreen.tsx:46-72`). Native validation counts `payload.vast_api_key.trim().len()` but `complete_onboarding` constructs `VastApiClient` and persists the original payload string (`src-tauri/src/commands/mod.rs:2000-2017,2044-2052`). By contrast, `update_vast_api_key` trims before persistence (`4070-4086`).
- **Impact:** the normal UI path sends a normalized key, but a direct native payload with surrounding whitespace passes the length check and may be sent to the provider/stored differently. Do not assert normalization or rejection as the native contract without a decision.
- **Minimum decision:** specify whether onboarding native input normalizes or rejects surrounding whitespace; align its payload, provider authorization, and persisted state behavior with the Settings update path.

## GAP-012 · Actual OS credential-vault behavior is not exercised

- **Evidence:** `state_secrets.rs` and `secure_store.rs` tests use in-memory backends. Production `OsBackend` delegates to `keyring` OS providers; macOS, Windows, and Linux have distinct access and write paths (`src-tauri/src/services/secure_store.rs:28-46,156-253`). No isolated OS-vault fixture or platform integration assertion was found.
- **Impact:** memory tests prove the wrapper's scrubbing, migration, batching, and failure behavior, but not OS credential persistence, access denial, read-back, or restart recovery on supported desktops.
- **Minimum decision:** establish an isolated namespace and deterministic cleanup/permission strategy per OS before adding platform tests. Never write test entries into a user's ordinary credential namespace.

## GAP-013 · Secret-bearing app state crosses into the webview

- **Evidence:** `get_app_state` returns `PersistedAppState` directly (`src-tauri/src/commands/mod.rs:1988-1993`), and `complete_onboarding` returns its full `next_state` (`2044-2067`). Both native and TypeScript state models include app password, Vast API key, Twitch secret, and SSH password (`src-tauri/src/models/app_state.rs:123-145`, `src/lib/types.ts:332-338`). Zustand `initialize`/`runOnboarding` retain that object in frontend `appState`.
- **Impact:** secure-store-at-rest protection does not prevent secret values from being serialized across IPC into renderer memory. No requirement was found establishing whether the webview needs the secret values or only presence/status flags.
- **Minimum decision:** review the least-privilege IPC contract and decide which credential fields must be returned to frontend code. Until then, do not encode either exposure or redaction as the intended product contract; keep a privacy assertion blocked.

## GAP-014 · Connection-settings copy conflates KVM live switching and Docker next-Play routing

- **Evidence:** the shared Connection panel says the selected route is for the next connection (`src/features/settings/SettingsScreen.tsx:1480-1482`). Docker `set_docker_play_preference` explicitly saves without tearing down playback and applies the route on the next Play (`src-tauri/src/commands/mod.rs:2851-2854`). KVM Direct/TURN choices call `ConnectionManager::switch` before committing the new preference (`src-tauri/src/commands/connection.rs:245-272`).
- **Impact:** the renderer's general timing statement does not describe both backend behaviors. Source proves the KVM endpoint mutation path, not the user-visible effect on a running Moonlight stream or the intended product promise.
- **Minimum decision:** decide and display backend-specific timing/stream impact. Until then, keep the copy assertion blocked; do not assume a KVM switch is safe for the current media session.

## GAP-015 · KVM connection transition has no confirmed offline multi-endpoint harness

- **Evidence:** `ConnectionManager::switch_inner` directly connects to authenticated host control/SSH, reads the managed GotaTun status/socket, sends authenticated UDP probes, tests Sunshine TCP, and persists state. No injectable host-control, managed-tunnel, probe, or clock dependencies were found. Existing manager tests exercise pure parsers/metrics/health predicates, not the transition.
- **Impact:** transaction ordering, tunnel rollback, host abort, and host-commit/client-save recovery are source-described but not exercised end to end. A command-state fixture alone (GAP-008) does not provide these service dependencies.
- **Minimum decision/seam:** add a test-only local host-control/tunnel/probe abstraction or loopback helpers with deterministic barriers and a failing `StateStore`. Keep real SSH, rented hosts, public UDP and interfaces out of unit tests.

## GAP-016 · Automatic-selection and probe expiry clocks are not controllable

- **Evidence:** quality candidate streak/dwell uses `std::time::Instant` in `ConnectionManager::evaluate_and_apply_automatic`; session admission checks `Utc::now()` and rate control uses `Instant::now()`. No injectable clock/reducer was found. Production thresholds include three consecutive wins and 90-second dwell.
- **Impact:** tests that sleep for dwell/expiry are slow and scheduler-sensitive, while hand-setting times cannot reach the current hard-coded call sites.
- **Minimum decision/seam:** extract a pure decision reducer with supplied monotonic time or inject a clock for automatic selection and probe admission. Preserve strict boundary behavior at three wins, 90 seconds, expiry, and rate-window rollover; do not replace it with wall-clock sleeps.

## GAP-017 · Cloudflare TURN credentials and bridge have no offline service fixture

- **Evidence:** desktop credential requests target the hard-coded `https://rtc.live.cloudflare.com` base (`src-tauri/src/services/cloudflare_turn.rs:10-16,149-197`). Host `TurnManager::prepare_turn` invokes a real TURN bridge after validation (`network-agent/src/turn_manager.rs:373-513`); existing tests only parse UDP URL syntax or reject one stale generation.
- **Impact:** successful credential issuance, bridge replacement, current credential state, and allocation failure behavior are not safely exercisable without a provider/client seam. Hitting Cloudflare is outside this plan and may require real credentials.
- **Minimum decision/seam:** make the credential HTTP base/client and host bridge factory injectable in tests; use loopback-only HTTP plus a local fake TURN protocol fixture. Keep tokens synthetic and assert they never enter persisted state or diagnostics.

## GAP-018 · Some returned KVM switch errors leave nonterminal transition state

- **Evidence:** `switch_inner` persists `ValidatingTarget`, `ApplyingEndpoint`, or `Committing` phases before several operations. Some error exits return without `persist_failed_transition` (including host status/identity failure, prepared MTU mismatch, some task/state-write failures, and host commit error), while other exits persist `Failed` (`connection_manager.rs:671-752,709-725,841-967`).
- **Impact:** a failed command can leave `last_transition` in a phase that the UI/maintenance may interpret as in progress; startup reconciliation only targets `Committing`. The required terminal-state policy was not found.
- **Minimum decision:** specify which errors are terminal, which must remain recoverable, and how each phase is reconciled. Until decided, test old committed preference/transport and exact phase as characterization; do not assert every returned error becomes `Failed`.
