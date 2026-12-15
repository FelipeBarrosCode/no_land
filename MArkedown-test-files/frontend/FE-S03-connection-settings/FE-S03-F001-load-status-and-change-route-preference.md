# FE-S03-F001 Load per-rental connection status and change a route preference

## Evidence

- Section: [FE-S03 · Connection settings](README.md).
- `src/features/settings/SettingsScreen.tsx:433-521`: refreshes the connection inventory when the Connection section is active; first status load requests all rentals, subsequent polling is Docker-only, is skipped while the document is hidden or a request is in flight, and uses `Promise.allSettled`.
- `src/features/settings/SettingsScreen.tsx:523-550,1480-1680`: route selection/repair handlers, error behavior, KVM/Docker controls, disabled options, and derived relay freshness.
- `src/lib/backend.ts:496-519`: exact IPC names and payload wrappers for status, preference, and repair.
- `src/lib/types.ts:294-301`: frontend response shape.
- Native KVM and Docker semantics are traced in [BE-S04](../../backend/BE-S04-network-transport-management/README.md); current route-timing copy is unresolved in GAP-014.
- No existing `scripts/*connection*.test.mjs` or `scripts/*settings*.test.mjs` file was found in the inspected glob; the component has no embedded test.

## Behavior

- **Observed R01:** opening the Connection section refreshes app state and accepts the refreshed inventory only when the Vast API key still matches the current frontend account.
- **Observed R02:** first connection-status load requests all visible rentals. Later 3-second refreshes request only Docker rentals; they do not issue KVM polling. Hidden documents and overlapping requests are skipped; cleanup cancels late results and clears the timer/listener.
- **Observed R03:** each status result is accepted only if its `instanceId` matches the requested rental. Rejected/mismatched reads remove that rental's previous status and mark it unavailable; a failed status poll does not replace the action error with a global status error.
- **Observed R04:** selecting a preference calls `set_instance_connection_preference` with `{payload:{instanceId,preference}}`; the UI updates its status only after success. A rejection displays the error, preserves the prior status, and always clears the switching marker.
- **Observed R05:** Docker relay diagnostics count as live only when the supervisor runs, sample state is `active`, no issue is present, and displayed sample age is under 5 seconds. Historical counters are explicitly labelled non-live when that test fails.
- **Unresolved presentation:** shared copy says route is chosen “on its next connection” and that the current stream keeps running, while the native KVM path applies Direct/TURN by mutating the active tunnel. Docker does defer the route until the next Play. Keep the normative wording assertion blocked (GAP-014).

## Coverage

| ID | Model | Coverage | Cases |
| --- | --- | --- | --- |
| B01 | State lifecycle / stale-response protection | First-load all rentals, Docker-only polling, hidden/in-flight cancellation, ID mismatch and unavailable state | T001 |
| B02 | Contract / failure and recovery | Exact IPC payload, success update, rejection preserves previous route and clears busy state | T002 |
| B03 | Freshness / observability | Running, active, issue, and age combinations determine live versus historical display | T003 |
| B04 | User-facing contract | KVM-now versus Docker-next-Play preference timing | T004 / GAP-014 |

Not applicable at this UI boundary: host RPC authentication, tunnel mutation, Cloudflare allocation, pairing, media playback, and hardware audio.

## Tests

### FE-S03-F001-T001 Load matching status and refresh only the eligible rentals

- **Plan** P1 / component / lifecycle, stale response and negative decision / new
- **Basis** R01–R03 and B01. `FE-S03-F001-T001 loads matching rentals and limits status refreshes` in `scripts/connection-settings.test.mjs` renders the production component.
- **Given** A rendered Settings screen with the Connection section active and synthetic KVM IDs 42/43 plus Docker ID 81. Control `getAppState` and each status promise.
- **When** Exercise rows: `V01` first load with all three fulfilled and matching IDs; `V02` one fulfilled result reports the wrong ID; `V03` one status promise rejects after a prior status existed; `V04` a subsequent polling tick while a prior request is pending; `V05` a polling tick while `document.hidden=true`; `V06` the 3-second Docker refresh after the first load.
- **Then** V01 requests all three and stores each matching response. V02/V03 remove that rental's old status and mark it unavailable without discarding successful neighbors. V04/V05 make no additional calls. V06 requests only ID 81. Unmount prevents any deferred result from publishing and removes the timer and visibility listener.
- **Cleanup** Resolve/reject deferred promises, restore document visibility, unmount, and clear fake timers.
- **Execution** Passed with compiled production TSX, fake Tauri IPC, deferred status promises, controlled visibility, fake intervals, and a deterministic clock. V01, V02, V03 and V04–V06 pass; stale completions after unmount do not publish and cleanup removes the timer/listener. `node --test scripts/connection-settings.test.mjs`.

### FE-S03-F001-T002 Change a route preference without optimistic state or stuck busy UI

- **Plan** P1 / component / command contract and dependency failure / new
- **Basis** R04 and B02. `FE-S03-F001-T002 route preferences and repair wait for IPC results` records the production backend adapter's Tauri invoke calls.
- **Given** Render one loaded KVM rental and one loaded Docker rental with their current preferences and a fake Tauri `invoke` recorder.
- **When** For `V01` select `auto`, `V02` select `direct`, and `V03` select `cloudflare_turn`; hold the native response pending, then resolve one row and reject another. For `V04` repair the KVM rental and resolve the command; for `V05` repair it and reject the command.
- **Then** Every preference invocation is `set_instance_connection_preference` with `{payload:{instanceId,preference}}` and no extra fields. While pending, the old status remains and the rental is marked switching. Success stores the returned matching status. Preference rejection preserves the previous status, displays the native error, and clears the switching marker. Repair invokes `repair_instance_connection` with `{instanceId}`; success stores its returned status, while rejection preserves the old status, displays the error, and clears the marker. The component must not claim the selected route became active merely because the dropdown changed.
- **Cleanup** Settle all deferred invokes, unmount, and reset the fake backend.
- **Execution** Passed for Auto/Direct/TURN and repair. The fake invoke recorder asserts exact preference `{payload:{instanceId,preference}}` and repair `{instanceId}` payloads, non-optimistic state, returned-state updates, rejection errors, and busy-marker cleanup. No actual window or rental. `node --test scripts/connection-settings.test.mjs`.

### FE-S03-F001-T003 Distinguish live Docker relay diagnostics from stale samples

- **Plan** P2 / component / boundary-value and observability / new
- **Basis** R05 and B03. `FE-S03-F001-T003 marks Docker samples live only while every freshness predicate holds` tests the rendered card at its age/health boundaries.
- **Given** Synthetic relay diagnostics for Docker rental 81 with a sample received at a deterministic `performance.now()` baseline.
- **When** Render `V01` a running supervisor with active snapshot, no issue, and age 4,999 ms; `V02` the same sample at age 5,000 ms; `V03` a stopped supervisor; `V04` a non-active snapshot; `V05` an issue-bearing snapshot.
- **Then** Only V01 displays live. V02 is stale; V03–V05 are not live. Snapshot values remain labelled historical whenever the live predicate fails, and no UI text describes outbound QUIC loss as inbound/video loss.
- **Cleanup** Restore the mocked performance clock and unmount.
- **Execution** Passed with deterministic `performance.now`; 4,999 ms is Live, 5,000 ms is Stale, and stopped/non-active/issue rows are Not live with historical labeling. Accessible copy names outbound QUIC loss and does not describe it as inbound video loss. `node --test scripts/connection-settings.test.mjs`.

### FE-S03-F001-T004 Resolve whether route selection is live for KVM or deferred

- **Plan** P1 / component / contract discrepancy / blocked
- **Basis** R04/R05 and B04. UI copy describes next-connection application for both runtime backends, but KVM Direct/TURN commands call the live transition path; Docker preference is stored for later Play. Product intent for the generic copy is unspecified (GAP-014).
- **Given** One active KVM stream and one active Docker stream with their respective route selectors.
- **When** Select a different route on each card and compare visible copy with the native behavior.
- **Then** Do not encode either “both apply next connection” or “both switch immediately” as the intended product promise until GAP-014 is decided. After decision, the component test must distinguish the two backends and explain that a route change does not necessarily stop the current stream.
- **Cleanup** Use only component doubles; no stream or tunnel is started.
- **Implementation** Block the normative wording assertion pending GAP-014; the current UI text may be characterized separately.

## Open questions

- GAP-014 — align route timing copy with KVM live tunnel switching and Docker next-Play preference behavior.
- GAP-008 — an offline Tauri command fixture is still needed for native command-level effects.
