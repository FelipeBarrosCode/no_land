# RA-S02-F003 Admit probe sessions and prepare TURN allocations

## Evidence

- `network-agent/src/turn_manager.rs:373-513,566-593,595-615`: TURN generation/credential/MTU/URL/IP validation, state progression, bridge replacement overlap, probe-session token/expiry/rate/path admission, and stop.
- `network-agent/src/turn_bridge.rs:298-319`: existing UDP TURN URL parsing tests; bridge itself uses a live TURN protocol client.
- `network-agent/src/session.rs:60-151`: probe-session replacement, limits, rate buckets, expiry and allowed paths.
- `network-agent/src/probe/mod.rs:15-43`: packet type, declared path, actual receive path, session, expiry and token gates before acknowledgement.
- `network-contracts/src/probe.rs:121-283`: authenticated v1/v2/v3 wire encoding, payload-size constraints, observed length, and ACK generation.
- `src-tauri/src/services/connection_manager.rs:1493-1509,1523-1604`: short-lived in-memory probe installation and independent sampling; source generates random tokens and never persists them.
- Existing state-agent probe tests and contract packet tests are listed in [BASELINE](../../BASELINE.md).

## Behavior

- **Observed R01:** `prepare_turn` rejects stale/non-increasing generations, MTU outside 576–1500, invalid/expired/>48-hour credentials, non-UDP TURN URL, invalid peer IP, or empty IP list before bridge startup. Same operation ID returns the cached previous response.
- **Observed R02:** host status is set to Preparing and persisted before starting the bridge. Bridge failure sets Failed or Degraded depending on whether a previous bridge exists. New ready state is persisted before replacing the active bridge; the old bridge remains for a 30-second overlap before retirement.
- **Observed R03:** probe session token must decode to exactly 32 bytes; expiry must be future; rate must be 1–1000 packets/s; allowed-path list cannot be empty. Desktop currently requests 20 packets/s, two-minute expiry, and only the path being measured.
- **Observed R04:** registered probe ACKs require a valid HMAC, expected session, unexpired session, allowed declared path matching the receive path, and available rate budget. A route mismatch is silently dropped.
- **Observed R05:** v3 padded probes are 72–1500 bytes, bind size/direction/profile generation, and return a small authenticated 72-byte ACK that records observed packet length.
- **Open fixture:** real `TurnBridgeHandle::start` uses a TURN protocol client and public credential/provider path; no local TURN protocol fixture was found. Do not use a public relay in tests (GAP-017).

## Coverage

| ID | Model | Coverage | Cases |
| --- | --- | --- | --- |
| B01 | Equivalence / security | Session token, expiry, allowed route, path match, and rate limit | T001/T002 |
| B02 | Protocol / integrity | v1/v2/v3 lengths, HMAC, padding, generation, observed length | T001 |
| B03 | Bounds / negative decision | TURN generation, TTL, URL, peer IP, MTU | T003 |
| B04 | Replacement / lifecycle | New allocation commit, previous bridge overlap, stop and failure state | T004 / GAP-017 |

Not applicable without a TURN fixture: public Cloudflare credentials, relay throughput, NAT behavior, rented-machine topology, or real WAN MTU.

## Tests

### RA-S02-F003-T001 Reuse authenticated probe encoding and bounded padded ACK assertions

- **Plan** P1 / unit / wire-protocol integrity / reuse
- **Basis** R05 and B02. Existing contract tests cover v1 compatibility, v2 field preservation, malformed/reserved fields, and v3 padded request/compact ACK plus tamper rejection.
- **Given** The existing synthetic probe tokens, paths, session IDs and payload sizes.
- **When** Reuse `v1_remains_wire_compatible`, `v2_ack_preserves_path_sequence_session_and_timestamp`, `malformed_packets_and_reserved_fields_are_rejected`, and `v3_padded_probe_returns_small_authenticated_observed_length_ack`.
- **Then** Keep current wire lengths and authenticated metadata checks; do not duplicate their test bodies in another crate.
- **Cleanup** Stack-only test values.
- **Runner note** The existing assertions are in `network-contracts/src/probe.rs`; the standalone contracts lock requires uncached `syn 3.0.6` offline. The plan forbids duplicating the test bodies in another crate, so this reuse family remains UNRUN until the contracts test can execute under the existing dependency policy.

### RA-S02-F003-T002 Reject expired or wrong-route probe sessions

- **Plan** P1 / unit / security negative and temporal boundary / blocked
- **Basis** R03/R04 and B01. Existing probe test accepts a Direct session on Direct and denies it on TURN; expiry and path session lifecycle have no comparable assertion.
- **Given** A session with synthetic token, unique UUID, Direct-only allowed path and injected `now`; keep timestamps deterministic.
- **When** Cover `V01` current Direct session; `V02` same packet received on TURN; `V03` declared TURN packet received on Direct; `V04` expired session; `V05` wrong HMAC token; `V06` exact rate limit followed by one extra packet; and `V07` same ID replaced with a new token/path set.
- **Then** Only V01 and packets within V06's configured budget receive ACKs. Invalid, expired, wrong-path, or old-token requests are silently dropped; replacement authorizes only the new token and configured paths. ACKs never exceed request size for accepted versions.
- **Cleanup** Drop the local registry/socket and clear synthetic sessions.
- **Implementation** Block the expiry/rate-window boundary rows on GAP-016 until `Instant`/UTC can be injected into the pure registry path. Then extend `network-agent/src/probe/mod.rs`/`session.rs`; do not wait for real expiry. Proposed runner: `cargo test --locked --manifest-path network-agent/Cargo.toml installed_probe_sessions`.

### RA-S02-F003-T003 Reject invalid TURN allocation requests before bridge startup

- **Plan** P1 / unit / boundary-value and no-external-effect / blocked
- **Basis** R01 and B03. Validation occurs before `TurnBridgeHandle::start`, but no bridge-call recorder seam exists and valid bridge startup is external.
- **Given** A manager with an injected bridge-start recorder and no current allocation.
- **When** Use `V01` requested generation not greater than current; `V02` MTU 575; `V03` MTU 1501; `V04` expired credential; `V05` credential expiry beyond 48 hours plus 5 minutes; `V06` TCP/TLS-only URL; `V07` malformed peer IP; and `V08` empty peer list.
- **Then** Each row returns validation error before any bridge call, host state mutation, or credential persistence. Valid boundary rows use MTU 576/1500 and a future credential within the limit. Duplicate operation IDs are idempotent only for the exact cached operation result.
- **Cleanup** In-memory state only.
- **Implementation** Block until GAP-017 provides an injected bridge factory. Do not substitute a public Cloudflare endpoint or a real key.

### RA-S02-F003-T004 Replace and retire a live TURN bridge safely

- **Plan** P1 / integration / replacement lifecycle / blocked
- **Basis** R02/R03 and B04. Replacement overlap, stale allocation generations, failure fallback, and stop need a controllable bridge.
- **Given** A fake existing bridge generation 4 and a local fake replacement bridge generation 5.
- **When** Prepare generation 5, inject state-save failure, bridge startup failure, successful replacement, and explicit stop.
- **Then** Persist Ready before replacing the current bridge. Failed replacement retains the old bridge and reports Degraded; failed ready-state save stops the replacement and retains previous committed state; successful replacement keeps the old bridge for the 30-second overlap then retires it; stop clears active ephemeral endpoint/credential state and is idempotent.
- **Cleanup** Cancel/await local fake bridge tasks and remove temporary state.
- **Implementation** Block until GAP-017 provides bridge and clock seams. Do not test the 30-second overlap with wall-clock sleep.

## Open questions

- GAP-016 — deterministic test clock for session expiry/rate-window boundary as needed.
- GAP-017 — local bridge factory and TURN protocol fixture.
