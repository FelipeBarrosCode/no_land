# BE-S02-F003 Preserve and recover a paid provider creation

## Evidence

- Section: [BE-S02 · Rental approval and provisioning](README.md).
- `src-tauri/src/services/provider_creation.rs:29-117`: validate account/backend/intent, then persist a unique pending attempt before submit.
- `src-tauri/src/services/provider_creation.rs:120-225`: recheck approval before provider call; confirmed IDs are checkpointed; definite rejection clears an unconfirmed attempt.
- `src-tauri/src/services/provider_creation.rs:327-451,454-508`: Docker reconciliation, KVM recovery, and explicit local acknowledgement after provider absence is checked again.
- `src-tauri/src/services/provider_creation.rs:527-603`: backend/settings match, pinned allocation match, and ambiguous-create refusal rules.
- `src-tauri/src/services/vast_api.rs:428-519,803-840`: PUT request, provider response classification, confirmation callback, hydration fallback, and backend-specific payload.
- `src-tauri/src/commands/mod.rs:2297-2318,3917-3967` and `src-tauri/src/services/app_exit.rs:196-216`: Docker rental return/reconciliation and quit-time KVM pending recovery.
- Existing provider helper assertions are listed in [BASELINE](../../BASELINE.md).

## Behavior

- **Observed R01:** `prepare` records an attempt with request ID, offer/machine identity, backend launch intent, timestamp, and provider-key fingerprint before `create_instance` is called.
- **Observed R02:** account, backend, template/storage, quoted Docker preferences, and pending-attempt state are checked again immediately before paid submission.
- **Observed R03:** a client-error response other than HTTP 408, or explicit provider `success:false`, is treated as a definite rejection and may clear the unconfirmed attempt. Network/timeout/server/malformed success outcomes remain ambiguous; the pending attempt blocks another paid request.
- **Observed R04:** a confirmed contract ID is sent to a callback before detail hydration. If GET details fail, the API returns a placeholder with that confirmed ID rather than pretending the create failed.
- **Observed R05:** KVM recovery selects the provider instance by confirmed ID, or by unique attempt label before confirmation; duplicate/mismatched machine identities are ambiguous. Recovery writes the correct instance/server identity and clears pending state.
- **Observed R06:** Docker reconciliation matches the pending Docker attempt by provider label/machine and account fingerprint; it records the Docker server without replacing a different active KVM instance.
- **Observed R07:** explicit `clear_unconfirmed` requires matching request ID/account, caller-confirmed absence, no confirmed ID, and a fresh provider list with no matching label. Provider-list errors do not clear the attempt.
- **Recovery limit:** no client retry of the paid PUT is authorized while pending state remains. User-visible resolution is to refresh/reconcile provider inventory or explicitly acknowledge confirmed absence.

## Coverage

| ID | Model | Coverage | Cases |
| --- | --- | --- | --- |
| B01 | Ordering/data integrity | Pending attempt saved before PUT; drifted account/settings means zero paid requests | T001 |
| B02 | Failure-point matrix | Definite rejection, HTTP 408, 5xx/transport ambiguity, malformed success, accepted create with failed GET | T002 |
| B03 | Recovery identity partition | Unique label, confirmed ID, absent/duplicate rows, wrong machine/backend; no arbitrary fallback | T003 |
| B04 | Decision table/security | Exact request/account + explicit absence + provider absence required to clear | T004 |

Not applicable: frontend quote freshness is covered by FE-S01-F002; Docker quote cache rules by F002. Feedback journaling is best-effort and not the paid-create authorization source.

## Tests

### BE-S02-F003-T001 Persist approval before PUT and refuse changed account or settings

- **Plan** P0 / contract / ordering and one-factor state mutation / new
- **Basis** R01/R02 and B01. Observed in `ProviderCreationService::prepare_intent` and `submit_intent`; no service-level request-count assertion was found.
- **Given** A synthetic KVM offer and state with an API-key fixture, KVM template, and 50 GB storage. First call `prepare`; verify the persisted pending attempt. Run `V01` with changed provider key, `V02` with changed storage, and `V03` with changed KVM template before `submit`. `V04` uses a Docker intent whose quoted preferences change before submit.
- **When** Submit each prepared attempt to a loopback-only/unreachable provider URL.
- **Then** A matching state has a durable pending attempt before any network PUT. Changed provider key, KVM storage/template, and Docker quoted-preference rows are rejected before PUT; assert zero requests and no second attempt. Do not infer that changing a non-storage KVM search preference is rejected; that contract is tracked by GAP-007.
- **Cleanup** Remove temporary state and drop each isolated context.
- **Implementation** Add tests inside `src-tauri/src/services/provider_creation.rs` so the `pub(super)` intent functions are accessible. Use `JsonStateStore` and an unreachable/counting provider endpoint. The no-network rejection rows need no listener. Proposed runner: `cargo test --locked --manifest-path src-tauri/Cargo.toml provider_creation`.

### BE-S02-F003-T002 Retain ambiguous create outcomes and checkpoint confirmed IDs

- **Plan** P0 / contract / failure-point matrix / extend
- **Basis** R03/R04 and B02. Existing `vast_api.rs::docker_create_reaches_exact_vast_endpoint_and_retains_id_if_details_fail` checks a successful PUT, callback ID, GET 503, and returned placeholder, but its callback is only an `AtomicU64`.
- **Given** Extend the loopback provider fixture to run `V01` definite 400 rejection; `V02` HTTP 408; `V03` HTTP 503; `V04` success without a contract ID; `V05` provider accepts the PUT but closes before returning its response; and `V06` accepted contract 81 followed by GET 503. For V06 use the real `ProviderCreationService` confirmation callback and temporary state.
- **When** Submit one prepared attempt for each isolated response sequence.
- **Then** Definite rejection clears only the unconfirmed attempt. HTTP 408/503, missing contract ID, and lost create response retain pending state and prevent another PUT. Accepted contract 81 is persisted as `confirmed_instance_id=81` before hydration; GET failure returns a placeholder for 81 and never triggers a second create. Assert PUT/GET counts and ordering.
- **Cleanup** Stop the server and remove local state files.
- **Implementation** Extend the loopback test in `src-tauri/src/services/vast_api.rs` or add the integrated case in `provider_creation.rs`; retain the existing successful payload assertions. Proposed runner: `cargo test --locked --manifest-path src-tauri/Cargo.toml docker_create_reaches_exact_vast_endpoint`.

### BE-S02-F003-T003 Recover only the matching provider allocation

- **Plan** P0 / integration / identity partition and restart recovery / new
- **Basis** R05/R06 and B03. Existing `recovery_pins_confirmed_contract_and_never_adopts_an_active_fallback` exercises only the pure matcher; the Docker reconciliation test does persist a matched allocation without replacing active KVM.
- **Given** A saved pending KVM attempt and local provider-list responses for `V01` one exact label+machine row; `V02` no matching row; `V03` duplicate matching labels; `V04` wrong machine; `V05` confirmed ID 81 with a different row also sharing its label; and `V06` a matching label/machine whose reported backend disagrees with the saved intent.
- **When** Call `ProviderCreationService::recover` with the matching synthetic `VastApiClient`.
- **Then** Only the unique valid row is adopted. Confirmed ID 81 takes precedence over labels; wrong/multiple/absent matches return an ambiguity error, preserve the pending attempt, and never issue PUT. On success, exact ID/offer/backend/machine are persisted, `instance_created` is set, and pending state is cleared.
- **Cleanup** Remove temporary state and close the loopback listener.
- **Implementation** Add an async Rust service test in `src-tauri/src/services/provider_creation.rs`, reusing its existing JSON fixture style and the Vast loopback helper pattern. Proposed runner: `cargo test --locked --manifest-path src-tauri/Cargo.toml provider_creation`.

### BE-S02-F003-T004 Clear a pending attempt only after explicit, fresh absence confirmation

- **Plan** P0 / integration / decision table and negative authorization / new
- **Basis** R07 and B04. Observed in `ProviderCreationService::clear_unconfirmed`; no assertion was found for its provider recheck.
- **Given** A saved pending attempt with a request ID and matching provider fingerprint. Exercise `V01 confirmed_absent=false`, `V02` wrong request ID, `V03` attempt already has confirmed ID, `V04` provider list contains the attempt label, `V05` provider list is empty with exact confirmation, `V06` provider list errors, and `V07` provider-key fingerprint changed before clear.
- **When** Call `clear_unconfirmed` with the row's request ID/flag and loopback provider response.
- **Then** Only V05 clears pending state. All other rows return errors and retain it; provider-list failure never counts as absence. Assert zero GETs for V01-V03/V07 (preflight rejection), exactly one GET for V04-V06, and zero PUTs for all rows.
- **Cleanup** Stop the provider fixture and remove the temporary state.
- **Implementation** Add a loopback-backed test in `src-tauri/src/services/provider_creation.rs`; keep all responses synthetic. Proposed runner: `cargo test --locked --manifest-path src-tauri/Cargo.toml clear_unconfirmed`.

## Open questions

- GAP-008 — Confirm a deterministic local fixture for Tauri-managed orchestration and provider callbacks; service-level `AppContext` tests can be added independently.
