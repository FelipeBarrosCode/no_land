# FE-S02-F001 Submit valid onboarding credentials

## Evidence

- Section: [FE-S02 · Onboarding and credentials](README.md).
- `src/app/App.tsx:194-201`: root route shows `OnboardingScreen` while `onboardingCompleted` is false.
- `src/features/onboarding/OnboardingScreen.tsx:29-72,233-261`: local form state, validation, key-only trimming, submit button, and tutorial.
- `src/lib/platformCredentials.ts:1-14`: frontend platform-credential allowlists.
- `src/lib/types.ts:900-904` and `src/lib/backend.ts:149-153`: camelCase payload contract and `complete_onboarding` IPC wrapper.
- `src/store/appStore.ts:1044-1083,1367-1385`: busy/error handling; complete command then rented-instance refresh before publishing new app state.
- Native credential validation and command effects are specified under [BE-S03-F001](../../backend/BE-S03-onboarding-credential-persistence/BE-S03-F001-enroll-credentials-and-managed-ssh-key.md).
- Existing frontend/native validator assertions are listed in [BASELINE](../../BASELINE.md).

## Behavior

- **Observed R01:** submit marks all fields touched and does not call `onSubmit` if any validator reports an error.
- **Observed R02:** platform username/password are submitted exactly as entered; only `vastApiKey` is trimmed before constructing `{appUsername, appPassword, vastApiKey}`.
- **Observed R03:** the Continue button is disabled while `busy`; the form itself remains rendered during the request.
- **Observed R04:** store sets a blocking busy action, calls `complete_onboarding`, then calls `get_rented_instances`; it publishes `appState` only after both complete. A rejected command is caught by `runBusyTask`, sets the error, and leaves the prior app state and form values in place.
- **Observed R05:** if the native command commits onboarding but the subsequent rental-list read fails, the store does not publish the returned completed state. This is not specified as desired UX (GAP-010).
- **State/effects:** the form component keeps its values in local React state; it does not persist a draft or tutorial progress.

## Coverage

| ID | Model | Coverage | Cases |
| --- | --- | --- | --- |
| B01 | Equivalence partitioning / negative decision | Invalid username, password, and trimmed API-key length are independently rejected; no callback | T001 |
| B02 | Normal success / contract | Exact field names and values; trim API key only; one callback | T002 |
| B03 | Failure and recovery / state transition | Native rejection leaves onboarding visible and values retryable | T003 |
| B04 | Post-commit partial failure | Persisted native success followed by rental-list failure and frontend reconciliation | T004 / GAP-010 |
| B05 | Concurrency / duplicate action | Busy button cannot trigger another submit | T002 |

Not applicable at this UI boundary: provider SSH-key upload, secure-store migration, provider billing, backup/restore, and remote setup. Native authorization and persistence have separate feature owners.

## Tests

### FE-S02-F001-T001 Reject invalid fields independently without submitting

- **Plan** P1 / component / equivalence partition and negative decision / new
- **Basis** R01 and B01. Observed in `OnboardingScreen`, `errors` and `submitForm`; exercised by the nine-row component case in `scripts/onboarding.test.mjs`.
- **Given** Complete the tutorial to expose the form. For each fresh render, keep the other two fields valid and vary only one input: `V01` username `""`; `V02` username `"ab"`; `V03` username `"-user"`; `V04` username `"us er"`; `V05` password `"short"`; `V06` password `"-secret"`; `V07` password `"sec ret"`; `V08` API key `"123456789012345"`; `V09` API key `" 123456789012345 "`.
- **When** Click Continue once for each row.
- **Then** The invalid field's error is visible, the fake `onSubmit` recorder remains at zero calls, and the raw platform credentials are not emitted. Each row must fail independently rather than being masked by another invalid field.
- **Cleanup** Unmount each render and clear the fake callback recorder.
- **Execution** Passed in `scripts/onboarding.test.mjs` using compiled production TSX, rendered tutorial controls, and a fake submit recorder. `node --test scripts/onboarding.test.mjs scripts/platform-credentials.test.mjs`.

### FE-S02-F001-T002 Submit the exact valid payload once

- **Plan** P1 / component / contract and duplicate-action / new
- **Basis** R02/R03 and B02/B05. Observed in `submitForm`; exact payload and disabled-busy click are exercised in `scripts/onboarding.test.mjs`.
- **Given** A completed tutorial and valid fields: username `"Player_1.test-name"`, password `"Ab9._~!@#%^*+=,:?/-"`, and API key `" 1234567890123456 "`. Use a deferred `onSubmit`.
- **When** Click Continue and keep the promise pending; then render with `busy=true` and attempt another click.
- **Then** The first call is exactly `{appUsername:"Player_1.test-name", appPassword:"Ab9._~!@#%^*+=,:?/-", vastApiKey:"1234567890123456"}`; platform fields are not normalized. The busy render prevents another callback call.
- **Cleanup** Resolve the deferred promise and unmount.
- **Execution** Passed in `scripts/onboarding.test.mjs` with a deferred callback; asserts exact values/call count and the rendered disabled control while the request is pending. `node --test scripts/onboarding.test.mjs scripts/platform-credentials.test.mjs`.

### FE-S02-F001-T003 Keep values available after native rejection

- **Plan** P1 / component / dependency failure and retry / new
- **Basis** R04 and B03. Observed in `runBusyTask`; rejection and retry are exercised through the real Zustand action with the backend adapter replaced by an in-memory double.
- **Given** A valid filled form, `onboardingCompleted=false`, and fake IPC that rejects `complete_onboarding` with a synthetic native error. No provider or key-generation process is involved.
- **When** Submit once, await the store task, then submit the same form again after replacing the fake IPC result with success.
- **Then** After the first attempt the error is surfaced, `appState.onboardingCompleted` remains false, the form values remain intact, and no `get_rented_instances` call occurs. The retry sends the same normalized payload and is not blocked by stale `busy` state.
- **Cleanup** Resolve/reject deferred IPC calls, reset the store, and unmount.
- **Execution** Passed in `scripts/onboarding.test.mjs`; the fake adapter rejects `completeOnboarding`, records the skipped rental read, then permits a retry with the same normalized payload. The crash-report side effect is stubbed. This is store-level double coverage, not IPC dispatch. `node --test scripts/onboarding.test.mjs scripts/platform-credentials.test.mjs`.

### FE-S02-F001-T004 Reconcile a post-commit rental-list failure

- **Plan** P1 / component / partial-success state transition / blocked
- **Basis** R04/R05 and B04. `complete_onboarding` persists before `runOnboarding` requests `get_rented_instances`; desired user-visible recovery is not specified (GAP-010).
- **Given** Native `complete_onboarding` returns a state with `onboardingCompleted=true`, then the fake rental-list IPC rejects.
- **When** Run the store action and inspect state and rendered route before and after a fresh `initialize`.
- **Then** Current observed behavior is an error with stale in-memory `onboardingCompleted=false`; a fresh initialization loads the persisted completed state and dashboard, with instance availability handled independently. Do not assert that the current screen behavior is the desired contract until the product chooses between immediate dashboard with unavailable inventory and retry/reload guidance.
- **Cleanup** Reset fake state, deferred calls, and component/store fixtures.
- **Implementation** Keep this as a characterization test or blocked desired assertion in `scripts/onboarding.test.mjs`; resolve GAP-010 before turning current behavior into an acceptance requirement.

## Open questions

- GAP-010 — decide the visible recovery when native onboarding has committed but the follow-up rental inventory request fails.
- GAP-011 — native API-key whitespace handling differs from the frontend's trim-only payload contract; see BE-S03-F001.
