# BE-S04-F001 Admit status, repair, and per-rental route preference operations

## Evidence

- Section: [BE-S04 · Network transport management](README.md).
- `src-tauri/src/commands/connection.rs:39-54,96-181`: unknown/Docker/KVM backend admission, status, and forced repair.
- `src-tauri/src/commands/connection.rs:184-320`: preference gates; Docker stores a next-Play preference; KVM Direct/TURN switches before persisting the new preference; Auto optionally evaluates after persistence.
- `src-tauri/src/commands/connection.rs:56-93,363-492`: TURN disable/clear first switches active KVM relay paths to Direct, stops remaining allocations, then commits settings/secret effects.
- `src-tauri/src/commands/mod.rs:2799-2855`: Docker preference save guards against account change, destroying instance, disabled TURN, unsupported desktop relay, and only updates Docker rentals.
- `src-tauri/src/services/docker_stream_transport.rs:42-43,109-141`: desktop TURN capability and generation-scoped local diagnostics.
- `src-tauri/src/services/app_context.rs:193-213,215-233`: live WireGuard mutation uses a try-guard; state persistence occurs before in-memory publication.
- `src/features/settings/SettingsScreen.tsx:1480-1680`: frontend feature gates are specified in [FE-S03-F001](../../frontend/FE-S03-connection-settings/FE-S03-F001-load-status-and-change-route-preference.md).
- No embedded test module was found in `commands/connection.rs`; command wrappers take `tauri::State`. See GAP-008.

## Behavior

- **Observed R01:** connection status returns NotFound for an unregistered rental. Docker status intentionally hides stale KVM endpoints/profiles, marks both KVM paths unavailable, returns stored Docker preference and local relay diagnostics, and does not read the control-secret vault. Unknown backend fails closed rather than being assumed KVM.
- **Observed R02:** KVM status reads the control secret to report whether manual TURN switching is available; `manualTurnSwitchingEnabled` also requires TURN enabled. Automatic selection requires both rollout environment switches.
- **Observed R03:** Cloudflare TURN preference is rejected unless settings are enabled, secure credentials exist, and Docker builds support TURN when the target is Docker. Docker saves only its preference and returns status; it does not start/stop the current relay.
- **Observed R04:** KVM Direct switches now. KVM TURN first ensures the remote network agent, then switches. Auto persists first and only invokes evaluation when automatic-selection gates are enabled. A failed switch does not commit the requested preference.
- **Observed R05:** `repair_instance_connection` accepts only confirmed KVM. It ensures the remote agent, then force-runs the persisted preference: Direct or TURN as pinned; Auto uses current active transport or Direct if none. Force bypasses the same-active early return.
- **Observed R06:** saving disabled Cloudflare settings still calls `test_credentials` before deactivation; clearing is a separate command. Disabling/clearing active relay allocations switches active KVM instances to Direct first. Stop failures during the disable helper are warning-only; a failed update restores the previous secure-store secret where possible.
- **Unresolved:** KVM transaction and settings-command failure effects lack a local managed-State/host/tunnel fixture. Cloudflare credential validation uses a hard-coded provider base URL and must not be exercised against live services during testing (GAP-008, GAP-015, GAP-017).

## Coverage

| ID | Model | Coverage | Cases |
| --- | --- | --- | --- |
| B01 | Equivalence / negative decision | Known KVM versus Docker versus unknown backend | T001 |
| B02 | Capability / secret gate | TURN disabled, missing secret, unsupported Docker helper, valid capability | T002 |
| B03 | State transition / effect ordering | Docker preference-only; KVM immediate route; Auto stores before optional evaluator | T003 |
| B04 | Multi-instance cleanup / failure | TURN disable/clear and active allocation ordering | T004 |

Not applicable to status/preference admission: actual tunnel mutation, remote agent deployment, provider TURN allocation, stream media, and audio.

## Tests

### BE-S04-F001-T001 Fail closed for Docker and unconfirmed KVM backends

- **Plan** P0 / unit / negative decision table / new
- **Basis** R01 and B01. `commands::connection::admission_tests::be_s04_f001_t001_fails_closed_for_docker_and_unconfirmed_backends` directly exercises the pure helper.
- **Given** Instance ID 42 and backend values `V01 Some(Kvm)`, `V02 Some(Docker)`, and `V03 None`.
- **When** Call `require_kvm_backend(..., "VM connection switching")`.
- **Then** V01 succeeds; V02 and V03 return distinct actionable errors and perform no IPC, state, vault, SSH, or tunnel effects. Keep “unknown is not KVM” explicit.
- **Cleanup** No persistent fixture is needed.
- **Execution** Passed with confirmed KVM, Docker, and unknown-backend rows; Docker/unknown errors are distinct and actionable. The helper has no state/context parameter, so no external effects are reachable. `cargo test --locked --offline --features tauri/test --target aarch64-apple-darwin --manifest-path src-tauri/Cargo.toml be_s04_f001_t001` (offline native-link environment).

### BE-S04-F001-T002 Enforce TURN enablement, credentials, and desktop capability

- **Plan** P1 / command / decision table and protected dependency / blocked
- **Basis** R02/R03 and B02. Native command branches depend on `AppContext`, secure storage, and build capability; the command harness and injected secret backend are unverified (GAP-008, GAP-012).
- **Given** An isolated persisted KVM or Docker rental and synthetic settings/secret status. Cover `V01` TURN disabled, `V02` enabled but secret absent, `V03` Docker helper unsupported, `V04` all requirements met, and `V05` unconfirmed backend.
- **When** Call `set_instance_connection_preference` for `cloudflare_turn` or request repair/status for the unconfirmed backend.
- **Then** V01–V03/V05 reject before preference, route, or remote-host mutation. V04 passes admission and continues to the correct backend-specific route path. Assert no secret value appears in response or diagnostics.
- **Cleanup** Use synthetic secrets in an isolated in-memory vault; clear the per-instance state and drop the context.
- **Implementation** Block command side-effect claims until an offline `State<AppContext>` fixture exists; keep the pure build/capability predicate test independent. Do not invoke an actual OS vault or remote machine.

### BE-S04-F001-T003 Distinguish Docker next-Play preference from KVM route switching

- **Plan** P1 / integration / state and side-effect ordering / blocked
- **Basis** R03/R04 and B03. Docker calls `set_docker_play_preference`; KVM Direct/TURN invoke `ConnectionManager::switch` before preference commit, while Auto may evaluate only after commit.
- **Given** A local context with one active Docker rental and one active KVM rental, fake remote/tunnel dependencies, and automatic-selection flags disabled/enabled in isolated runs.
- **When** Select Direct, Cloudflare TURN, and Auto for both backends.
- **Then** Docker saves only the requested preference and leaves active relay generation/process unchanged. KVM Direct/TURN switch immediately and commit preference only after switch success. KVM Auto persists first; with automatic selection disabled it does not request a switch; when enabled it enters evaluation. A failed KVM switch leaves the old preference intact while reporting the failed transition.
- **Cleanup** Drop local fake contexts and stop all local fake relay/tunnel processes.
- **Implementation** Block the orchestration assertion until a local fake HostControl/GotaTun seam is available (GAP-015). Do not connect to a rented VM or run the desktop app.

### BE-S04-F001-T004 Deactivate TURN before clearing or disabling its credentials

- **Plan** P1 / command / multi-instance ordering and rollback / blocked
- **Basis** R06 and B04. `save_cloudflare_turn_settings` calls the provider validator before disable; `clear_cloudflare_turn_settings` switches active TURN first; update failure attempts to restore the prior secret.
- **Given** Synthetic enabled settings, two KVM rentals (one active TURN, one inactive but allocated), and one Docker rental with a TURN preference.
- **When** Exercise save-disabled and clear paths with success/failure at provider validation, direct switch, stop allocation, secret deletion/store, and persisted-state save.
- **Then** Do not encode effects for any external-provider row until a local credential endpoint seam exists (GAP-017). Once the offline fixture exists, active KVM must leave TURN before allocation stop; disabled/stored settings and Docker preference fallback must persist consistently; state-save failure must preserve or restore the previous secret without publishing a partial state. Warning-only remote stop failure must be asserted distinctly from switch failure.
- **Cleanup** Synthetic in-memory secrets and local command doubles only.
- **Implementation** Block the command matrix on GAP-008 and GAP-017. Never call Cloudflare or modify a user's actual keychain.

## Open questions

- GAP-008 — verify an offline Tauri managed-state command fixture.
- GAP-012 — preserve isolated non-OS secure-store doubles for secret-presence branches.
- GAP-015 — provide a deterministic local tunnel/host-control seam for KVM switch assertions.
- GAP-017 — provide an injected local TURN credential API/bridge fixture; never use live credentials.
