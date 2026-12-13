# BE-S04-F002 Apply a KVM transport profile transactionally

## Evidence

- `src-tauri/src/services/connection_manager.rs:535-1033`: allocation lock then non-waiting WireGuard mutation guard; previous runtime snapshot; target preparation; host profile prepare; GotaTun MTU/endpoint update; end-to-end validation; host commit; client-state commit.
- `src-tauri/src/services/connection_manager.rs:1036-1197,1254-1341`: Direct/Cloudflare TURN target resolution, reuse criteria, authenticated probes, one fresh allocation retry, and conservative MTU fallback.
- `src-tauri/src/services/connection_manager.rs:1859-2012`: authenticated target probe, tunnel/Sunshine validation, and rollback helpers.
- `src-tauri/src/services/connection_manager.rs:2047-2131`: persisted phase/terminal transition writes.
- `src-tauri/src/services/network_control.rs:87-165,241-279`: authenticated control WebSocket, 10-second call/read/write timeout, sequence/request correlation, host revision tracking.
- `src-tauri/src/services/network_agent.rs:72-178`: standalone remote-agent ensure/deploy path; `HostControl` can fall back to local control over SSH when tunnel control cannot connect.
- `docs/networking/connection/transitions.md`: documented transaction phases, six commit checks, single mutation, and allocation-lock-before-transition-lock ordering.
- Existing desktop tests exercise parsers/metrics and two state predicates; none invokes `switch_inner`. Full local orchestration seam is unresolved (GAP-015).

## Behavior

- **Observed R01:** lock order is always network-allocation lock then the exclusive WireGuard mutation guard. The mutation guard rejects a concurrent managed tunnel operation instead of queueing it.
- **Observed R02:** before preparing a host profile, native code persists a `ValidatingTarget` transition and snapshots active GotaTun endpoint/MTU. Direct target requires a saved endpoint; probe endpoint defaults to host tunnel `10.77.0.1:6201`. TURN requires enabled state, obtains/reuses a host allocation, and requires an authenticated target probe; an initial TURN probe failure may trigger exactly one fresh allocation and probe.
- **Observed R03:** host `prepare_connection_profile` journals the old MTU before applying the requested MTU and returns read-back. Desktop then updates GotaTun MTU/endpoint and validates the pending host profile, active runtime endpoint/traffic and Sunshine control TCP 47990 before requesting host commit.
- **Observed R04:** only after host commit does the desktop persist active transport/profile and `Completed`. If that local save fails, the already-committed host profile is not rolled back; client transition remains `Committing` for later repair/reconciliation.
- **Observed R05:** several pre-commit errors attempt endpoint/MTU rollback and host abort. Some error exits return without writing `Failed` (`get_status`/identity errors, prepared MTU mismatch, some persistence/task errors, and host commit error). The previous preference is not committed by the command, but the last transition phase can remain nonterminal; desired terminal-status policy is unresolved (GAP-018).
- **Observed R06:** when a persisted transition is `Committing`, maintenance can query the host committed profile and the managed client runtime. It reconciles only if host endpoint/MTU exactly match; otherwise it returns a state error. The maintenance task is started by desktop setup.
- **Open contract/seam:** the production switch path depends on managed GotaTun control, host control, UDP probes, host SSH fallback, and potentially Cloudflare services. A test-only multi-endpoint harness was not found (GAP-015); do not test with a live rental.

## Coverage

| ID | Model | Coverage | Cases |
| --- | --- | --- | --- |
| B01 | State transition / concurrency | Allocation-lock order, single mutation, transition phase progression | T001 |
| B02 | Contract / success | Host prepare/read-back, endpoint and MTU update, tunnel/Sunshine validation, host then client commit | T001 |
| B03 | Failure / rollback | Prepare, endpoint mutation, target validation, host commit and abort boundaries | T002/T003 |
| B04 | Distributed commit / restart | Local save failure after host commit and exact-match reconciliation | T004 |
| B05 | Recovery / target choice | Repair repeats pinned target; Auto repairs active target or defaults to Direct | T005 |
| B06 | Failure-state observability | Terminal `Failed` versus a persisted nonterminal phase after returned errors | T003 / GAP-018 |

Not applicable to the host-only transaction fixture: actual Cloudflare credentials/provider, physical network quality, paid rentals, or media/audio behavior.

## Tests

### BE-S04-F002-T001 Commit one verified Direct profile end to end

- **Plan** P0 / integration / transactional success and lock ordering / blocked
- **Basis** R01–R04 and B01/B02. The documented transition is strong, but current code has no injectable host-control/GotaTun/probe dependencies.
- **Given** Synthetic KVM state with active transport TURN, saved Direct target and tunnel config; a local fake host control; a fake GotaTun helper; loopback authenticated probe responder; and a local Sunshine TCP listener.
- **When** Request Direct and advance each barrier in order: snapshot, prepare profile, host MTU read-back, client MTU/endpoint, target validation, commit, local state save.
- **Then** Exactly one new transition/profile revision is used; host prepare carries previous/current revision and a lease; MTU and endpoint are set before validation; the host commit precedes client `activeTransport=direct`; success returns `Completed` and increments `clientRevision` once. A concurrent mutation is rejected, and no actor acquires the lock order in reverse.
- **Cleanup** Stop local helper/listener, remove temporary config/state roots, and drop context.
- **Implementation** Block until GAP-015 provides the local multi-endpoint harness. If added, use loopback only; no remote SSH, public UDP, provider account, or real GotaTun interface.

### BE-S04-F002-T002 Abort before client mutation when target preparation or host prepare fails

- **Plan** P1 / integration / dependency failure and no-mutation guarantee / blocked
- **Basis** R02/R03 and B03. Fail before host preparation for a missing Direct endpoint; fail at each host target/probe/prepare boundary using local doubles.
- **Given** An active profile and a complete snapshot of endpoint, MTU, preference, active transport, and profile revision. Include a TURN-disabled row and a local failed authenticated probe.
- **When** Attempt the unsupported target and each injected target/host-prepare failure.
- **Then** No GotaTun endpoint or MTU mutation occurs before a target is accepted. If host prepare created a pending journal but returned an ambiguous transport error, native issues an idempotent abort. Requested preference and active transport remain unchanged. Assert the returned error and actual persisted transition phase separately; do not require a terminal phase until GAP-018 is decided.
- **Cleanup** Ensure any fake host pending profile is aborted; delete local fixture state.
- **Implementation** Block orchestration assertions on GAP-015. Use local doubles and exact call logs; do not wait for a real 2-minute host lease.

### BE-S04-F002-T003 Roll back the client and host profile after endpoint validation fails

- **Plan** P0 / integration / compensation and partial failure / blocked
- **Basis** R03/R05 and B03/B06. `switch_inner` records `RollingBack`, restores the previous client endpoint/MTU, aborts the prepared host profile, and then attempts to persist a failed transition.
- **Given** A transaction that has successfully prepared the host profile and applied the target MTU/endpoint; inject failure in one of the target validation checks: mismatched active runtime endpoint, failed authenticated host pending-profile confirmation, unreachable Sunshine port, or inactive tunnel.
- **When** Let validation reach its deadline-free injected failure result.
- **Then** The previous endpoint and MTU are restored; host abort receives the exact operation/transition/profile revision; host pending profile is cleared; active transport/preference remain at the previous committed values. Assert `Failed` only for branches that successfully persist it; keep the observed nonterminal branches characterized pending GAP-018.
- **Cleanup** Release all local gates/listeners and remove temporary state/config.
- **Implementation** Block until GAP-015 provides a controllable fake helper and validator dependencies; inject a failure result rather than sleeping for the production 15-second deadline.

### BE-S04-F002-T004 Reconcile a host commit after local state persistence fails

- **Plan** P1 / integration / distributed commit and restart recovery / blocked
- **Basis** R04/R06 and B04. The source explicitly preserves the verified tunnel when host commit is durable but the client state save fails.
- **Given** A fake host that durably commits the new profile, a matching fake GotaTun endpoint/MTU, and an injected client `StateStore::save_state` failure after host commit.
- **When** Switch route; confirm the command errors; then invoke committed-profile reconciliation as a simulated maintenance/restart recovery.
- **Then** Failed local save does not trigger one-sided tunnel/host rollback; state retains `Committing`. Reconciliation requires exact instance identity and committed host profile plus exact active endpoint/MTU, then publishes active transport/profile and a completed transition. Mismatch rows return an error without publishing completion.
- **Cleanup** Clear the local injected failure, remove the fixture, and drop the fake host/runtime.
- **Implementation** Block until GAP-015 provides controllable host/runtime dependencies and a failing local store. Do not launch the background app maintenance worker.

### BE-S04-F002-T005 Repair according to the saved preference

- **Plan** P1 / integration / recovery-choice decision table / blocked
- **Basis** R05 and B05. `repair` forces a transition even when the requested target is already active.
- **Given** `V01` preference Direct with active TURN; `V02` preference TURN with active Direct; `V03` Auto with active TURN; and `V04` Auto with no active transport.
- **When** Call `repair_instance_connection` with local fake `AppContext`, remote agent provisioner, host, and tunnel.
- **Then** Requested target is Direct, TURN, TURN, and Direct respectively. Every row uses a fresh transition ID and forced transaction; only successful repair updates committed active transport. No Docker or unknown-backend repair enters the KVM manager.
- **Cleanup** Stop all fakes and remove temporary state.
- **Implementation** Block until GAP-008 and GAP-015 supply the managed command and service doubles. No real host is contacted.

## Open questions

- GAP-015 — provide a controllable local host-control/GotaTun/probe test harness for `ConnectionManager::switch_inner`.
- GAP-018 — decide whether every returned switch error must persist a terminal failed transition or whether nonterminal phases are acceptable for the observed branches.
