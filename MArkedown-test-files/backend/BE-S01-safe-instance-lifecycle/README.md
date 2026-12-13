# BE-S01 · Safe instance lifecycle

- **Goal:** cancel and safely stop only the selected provisioning rental before a confirmed provider delete; preserve state on failure and clean up only the matching account/instance after success.
- **Entrypoints:** `src/store/appStore.ts::destroyInstance`, `src/lib/backend.ts::destroyInstance`, registered Tauri `destroy_instance`, MCP adapter and quit cleanup (the latter two are only partially reviewed).
- **Shared fixtures:** no existing service-level lifecycle integration fixture was found in the inspected paths. Proposed test-local `JsonStateStore` under a unique temp root and a loopback-only scripted HTTP server; no live provider.
- **Dependencies:** `AppContext`, `InstanceLifecycleService`, `VastApiClient`, persisted app state, orchestration target/cancel markers.
- **Features:** [BE-S01-F001](BE-S01-F001-destroy-only-after-a-safe-stop-and-provider-confirmation.md).
- **Priority:** P0 for preventing deletion while target work is unsafe, cross-target deletion, or stale-account local reconciliation; P1 for reservation/provider acknowledgement predicates.
- **Discovery:** partial. The 180-second timeout lacks verified virtual-time support (GAP-002); quit-all, pause/backup policy, remote backup handling, and broader lifecycle paths remain pending.
