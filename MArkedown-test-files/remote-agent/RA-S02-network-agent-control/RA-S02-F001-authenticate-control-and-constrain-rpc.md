# RA-S02-F001 Authenticate privileged control and constrain RPC

## Evidence

- `network-contracts/src/control.rs:14-109,112-162`: protocol subprotocol, length-prefixed HMAC inputs, hello/acknowledgement envelopes, and RPC identity fields.
- `network-agent/src/transport/websocket.rs:132-174`: privileged subprotocol is negotiated only when a control secret exists; first control frame must be `AuthHello`.
- `network-agent/src/remote_control.rs:23-26,45-205,208-247,323-352`: clock skew, nonce replay window, auth, request-size/type checks, session/sequence/protocol checks, host revision gate, response correlation, mutating method classification.
- `src-tauri/src/services/network_control.rs:30-31,87-165,241-279,339-364`: desktop-side 10-second control timeout, HMAC hello, response MAC and request/session/sequence checks, per-call revision update.
- `network-agent/src/control.rs:18-20,45-113,134-214`: root-only Unix socket mode 0600, newline framing, 64 KiB request cap, method dispatch and error response.
- Existing MAC round-trip and direct `authenticate` assertions are in [BASELINE](../../BASELINE.md); no full desktop-client ↔ agent WebSocket request test was found.

## Behavior

- **Observed R01:** privileged control negotiates `noland-network-control/1` only when the agent loaded a control secret; the first frame is authenticated against protocol version, instance ID, 32-byte nonce, RFC3339 timestamp, and HMAC. Clock skew is limited to 60 seconds; accepted nonce values are retained for 120 seconds with a maximum of 1,024 entries.
- **Observed R02:** the host response MAC binds client nonce, protocol, session ID, server nonce, and next sequence. Client rejects unsupported protocol, zero sequence, bad MAC, and mismatched response identity.
- **Observed R03:** each RPC binds protocol, control session, request ID, exact next sequence, and optional expected host revision. Mutating calls with stale revisions return retryable `stale_revision` before dispatch. Wrong sequence/session/protocol ends the WebSocket request loop.
- **Observed R04:** only the declared state-changing methods require revision matching; status/capabilities/link reads do not. Desktop accepts the matched response then increments its next sequence and refreshes host revision.
- **Observed R05:** control calls and individual desktop WebSocket reads/writes have 10-second timeouts. SSH fallback uses a newline-delimited 64 KiB JSON exchange and rejects non-root SSH with a nonempty password.
- **Observed R06:** local Unix control uses 0600 socket permissions, rejects oversized/unframed/malformed JSON, and returns structured errors. It does not share the privileged WebSocket's HMAC envelope; its local-socket security boundary is filesystem permissions.
- **Coverage limit:** current tests prove HMAC field binding and some auth predicates, not full handshake, replay/sequence/revision behavior across both implementations or request-to-response serialization.

## Coverage

| ID | Model | Coverage | Cases |
| --- | --- | --- | --- |
| B01 | Security / integrity | HMAC field binding, valid client/host exchange | T001 |
| B02 | Negative decision table | Wrong version, instance, nonce, timestamp, MAC, and replay | T002 |
| B03 | Protocol / ordering | Request size/type, session, sequence, revision, matched response and sequence advance | T003 |
| B04 | Access control / framing | Secret absent, wrong subprotocol, Unix socket framing and size | T004 |

Not applicable to these protocol tests: internet reachability, real credentials, provider APIs, remote shell, TURN interoperability, or stream performance.

## Tests

### RA-S02-F001-T001 Reuse control MAC field-binding assertions

- **Plan** P1 / unit / cryptographic contract / reuse
- **Basis** R01/R02 and B01. Existing `control_auth_macs_round_trip_and_bind_every_field` verifies hello and acknowledgement MACs and changes a bound field.
- **Given** The existing synthetic 32-byte test secret, nonce, UUID, and protocol values.
- **When** Execute the existing MAC round-trip and changed-instance/changed-sequence cases.
- **Then** Valid MACs verify; changing a field covered by the MAC fails verification. Reuse the assertion rather than creating a duplicate helper test.
- **Cleanup** Existing test uses only stack data.
- **Runner note** The exact reusable assertion is in `network-contracts/src/control.rs`, but its standalone lock requires uncached `syn 3.0.6` in the offline environment. Do not copy the test body into another crate; keep this family UNRUN until the existing contracts test can run without dependency/lockfile changes.

### RA-S02-F001-T002 Reject invalid privileged-control authentication inputs

- **Plan** P1 / unit / equivalence partition and security negative / extend
- **Basis** R01 and B02. Extended `authentication_binds_instance_time_mac_and_rejects_nonce_replay` checks unsupported protocol, wrong instance, short nonce, stale timestamp, invalid MAC, and replay in isolated control instances.
- **Given** A `RemoteControl` with a synthetic secret and fresh manager/session state. Start each variation with a fresh control instance except the replay pair.
- **When** Submit `V01` unsupported protocol, `V02` wrong instance, `V03` nonce not exactly 32 decoded bytes, `V04` timestamp beyond 60-second skew, `V05` invalid HMAC, and `V06` exact accepted nonce replay.
- **Then** Only a correctly signed, current, correct-instance hello with a unique nonce authenticates. Every invalid row fails before any RPC dispatch; error output must not contain the synthetic secret.
- **Cleanup** Drop the manager and remove the unique temporary host-state directory.
- **Execution** Passed through direct `authenticate` calls; all six invalid rows reject before RPC dispatch and the formatted error does not expose the synthetic key. `CARGO_NET_OFFLINE=true cargo test --locked --offline --manifest-path network-agent/Cargo.toml remote_control::tests` (module 2/2).

### RA-S02-F001-T003 Enforce RPC identity, ordering, and revision through a local WebSocket

- **Plan** P1 / integration / protocol state machine / new
- **Basis** R03/R04 and B03. Existing tests only assert mutating method classification; no end-to-end request/response frame assertion was found.
- **Given** A loopback-only WebSocket pair with a synthetic control secret and local agent manager. Seed host revision deterministically; send an authenticated hello and then synthetic JSON RPC frames.
- **When** Exercise `V01` matching session/request/sequence and current host revision; `V02` wrong session; `V03` stale sequence; `V04` unsupported protocol; `V05` stale expected host revision on `install_probe_session`; `V06` matching request/response followed by the incremented next sequence; and `V07` a frame larger than 64 KiB.
- **Then** V01/V06 receive the exact correlated response and update sequence/revision. V02–V04/V07 reject and close as implemented. V05 returns `stale_revision` before dispatch and leaves probe-session state unchanged. Nonmutating status reads do not require an expected revision.
- **Cleanup** Close both loopback sockets, abort only the test task if the client closes, and remove temporary state.
- **Execution** Passed in `network-agent/src/transport/websocket.rs` with an actual loopback handshake and synthetic AuthHello/AuthOk. Request/session/sequence correlation, unsupported version, stale revision and no probe-session dispatch, sequence advancement, and >64 KiB rejection pass; status reads work without expected revision. `CARGO_NET_OFFLINE=true cargo test --locked --offline --manifest-path network-agent/Cargo.toml transport::websocket::tests` (module 3/3). Only the test WebSocket task is aborted for teardown; no public listener or host interface.

### RA-S02-F001-T004 Enforce the local control socket's framing and privileged-surface gate

- **Plan** P2 / unit / access-control and input-boundary / extend
- **Basis** R06 and B04. Existing `control::tests` rejects oversized, malformed, and missing-newline requests and accepts one newline-delimited status request.
- **Given** A local request envelope and a temporary Unix socket.
- **When** Reuse existing parser rows; add a loopback-only `run` fixture verifying mode 0600 and unsupported-method error mapping. Separately exercise the WebSocket handshake without the control subprotocol and with it while no control secret is configured.
- **Then** Malformed, oversized, and unframed local requests fail; a valid line preserves request ID. The local socket is private on Unix, and the privileged protocol is not negotiated when its secret is absent. Do not interpret telemetry WebSocket authentication as privileged-control authentication.
- **Cleanup** Close the socket and remove its temporary parent directory.
- **Execution** Passed the existing malformed/oversized/unframed parser rows plus a Unix loopback server with mode 0600 and exact request-ID/error mapping. Both ordinary no-subprotocol and offered-but-unconfigured control WebSocket handshakes decline privileged negotiation; ordinary telemetry auth remains usable. `CARGO_NET_OFFLINE=true cargo test --locked --offline --manifest-path network-agent/Cargo.toml control::tests` (5/5, including auth unit tests) and `... transport::websocket::tests` (3/3).

## Open questions

- GAP-015 — desktop/host switch integration seam remains necessary for a complete cross-component transaction.
