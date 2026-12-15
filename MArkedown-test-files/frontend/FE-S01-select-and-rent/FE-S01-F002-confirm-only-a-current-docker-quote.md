# FE-S01-F002 Confirm only a current Docker quote

## Evidence

- Section: [FE-S01 · Select and rent a machine](README.md).
- `src/features/servers/useDockerTestOffers.ts:88-115`: quote request key is `[marketId, candidateKey, storageGb]`; effect cancels an obsolete request and exposes only the matching key.
- `src/features/servers/ServerPickerModal.tsx:306-347`: selected offer, input, current quote readiness, submit guard, input-ref revalidation, Docker payload, KVM callback, and cleanup.
- Existing component assertions: `scripts/instance-controls.test.mjs:158-325`.
- Existing hook/timer assertions: `scripts/offer-loading.test.mjs:10-126`.
- Native quote authorization/provider rental receiver was not traced end-to-end (GAP-005).

## Behavior

- **Observed R01:** Docker confirmation is enabled only for valid storage with a quote whose `storageGb` equals current numeric input.
- **Observed R02:** immediately before submission, `confirmProvisioning` rereads `storageInputRef.current` and rejects if the quote capacity differs.
- **Observed R03:** a Docker rent request carries `quoteId` and `candidateKey`, not client-supplied `storageGb`; KVM calls `onSelectOffer(candidateKey, effectiveStorage)` without Docker quote.
- **Observed R04:** a mutable submission ref blocks a second confirm while the first request is pending.
- **Observed R05:** hook results are scoped to market/candidate/storage and obsolete effect cleanup prevents a resolved old request from replacing the current result.
- **Recovery:** failed Docker request displays rental error and refreshes market; modal clears selection in `finally`.
- These are code observations, not claims about server-side quote expiry or provider billing.

## Coverage

| ID | Model | Coverage | Cases |
| --- | --- | --- | --- |
| B01 | Decision table + concurrency | Current quote / stale quote / no quote crossed with unchanged or changed storage; only exact current quote may rent | T001 |
| B02 | Concurrency and time | Old quote resolves after changed input; old result cannot become current; newer quote resolves afterward | T002 |
| B03 | Normal/alternate success + duplicate request | KVM routes to offer callback; Docker uses approved quote; rapid repeated click produces one rent call | T003 |
| B04 | Contracts/data integrity | Quote request and rent payload field names, capacity binding, and omission of client `storageGb` | T001/T003 |

Nonapplicable in the client feature: backup/restore, local persistence migration, provider retry safety, and hardware behavior. Provider-side authorization is outside current evidence (GAP-005).

## Tests

### FE-S01-F002-T001 Do not rent with the 150 GB quote after input changes to 151 GB

- **Plan** P1 / component / concurrency race / extend
- **Basis** R01–R04 and B01/B04. Observed in `ServerPickerModal.tsx`, `confirmProvisioning`; partial existing assertion in `scripts/instance-controls.test.mjs`, “Docker and KVM share the card and confirmation but only submit to their own backend”.
- **Given** A Docker offer has 200 GB available and a valid quote `{quoteId:"quote-150", storageGb:150}`. The user changes input to `"151"`; hold the replacement quote pending. Use a fake IPC recorder and no live backend.
- **When** Render the changed input and invoke the current confirm handler while replacement quote is pending; then resolve the matching quote as `{quoteId:"quote-151", storageGb:151}` and confirm once.
- **Then** While pending, confirmation is disabled and the stale handler cannot issue `rent_docker_test_offer`; assert zero rental calls. After the current quote resolves, exactly one rental call carries `quoteId:"quote-151"` and the selected candidate key, with no `storageGb` field. A regression that submits 150 GB for 151 GB must fail.
- **Cleanup** Resolve/reject every deferred promise, unmount the harness, and clear fake timers/listeners.
- **Implementation** Extend the existing compiled component test in `scripts/instance-controls.test.mjs`; use deferred quote promises in the hook double and record actual `invokeSafe` calls. Do not rely only on a disabled-button assertion. Proposed focused invocation: `node --test scripts/instance-controls.test.mjs`.

### FE-S01-F002-T002 Ignore a late quote response for the previous request key

- **Plan** P1 / component / stale-response concurrency / new
- **Basis** R05 and B02. Observed in `useDockerStorageQuote`, `active` cleanup and `result?.key === key`; no existing assertion resolves two requests out of order.
- **Given** Issue quote request A for `(market,candidate,150)` and request B for `(market,candidate,151)`. Use deferred promises and a deterministic effect harness.
- **When** Change to B, resolve A first, render B, then resolve B and render again.
- **Then** After A resolves, B remains loading with no quote; A's `quoteId` is never exposed as current. After B resolves, only B's ID/storage is exposed. No rental command is sent by the hook.
- **Cleanup** Resolve all deferred promises and run effect cleanup; clear fake timers.
- **Implementation** Add a focused hook test to `scripts/offer-loading.test.mjs` or extend its existing harness. Assert effect cleanup, request payloads, and returned hook values without sleeps. Proposed invocation: `node --test scripts/offer-loading.test.mjs`.

### FE-S01-F002-T003 Suppress duplicate confirmation and preserve backend-specific routing

- **Plan** P1 / component / duplicate-action and contract / reuse
- **Basis** R03/R04 and B03/B04. Existing assertion in `scripts/instance-controls.test.mjs`, test “Docker and KVM share the card and confirmation but only submit to their own backend”.
- **Given** Existing component harness and an unresolved first Docker rent request; also use its existing KVM offer branch.
- **When** Invoke the same Docker confirm callback twice before resolving the first request; separately confirm a valid KVM selection.
- **Then** One `rent_docker_test_offer` call occurs with quote ID/candidate and no storage override; KVM calls `onSelectOffer` with its candidate and selected capacity and never invokes Docker rent.
- **Cleanup** Resolve the pending Docker request and clear component state as the existing test does.
- **Implementation** Reuse the existing assertion and harness in `scripts/instance-controls.test.mjs`; do not duplicate the scenario in a second test file. Proposed invocation: `node --test scripts/instance-controls.test.mjs`.

## Open questions

- GAP-005 — trace backend quote validation, quote expiry/replay policy, rent command authorization, and the later provisioning result before defining server-side expectations.
