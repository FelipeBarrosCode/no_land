# BE-S03-F001 Enroll credentials and the managed SSH key

## Evidence

- Section: [BE-S03 · Onboarding credential persistence](README.md).
- Registration: `src-tauri/src/main.rs:592` registers `complete_onboarding`.
- Payload: `src-tauri/src/models/app_state.rs:965-971` uses camelCase serde fields; frontend counterpart is `src/lib/types.ts:900-904`.
- Command: `src-tauri/src/commands/mod.rs:1995-2068`, `complete_onboarding`; payload validator at `4714-4725`.
- Platform policy: `src-tauri/src/services/platform_credentials.rs:5-29`, mirrored by `src/lib/platformCredentials.ts:1-14`.
- SSH key generation/repair and provider key matching/upload: `src-tauri/src/services/ssh_keys.rs:15-169,215-256`.
- Provider SSH API: `src-tauri/src/services/vast_api.rs:564-599,624-645`.
- State commit: `AppContext::update_state` saves before publishing at `src-tauri/src/services/app_context.rs:215-233`; changed provider keys reset spend authorization state via `src-tauri/src/services/spend_tracker.rs:37-47`.
- Existing validation and provider/state assertions are detailed in [BASELINE](../../BASELINE.md).

## Behavior

- **Observed R01:** native validation runs before app-data resolution, SSH binary invocation, provider HTTP, or state mutation. Platform username/password use the ASCII allowlists; Vast key validity is only a trimmed length check of at least 16.
- **Observed R02:** the command ensures the managed `nolandConnectSSH` Ed25519 keypair. When a private key exists it derives the public key and repairs a mismatching/missing public file; if only a public half exists, it removes it before generating a pair.
- **Observed R03:** the service lists provider SSH keys, compares normalized key material, returns without POST when already present, and uploads only the public key when absent.
- **Observed R04:** only after key operations and EDID resolution does the command call `update_state`. It marks onboarding complete, stores platform and provider credentials, records SSH paths/upload state, resets orchestration to Idle, preserves an existing EDID or stores a generated one, and clears `last_error`.
- **Observed R05:** a state-store failure does not publish the cloned app state. If the provider accepted the public-key POST before a later local save error, no remote rollback is attempted; a retry can discover the already-uploaded key.
- **Observed R06:** the frontend trims the Vast key, but native code checks `trim().len()` then passes and stores the original string. Direct native whitespace behavior is unresolved (GAP-011); do not treat native trimming or rejection as specified.
- **Security:** logging redacts the submitted Vast key; no private SSH key is sent to the provider. Provider tests must use loopback only and synthetic credentials.

## Coverage

| ID | Model | Coverage | Cases |
| --- | --- | --- | --- |
| B01 | Boundary / equivalence partition | Platform username/password rules and Vast key trimmed length at 15/16 | T001 |
| B02 | Normal/alternate success / file integrity | Generate a pair, repair stale public half, remove public-only orphan, reuse exact provider key | T002 |
| B03 | Dependency failures / partial effects | Keygen, provider list, upload, and state-save failure ordering; idempotent retry after external key upload | T003 / GAP-008 |
| B04 | Input contract / unresolved normalization | Frontend-trimmed key versus direct native whitespace | T004 / GAP-011 |

Not applicable to the onboarding command: rental price selection, instance destruction, backup restore, streaming, or microphone behavior. OS secure-store behavior is covered separately by BE-S03-F002.

## Tests

### BE-S03-F001-T001 Validate the onboarding payload at native entry

- **Plan** P1 / unit / boundary-value and equivalence partition / new
- **Basis** R01 and B01. The direct validator assertion is `be_s03_f001_t001_validates_native_onboarding_payload_boundaries` in `src-tauri/src/commands/mod.rs`; lower-level platform validator tests remain separate.
- **Given** Call the pure validator with valid other fields and one varied field per row: `V01` username `"ab"`; `V02` username `"-user"`; `V03` username containing a space; `V04` password `"short"`; `V05` password `"-secret"`; `V06` password containing a quote; `V07` API key whose trimmed content is 15 characters; `V08` API key whose trimmed content is exactly 16 characters with no surrounding whitespace.
- **When** Call `validate_onboarding_payload` once per row.
- **Then** V01-V07 return validation errors and V08 succeeds. Error text must not include the rejected password or API key. This is a pure-validator claim only; it does not prove the command sent zero external requests.
- **Cleanup** None; use synthetic strings only.
- **Execution** Passed in `src-tauri/src/commands/mod.rs` with seven invalid rows plus the exact 16-character valid boundary; rejected password/API-key text is not echoed. `cargo test --locked --offline --features tauri/test --target aarch64-apple-darwin --manifest-path src-tauri/Cargo.toml commands::onboarding_validation_tests`.

### BE-S03-F001-T002 Generate, repair, and idempotently enroll only the public key

- **Plan** P1 / integration / file-state partitions and provider contract / new
- **Basis** R02/R03 and B02. The Unix-gated loopback service case is `be_s03_f001_t002_generates_repairs_and_uploads_only_the_public_key` in `src-tauri/src/services/ssh_keys.rs`.
- **Given** Use a unique temporary key directory, a fake executable selected through `NOLAND_SSH_KEYGEN_BIN`, and a loopback HTTP server that records method, path, bearer value, and JSON body. Exercise `V01` no files/provider lacks key; `V02` private key plus stale public file/provider lacks derived key; `V03` public-only orphan/provider lacks key; `V04` valid private/public pair and provider already has the normalized key; `V05` valid pair but provider list request fails.
- **When** Call `ensure_keypair` then `upload_public_key_if_missing` for each row.
- **Then** V01/V02/V03 create or repair a usable pair and send exactly one POST containing only the normalized public key; V04 sends zero POSTs; V05 returns the list error and sends zero POSTs. No request body or file ever contains the private key. Assert `ssh-keygen` arguments and generated/derived public-key agreement.
- **Cleanup** Restore the environment override, stop the loopback server, and remove only the unique temporary directory.
- **Execution** Passed five loopback cases using a mutex-protected POSIX fake selected through `NOLAND_SSH_KEYGEN_BIN` and the production `VastApiClient`. Exact keygen args, generated/derived key agreement, authorization, request counts, public-only POST payload, normalized duplicate avoidance, and list-failure no-POST behavior are asserted. `cargo test --locked --offline --features tauri/test --target aarch64-apple-darwin --manifest-path src-tauri/Cargo.toml services::ssh_keys::tests`.

### BE-S03-F001-T003 Commit onboarding only after required local/provider prerequisites

- **Plan** P1 / contract / ordering and partial-effect recovery / blocked
- **Basis** R01-R05 and B03. The command is registered, but a local Tauri `State`/command fixture is not confirmed (GAP-008).
- **Given** A temporary `AppContext`, isolated state/secret stores, fake keygen, and loopback Vast server. Set EDID mode to deterministic `Manual` so no host display detection is called. Exercise `V01` success; `V02` keygen failure; `V03` provider-list failure; `V04` upload failure; and `V05` local protected-state save failure after a successful public-key POST.
- **When** Invoke the registered onboarding command, then retry the final failure with the same provider state.
- **Then** V01 returns and persists onboarding-complete state and expected credential/key metadata only after all prerequisites. V02-V04 do not publish onboarding completion. For V05, local state remains unchanged; retry observes the uploaded public key and does not POST a duplicate. Assert exact GET/POST counts and ordering. Do not claim rollback of the provider key.
- **Cleanup** Restore fake-binary environment, stop the loopback server, discard the synthetic secure store, and remove the unique temp root.
- **Implementation** Block command-level coverage until GAP-008 is resolved. If no supported offline command fixture exists, keep T002 as service evidence and test `update_state` failure independently; do not use a live Tauri app or provider.

### BE-S03-F001-T004 Characterize native API-key whitespace handling

- **Plan** P1 / contract / normalization boundary / blocked
- **Basis** R01/R06 and B04. Frontend strips surrounding whitespace; native validator only uses `trim()` to count length, then the command constructs `VastApiClient` and persists the original value (GAP-011).
- **Given** A valid payload with the same 16-character synthetic API key in three forms: exact, leading space, and trailing space.
- **When** Pass each through native onboarding validation and the key-list request path using a counted loopback server.
- **Then** Record current behavior without asserting whether native code should normalize or reject: the exact form is sent unchanged; whitespace forms pass the length predicate but may fail header construction/provider authorization and are assigned unchanged if they reach state commit. Resolve the intended contract before making a normative assertion.
- **Cleanup** Stop the loopback server and discard synthetic state.
- **Implementation** Keep desired behavior blocked on GAP-011; do not emit or persist real API keys.

## Open questions

- GAP-008 — verify an offline Tauri command `State` fixture before asserting full command side effects.
- GAP-011 — decide whether native onboarding must normalize or reject surrounding API-key whitespace.
