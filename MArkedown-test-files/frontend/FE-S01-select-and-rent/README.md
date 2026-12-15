# FE-S01 · Select and rent a machine

- **Goal:** validate requested storage against the chosen offer and ensure Docker rental confirmation is authorized by the current quote.
- **Entrypoints:** `src/features/servers/ServerPickerModal.tsx` storage input and `confirmProvisioning`; `src/features/servers/useDockerTestOffers.ts` quote hook.
- **Shared fixtures:** the compiled component/fake React and IPC recorder in `scripts/instance-controls.test.mjs`; deterministic hook/timer harness in `scripts/offer-loading.test.mjs`.
- **Dependencies:** `src/lib/storageAllocation.ts`, Docker market/quote adapter, offer callbacks, and Tauri invoke boundary.
- **Features:** [FE-S01-F001](FE-S01-F001-validate-requested-storage.md), [FE-S01-F002](FE-S01-F002-confirm-only-a-current-docker-quote.md).
- **Priority:** storage boundary behavior P2; preventing stale paid quote submission P1.
- **Discovery:** partial. Native quote authorization and the full rental/provisioning route remain open (GAP-005).
