# BE-S04-F003 Evaluate independent paths and apply automatic selection

## Evidence

- `network-contracts/src/evaluation.rs:7-35,44-98`: `gaming-v1` policy defaults, scoreability, availability precedence, provisioning choice, runtime hysteresis and reason.
- `network-contracts/src/evaluation.rs:100-247`: freshness/sample confidence, latency/stability deadbands, confidence-weighted advantage, provisioning and runtime switch thresholds.
- `src-tauri/src/services/connection_manager.rs:332-416`: fetch host status, prepare/independently install direct and TURN probe sessions, sample both concurrently, select provisioning/runtime mode, persist measurements/decision.
- `src-tauri/src/services/connection_manager.rs:419-533`: feature gate, Auto-only check, no-selection/current-target resets, consecutive candidate wins, 90-second dwell, switch request, and EmergencyFailover to Direct.
- `src-tauri/src/services/connection_manager.rs:63-119`: 30-second maintenance cadence, active-TURN maintenance, and deferral of allocation replacement while a pinned active stream runs.
- `src-tauri/src/services/app_context.rs:145-147,193-213`: in-memory decision map, stream-active flag, and non-queueing WireGuard mutation guard.
- Existing evaluator tests are listed in [BASELINE](../../BASELINE.md); no inspected assertion exercises `evaluate_and_apply_automatic` or maintenance timing.

## Behavior

- **Observed R01:** automatic selection is disabled unless both `NOLAND_ENABLE_VERIFIED_TURN_SWITCHING=1` and `NOLAND_ENABLE_AUTOMATIC_TRANSPORT_SELECTION=1`. The maintenance task is spawned at app startup even when those gates are off; active TURN allocation maintenance remains a separate path.
- **Observed R02:** a probe path is scoreable with at least 45 received samples, sample age no more than 3,000 ms, and a median RTT. Target confidence uses 60 samples; latency deadband is max(3 ms, 5% of the lower median); stability deadband is 0.05.
- **Observed R03:** provisioning selects TURN only at weighted advantage ≥0.08; otherwise Direct. Runtime from Direct switches to TURN at ≥0.12; runtime from TURN switches to Direct at ≤−0.12; otherwise current transport wins. Unavailable paths have explicit selection precedence before scoreability.
- **Observed R04:** samples are independent authenticated v2 probe sessions, with 60 packets at 100 ms intervals plus one-second drain. An evaluation updates metrics/availability/last decision but does not immediately change active transport.
- **Observed R05:** a different selected candidate must win three consecutive evaluations and satisfy 90 seconds since the last observed transport change. Returning to the current transport clears the candidate/streak. The gate uses `std::time::Instant`; there is no injectable clock in the reviewed code.
- **Observed R06:** if evaluation fails while Auto is on TURN and Direct is marked Ready, code attempts direct recovery and writes `EmergencyFailover`.
- **Open seam:** pure scoring is testable; the 90-second/streak manager and physical switch path are not deterministic without clock and service seams (GAP-016, GAP-015).

## Coverage

| ID | Model | Coverage | Cases |
| --- | --- | --- | --- |
| B01 | Threshold/boundary | Provisioning and runtime thresholds; hysteresis around both sides | T001 |
| B02 | Freshness/equivalence | Minimum samples, stale data, unavailable path, v1 sample-count compatibility | T001 |
| B03 | Temporal/concurrency | Three wins, candidate reset, 90-second dwell and manual preference override | T002 / GAP-016 |
| B04 | Fault recovery | Auto TURN evaluation failure with Direct Ready | T003 / GAP-015 |

Not applicable to pure evaluator tests: live probe sockets, real network quality, public IP discovery, TURN services, media performance, or provider latency.

## Tests

### BE-S04-F003-T001 Preserve the evaluator thresholds, freshness and hysteresis boundaries

- **Plan** P1 / unit / threshold, freshness and decision table / extend
- **Basis** R02/R03 and B01/B02. Existing tests prove one stability win, Direct on equivalent provisioning paths, one small runtime advantage, and one insufficient-sample provisioning case.
- **Given** Use 60 received samples, age 0, median RTT present, and zero jitter/loss/spikes unless a row varies it. Create exact latency-only advantages so stability weight is zero.
- **When** Evaluate rows: `V01` Direct 100 ms / TURN 88 ms during runtime from Direct; `V02` Direct 100 / TURN 88.1 from Direct; `V03` Direct 88 / TURN 100 from TURN; `V04` Direct 88.1 / TURN 100 from TURN; `V05` same metrics but received count 44; `V06` sample age 3,001 ms; `V07` direct unavailable/relay available; `V08` both unavailable; `V09` runtime from Direct with Direct 100 ms and a legacy TURN sample using `sample_count=60`, `received_count=0`, age 0, and median RTT 80 ms.
- **Then** V01 meets the +0.12 TURN threshold; V02 stays Direct; V03 meets the −0.12 Direct threshold; V04 stays TURN. V05/V06 are unscoreable and preserve the runtime current path. V07 selects relay by availability and V08 selects none. V09 uses the backward-compatible sample-count fallback, remains scoreable, and selects TURN. The existing provisioning case continues to establish Direct on equivalent paths and the existing low-sample case remains reused. Assert reason codes as well as selected transport.
- **Cleanup** Pure value-only test; no fixture cleanup.
- **Execution** Passed in `network-agent/tests/evaluation_contract.rs` against the public `noland-network-contracts` evaluator API. Exact ±0.12 boundaries, adjacent hysteresis rows, low/stale samples, unavailable paths and v1 fallback all assert both selection and reason. The standalone `network-contracts` lock needs uncached `syn 3.0.6` in the offline cache, so the public-API integration test runs under the cached network-agent lock instead; no dependency or lockfile change. `CARGO_NET_OFFLINE=true cargo test --locked --offline --manifest-path network-agent/Cargo.toml --test evaluation_contract preserves_runtime_threshold_freshness_availability_and_legacy_sample_boundaries`.

### BE-S04-F003-T002 Switch only after a stable candidate and the required dwell

- **Plan** P1 / unit / temporal state transition / blocked
- **Basis** R05 and B03. The decision map uses `std::time::Instant`; no clock seam or test-util setup was verified (GAP-016).
- **Given** Auto preference and an active Direct path with controlled evaluator results and a fake monotonic clock.
- **When** Supply candidate TURN wins `V01` once, `V02` twice, and `V03` three times before 90 seconds; then `V04` the same candidate after 90 seconds; `V05` one Direct result between TURN wins; `V06` a manual preference change before the next evaluation.
- **Then** No switch occurs before both three consecutive wins and dwell. V04 switches once. V05 resets the candidate/streak. V06 exits automatic selection without another automatic mutation. When the observed active transport changes independently, the dwell origin and candidate are reset.
- **Cleanup** Discard the isolated decision map and fake clock.
- **Implementation** Keep blocked until GAP-016 supplies an injectable clock or pure decision reducer. Do not add 90 seconds of wall-clock sleep or toggle global environment variables concurrently.

### BE-S04-F003-T003 Recover from failed TURN evaluation to a known-ready Direct route

- **Plan** P0 / integration / emergency failure recovery / blocked
- **Basis** R06 and B04. The method requires `evaluate_runtime` and a real `switch` orchestration path.
- **Given** Auto preference, active TURN, Direct availability Ready, and a local fake evaluator failure plus a controllable Direct switch.
- **When** Call `evaluate_and_apply_automatic`.
- **Then** Exactly one Direct recovery is requested; on success `fallbackReason=EmergencyFailover` and active transport is Direct. If Direct switch fails, do not claim recovery or publish `EmergencyFailover` as a completed fallback.
- **Cleanup** Drop local service doubles and clear the decision map.
- **Implementation** Block until GAP-015 exposes the evaluator and switch dependencies. Do not use external UDP, public-IP discovery, Cloudflare, or a rented host.

## Open questions

- GAP-015 — deterministic local host-control/tunnel/probe harness.
- GAP-016 — deterministic clock/reducer seam for automatic-selection streak and dwell.
