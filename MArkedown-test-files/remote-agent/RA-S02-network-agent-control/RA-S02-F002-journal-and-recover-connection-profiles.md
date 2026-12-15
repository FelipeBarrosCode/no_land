# RA-S02-F002 Journal and recover host connection profiles

## Evidence

- `network-agent/src/turn_manager.rs:92-173`: host startup restores committed profile MTU or rolls back an interrupted pending profile to its journaled previous MTU before exposing ready state.
- `network-agent/src/turn_manager.rs:184-271`: profile, identity, lease, revision, and allocation checks; persist pending transaction before host MTU mutation and read-back.
- `network-agent/src/turn_manager.rs:274-371`: idempotent commit, observed-MTU guard, atomic committed-state persistence, matching abort, and expired-lease rollback.
- `network-agent/src/link_profile.rs`: `LinkController` abstraction permits `MemoryLinkController` in the current manager tests.
- `network-contracts/src/state.rs:213-292`: profile constraints: schema, instance, revision, endpoint, MTU, TURN generation, and finite packet confidence.
- `docs/networking/connection/transitions.md`: host/desktop revisions and operation/transition identity rules.
- Existing `profile_transaction_applies_aborts_commits_and_replays_idempotently` covers prepare/abort/commit/idempotent commit/reapply committed MTU after manager restart; see [BASELINE](../../BASELINE.md).

## Behavior

- **Observed R01:** host persists `pending_profile`, operation ID, previous MTU and lease before applying the new MTU. It reads back MTU and persists observed link state before returning success.
- **Observed R02:** a prepare requires a valid future lease no more than 10 minutes away, matching instance ID, expected committed revision, exactly-next profile revision, and, for TURN, the currently committed allocation generation/endpoint. Repeating an identical pending operation/profile returns the pending response; another pending operation is rejected.
- **Observed R03:** commit is idempotent only for the exact committed operation/transition/revision. It verifies the physical MTU still matches, builds committed state, persists it atomically, and only then publishes it in memory.
- **Observed R04:** abort requires matching transaction identity and restores the old MTU; repeated abort with no pending profile returns current link state. Expired/malformed lease reconciliation also restores the previous MTU and clears pending identity.
- **Observed R05:** startup on a pending profile restores its journaled previous MTU before dropping pending state; startup on a committed profile reapplies committed MTU. Host process restart creates a new session ID and clears in-memory TURN allocation/credentials while preserving allocation generation and committed profile.
- **Coverage limit:** current tests do not restart from a saved pending profile, inject disk failure around prepare/commit, exercise lease expiration without wall-clock delay, or verify exact mismatch rejection across every transaction field.

## Coverage

| ID | Model | Coverage | Cases |
| --- | --- | --- | --- |
| B01 | Transaction / idempotency | Prepare, abort, commit, replay of exact commit | T001 |
| B02 | Restart / rollback | Re-open with pending journal restores previous MTU | T002 |
| B03 | Boundary / negative decision | Lease, profile revision, identity, endpoint/MTU and TURN generation | T003 |
| B04 | Persistence failure | Journal-before-mutation and commit-before-publish | T004 |
| B05 | Host restart / secret lifetime | Generation preserved; TURN allocation and credentials are not | T005 |

Not applicable to these host profile tests: desktop UI, physical public network, player media, and Cloudflare provider requests.

## Tests

### RA-S02-F002-T001 Reuse the host profile prepare/abort/commit transaction

- **Plan** P1 / unit / state transition and idempotency / reuse
- **Basis** R01/R03/R04 and B01. Existing test uses a temporary host state and in-memory link controller.
- **Given** The existing synthetic instance 42 profile and memory MTU 1420.
- **When** Run the existing prepare → abort rollback → prepare → commit → duplicate exact commit → restart and reapply committed MTU sequence.
- **Then** Host MTU changes only as asserted; abort restores 1420; commit publishes revision 1 and MTU 1280; duplicate commit is idempotent; re-open reapplies 1280 and committed revision.
- **Cleanup** Reuse the existing unique root and memory link fixture cleanup.
- **Execution** Reused `profile_transaction_applies_aborts_commits_and_replays_idempotently`; prepare/abort/commit/replay and committed-profile restart all pass with an in-memory link controller. `CARGO_NET_OFFLINE=true cargo test --locked --offline --manifest-path network-agent/Cargo.toml turn_manager::tests` (module 6/6, including T002 and T005).

### RA-S02-F002-T002 Roll back an interrupted pending profile on host restart

- **Plan** P1 / unit / restart and compensation / new
- **Basis** R01/R05 and B02. Startup code explicitly restores `pending.previous_mtu`, but no inspected test seeds a pending profile.
- **Given** A unique temporary state file containing a valid committed Direct profile plus a pending next revision whose `previous_mtu` is 1420; seed `MemoryLinkController` at the requested pending MTU 1200.
- **When** Construct a fresh `TurnManager` with the same state file and memory link controller.
- **Then** Constructor restores MTU 1420 before it returns; loaded state retains the prior committed profile/revision, clears `pending_profile` and `pending_transition_id`, and atomically persists the recovered host state. No live interface is touched.
- **Cleanup** Remove the unique state directory and drop the manager/controller.
- **Execution** Passed in `interrupted_connection_profile_restart_restores_previous_mtu_and_clears_pending_state`: a pending revision-2 profile records previous MTU 1420, starts with synthetic MTU 1200, and a fresh manager restores 1420 before returning, retains committed revision 1, clears pending IDs and persists recovered state. No real host interface is touched. `CARGO_NET_OFFLINE=true cargo test --locked --offline --manifest-path network-agent/Cargo.toml interrupted_connection_profile_restart_restores_previous_mtu_and_clears_pending_state`.

### RA-S02-F002-T003 Reject stale, mismatched, and invalid profile transactions without mutating MTU

- **Plan** P1 / unit / negative decision and boundary-value / new
- **Basis** R02/R04 and B03. `connection_profile_rejections_preserve_mtu_and_atomic_journal` adds V01–V08; `connection_profile_accepts_direct_mtu_bounds` asserts the valid 576/1500 limits.
- **Given** A fresh manager with committed profile revision 1, memory MTU 1280, and no pending transaction for each isolated row. For `V08`, seed a pending operation A and snapshot its exact journal before submitting operation B.
- **When** Submit rows for `V01` stale expected revision; `V02` profile revision not exactly next; `V03` wrong instance; `V04` unsupported schema; `V05` empty/bracketed/zero-port endpoint; `V06` MTU 575 and 1501; `V07` TURN profile with missing allocation generation; and `V08` matching revision but a different in-flight operation.
- **Then** Each invalid request errors before host MTU changes or pending state is published; V08 preserves operation A's pending journal unchanged. A profile with MTU bounds 576 and 1500 and valid Direct target is accepted if other guards pass. For TURN, also require exact current generation and endpoint. Assert the atomic host-state file remains valid after every rejection.
- **Cleanup** Remove the temporary state root and drop the manager.
- **Execution** Passed with isolated managers, `MemoryLinkController`, and temporary JSON. Each invalid row preserves fake MTU and manager/disk state; V08 retains operation A exactly when B conflicts. Valid MTU endpoints 576 and 1500 apply and abort to 1280. `CARGO_NET_OFFLINE=true cargo test --locked --offline --manifest-path network-agent/Cargo.toml turn_manager::tests` (module 5/5).

### RA-S02-F002-T004 Preserve journal state when host persistence fails

- **Plan** P1 / unit / failure injection and publication atomicity / blocked
- **Basis** R01/R03 and B04. `persist_state` uses temp-write, file sync, rename, and parent sync, but no injectable filesystem/store was found.
- **Given** A host manager with a controllable persistence failure at pending-journal write, post-MTU read-back write, and committed-state write.
- **When** Prepare/commit reaches each injected write boundary.
- **Then** Pending journal must be durable before MTU mutation. Failed prepare persistence must not change MTU. Failed committed-state persistence must leave the old in-memory committed profile and the journaled pending transaction as source of truth; a matching abort or startup recovery restores the previous MTU.
- **Cleanup** Remove temporary journal/temp files and drop the fake controller.
- **Implementation** Block until a persistence seam is designed. Do not use broad filesystem permission changes or corrupt shared system paths.

### RA-S02-F002-T005 Preserve generation but clear ephemeral TURN state after host restart

- **Plan** P1 / unit / restart and credential lifetime / reuse
- **Basis** R05 and B05. Existing `restores_generation_but_not_credentials_or_allocation` seeds an expired relay allocation.
- **Given** The existing synthetic prior host state with allocation generation 7 and temporary endpoint/expiry values.
- **When** Re-open the manager from the same temporary state file.
- **Then** Generation 7 remains monotonic; status is `AwaitingCredentials`; endpoint, credential expiry, and bridge stats are absent. No TURN username/password is serialized to host state.
- **Cleanup** Reuse the test's unique temporary path.
- **Execution** Reused `restores_generation_but_not_credentials_or_allocation` in the passing `turn_manager::tests` module (6/6); generation persists while endpoint, credentials and bridge stats do not.

## Open questions

- GAP-017 — provide deterministic local TURN service/bridge coverage without contacting a public relay.
