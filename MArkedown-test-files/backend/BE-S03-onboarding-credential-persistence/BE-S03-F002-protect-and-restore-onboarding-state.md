# BE-S03-F002 Protect and restore onboarding state

## Evidence

- Section: [BE-S03 · Onboarding credential persistence](README.md).
- State model: `src-tauri/src/models/app_state.rs:14-59,61-93,123-145` defines onboarding completion and credentials.
- Desktop startup wraps `JsonStateStore` in `KeychainBackedStateStore` at `src-tauri/src/main.rs:87-106`; load failure stops startup without resetting the state file at `134-143`; the initialized context is built from the hydrated state at `357-377`.
- `JsonStateStore` reconciles/migrates state and writes atomically at `src-tauri/src/services/state_store.rs:44-126,152-205`.
- `KeychainBackedStateStore` protects credentials, scrubs JSON, hydrates on load, and serializes operations at `src-tauri/src/services/state_secrets.rs:128-328`.
- `secure_store` batches, verifies read-back, imports legacy OS entries, and has separate Windows item behavior at `src-tauri/src/services/secure_store.rs:64-253`.
- IPC returns are secret-bearing: `get_app_state` returns the full state and onboarding returns the saved state; both TypeScript and Rust state types include credential values (GAP-013).
- Existing assertions and their limits are listed in [BASELINE](../../BASELINE.md).

## Behavior

- **Observed R01:** app password, Vast API key, and SSH password are placed in the secure-store abstraction; the JSON state copy is scrubbed before disk save. On load, an empty serialized field is hydrated from secure storage.
- **Observed R02:** save batches secure entries before writing scrubbed JSON. A failed vault write/read-back fails before JSON state write; startup fails on corrupt/unreadable persisted state rather than silently resetting it.
- **Observed R03:** legacy plaintext secrets in JSON are migrated into the protected store and then scrubbed; unknown top-level JSON remains preserved by the inner store.
- **Observed R04:** main setup loads through the protected wrapper before creating `AppContext`; `AppStore.initialize` shows onboarding when completion is false, and fetches rental/wallet data only when completion is true and a nonempty key is hydrated.
- **Observed R05:** tests use memory backends. They establish wrapper logic and secret scrubbing, not successful authorization/persistence behavior of the actual macOS Keychain, Windows Credential Manager, or Linux Secret Service backend (GAP-012).
- **Observed R06:** `get_app_state` and `complete_onboarding` serialize full credential-bearing state to the webview's Zustand store. Whether the UI requires the secret values rather than presence flags is unspecified (GAP-013).

## Coverage

| ID | Model | Coverage | Cases |
| --- | --- | --- | --- |
| B01 | Contract / data integrity / restart | New protected-store instance restores onboarding flag and exact credentials without plaintext in JSON | T001 |
| B02 | Migration / recovery | Legacy plaintext onboarding credentials are preserved, imported, and scrubbed | T002 |
| B03 | Failure injection / atomicity | Vault write/read-back failure does not publish secret or overwrite state JSON | T003 |
| B04 | Platform and permission | Actual OS vault behavior and denial/restart across supported desktops | T004 / GAP-012 |
| B05 | Least privilege / IPC privacy | Whether the webview needs credential values or only status/presence | T005 / GAP-013 |

Not applicable: provider billing, SSH remote execution, backup publication, or stream devices. State migration across the full schema remains broader than this onboarding feature and stays under GAP-001.

## Tests

### BE-S03-F002-T001 Rehydrate onboarding credentials from a new protected store

- **Plan** P0 / integration / contract, secrecy, and restart / extend
- **Basis** R01/R04 and B01. Extend `persists_no_plaintext_secrets_and_hydrates_them_on_load` in `src-tauri/src/services/state_secrets.rs`, which currently checks secret absence and same-wrapper hydration but not onboarding completion across a newly constructed wrapper.
- **Given** A temporary `JsonStateStore`, `MemorySecrets` backend, and state with `onboarding_completed=true`, synthetic app username/password, Vast key, and SSH password.
- **When** Save through `KeychainBackedStateStore`; inspect JSON; drop the wrapper; construct a fresh wrapper over the same inner file and memory backend; load.
- **Then** JSON contains no synthetic secret values; loaded state has `onboarding_completed=true` and exact credential fields, including a nonempty API key. The source-level frontend startup predicate can then take its completed-state branch, but this Rust test does not claim to execute the frontend. No secret is replaced with an invented value.
- **Cleanup** Drop both wrappers and delete the unique temporary root; discard memory secrets.
- **Implementation** Extend the named test in `src-tauri/src/services/state_secrets.rs`; no real OS vault or user credentials. Proposed invocation: `cargo test --locked --manifest-path src-tauri/Cargo.toml persists_no_plaintext_secrets_and_hydrates_them_on_load`.

### BE-S03-F002-T002 Migrate onboarding credentials without losing completion state

- **Plan** P0 / integration / migration and secrecy / extend
- **Basis** R03 and B02. Extend `migrates_legacy_plaintext_then_scrubs_the_json`; current fixture has synthetic secrets but does not assert the onboarding-completion flag.
- **Given** A legacy JSON document containing `onboardingCompleted=true`, username, app password, Vast API key, and SSH password; use a fresh memory secure-store backend.
- **When** Load through `KeychainBackedStateStore`, then create a new wrapper and load again.
- **Then** Both loads preserve completion and exact credentials; the first load migrates the secrets; the on-disk JSON no longer contains any synthetic secret; the second load does not resurrect or alter them.
- **Cleanup** Remove the unique temporary state root and discard the in-memory backend.
- **Implementation** Extend the named test in `src-tauri/src/services/state_secrets.rs`. Proposed invocation: `cargo test --locked --manifest-path src-tauri/Cargo.toml migrates_legacy_plaintext_then_scrubs_the_json`.

### BE-S03-F002-T003 Do not publish a new secret after vault write or verification failure

- **Plan** P0 / unit / injected failure and atomicity / reuse
- **Basis** R02 and B03. Existing tests `failed_writes_and_readback_do_not_publish_new_secrets` in `src-tauri/src/services/secure_store.rs` and `failed_vault_save_discards_staging_and_does_not_write_state_json` in `src-tauri/src/services/state_secrets.rs`.
- **Given** Existing memory-backend rows for denied vault write and corrupted read-back.
- **When** Attempt to save a state containing synthetic onboarding credentials.
- **Then** Save fails; the new protected value is not published from the vault cache; the prior state JSON bytes remain unchanged. This proves the memory-backend abstraction only, not platform OS behavior.
- **Cleanup** Existing isolated memory backend and temporary state fixture are dropped.
- **Implementation** Reuse the named embedded Rust assertions; do not duplicate their lower-level failure test. Proposed invocation: `cargo test --locked --manifest-path src-tauri/Cargo.toml failed_vault_save_discards_staging_and_does_not_write_state_json`.

### BE-S03-F002-T004 Verify credential recovery through each supported OS vault

- **Plan** P0 / integration / platform and permission boundary / blocked
- **Basis** R01/R02/R05 and B04. `secure_store::OsBackend` delegates to the `keyring` crate; current tests inject an in-memory `Backend` and do not exercise OS credential providers (GAP-012).
- **Given** An isolated test namespace and synthetic onboarding credentials on macOS, Windows, and Linux, with each OS vault available; separately test vault access denied/unavailable.
- **When** Save, close/recreate the store, reload, then deny vault access and reload again.
- **Then** On supported OS vaults, credentials round-trip without plaintext JSON; on denial, load returns a secure-storage error and does not reset or overwrite the persisted file. Do not touch the user's normal credential entries.
- **Cleanup** Delete only the unique test namespace entries and temporary state; if a platform cannot isolate or cleanly remove test entries, do not run that platform test.
- **Implementation** Block until GAP-012 defines a safe platform test fixture and cleanup guarantee. Memory-backend tests remain the automated default; never request user credentials.

### BE-S03-F002-T005 Minimize secret-bearing state returned to the webview

- **Plan** P0 / contract / least-privilege data exposure / blocked
- **Basis** R06 and B05. `get_app_state` and `complete_onboarding` return full `PersistedAppState`; frontend `CredentialsState` contains app password, Vast key, Twitch secret and SSH password (GAP-013).
- **Given** Synthetic credential values in app state and an explicit product decision about the fields required by renderer code.
- **When** Call `get_app_state` and `complete_onboarding` through a local IPC fixture and inspect serialized responses plus Zustand state.
- **Then** If the decision is to redact, responses contain only approved presence/status information and renderer callers still satisfy their documented flows. If full values are intentionally required, document the trust boundary and add a separate regression assertion preventing credentials from logs or unrelated event payloads. Do not assert either branch before the decision.
- **Cleanup** Use synthetic values and an isolated state/IPC fixture; discard all in-memory copies.
- **Implementation** Block the normative assertion pending GAP-013 and the offline IPC harness in GAP-008. Do not include real credentials in snapshots or test output.

## Open questions

- GAP-012 — establish isolated, noninteractive test capability and cleanup for each supported OS secure-storage backend.
- GAP-013 — decide which credential values, if any, may cross the Tauri IPC boundary into webview state.
