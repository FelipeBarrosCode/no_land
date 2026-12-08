# Native feedback handoff

## Scope and wiring

Desktop native implementation lives in `src-tauri/src/services/feedback/`, with Tauri commands in `src-tauri/src/commands/feedback.rs` and persisted program state in `src-tauri/src/models/feedback.rs`. All eleven `feedback_*` commands from `IMPLEMENTATION_COORDINATION.md` are registered in `main.rs`. Arguments use Tauri's camelCase convention; results are JSON objects. Credentials remain native.

`AppContext` owns the service. Startup starts its workers; focus triggers recovery, and stream teardown checkpoints observations. New rental tracking, verified pairing, runtime observations, provider deletion, and authoritative owned-instance reconciliation feed the journal. Provider creation has a separate durable pending intent/recovery guard in `services/provider_creation.rs`; feedback failure must not authorize a second ambiguous paid creation.

## New-rental enrollment boundary

At the native side-effect boundary for **creating a new provider rental**, use `context.feedback.require_rental_enrollment(context).await?` with `context: &AppContext`. Check before opening a new paid creation attempt or sending its provider create request. Do not put this check on adoption/reconciliation of an existing or ambiguous instance, onboarding, pairing, streaming, backup/restore, management, or destruction. The parent rental implementation owns these call sites.

The gate needs matching, readable in-memory and durable local state for an enabled enrollment with both policies `"2"`, an acknowledged explicit acceptance (`v2ParticipationAccepted`), and the bearer and deletion credentials readable from the OS store **without** relying on the cache. A withdrawal/deletion request, an unacknowledged acceptance, missing or malformed state, v1 terms, or unavailable credentials cannot pass. An optional-context-only change does not revoke accepted terms. The gate makes no network request, does not wait for any feedback HTTP operation, and does not depend on a configured endpoint, service availability, collection policy pauses, or journal health. Those still affect collection and delivery.

## API contract and release ordering

| Request | Desktop behavior |
| --- | --- |
| `GET /v2/program` | Public program preview when the user opens the dialog, and a fresh check before initiating acceptance. Expects `schemaVersion: 2`, `privacyVersion: "2"`, `termsVersion: "2"`, and the existing ProgramDocument fields including the updated disclosure. Starting an acceptance requires `available: true`, `collectionPaused: false`, published contact and HTTPS policy/deletion URLs. Never falls back to v1 for new acceptance. |
| `POST /v2/enrollments` | First enrollment only. Sends `installationId`, `requestId`, `recoveryProof`, both versions `"2"`, `participationAccepted: true`, `optionalContextEnabled`, and `optionalProfile` (`{}` unless the user opts in and supplies values). Expects `userId`, `credential`, `deletionCode`, `consentEpoch`, both acknowledged versions, and `consentedAt`. Saves protected credentials before committing the local acceptance. |
| `PUT /v2/me/consent` | Upgrade or explicit rejoin, with the existing participant bearer. Sends `requestId`, `expectedEpoch`, `enabled: true`, `optionalContextEnabled`, both versions `"2"`, and `participationAccepted: true`. Requires an advancing `consentEpoch`, echoed `enabled` and `optionalContextEnabled`, both versions `"2"`, and a valid `consentedAt`. No profile fields, new identity, or credential rotation. |
| `PUT /v1/me/consent` | Withdrawal, optional-context controls, and pending legacy controls. The original `requestId`, `expectedEpoch`, `enabled`, and `optionalContextEnabled` payload and existing response suffice; this path never writes new accepted policy versions. |

Background collection refresh uses `/v1/program` for an active v1 acceptance and `/v2/program` for an active v2 acceptance. A v2 preview does not change the collection pause for an enrolled v1 participant. Existing v1 proof-bound enrollment retries stay on `POST /v1/enrollments`; v2 retries stay on v2. The original request ID and body are replayed (`Idempotency-Key` and `X-Request-Id` use the request ID). If a withdrawal supersedes an ambiguous v2 acceptance, local sharing/rental eligibility stops immediately; acknowledge the original operation to recover its epoch before the queued v1 withdrawal. The service needs to replay a committed acceptance with the original timestamps and versions even if new enrollment is later paused. Deletion, deletion-code recovery, and receipt polling remain on v1.

A service that only exposes v1 cannot complete new desktop acceptance: publish the v2 API and notices before releasing an enforced client.

## Runtime-scoped session snapshots

For a new provider creation intent, call `context.feedback.begin_rental_with_backend(context, offer, execution_backend).await` from `ProviderCreationService::prepare`, using the same authoritative `ExecutionBackend` the provider request will use (e.g. `offer.execution_backend` when available). The existing two-argument compatibility seam skips journaling rather than guessing a backend. Neither telemetry failure nor an unavailable registry blocks provider maintenance or local qualification. Creation confirmation/recovery uses the existing pending session ID and does not create or convert any journal.

- New, confirmed v2 rentals use `PUT /v2/sessions/{sessionId}` with the v1 cumulative fields plus `schemaVersion: 2` and `executionBackend: "kvm" | "docker"`. The immutable `runtimeV2` journal scope pins backend and acceptance timestamp before creation. Clocks that predate acceptance cannot start an eligible v2 journal. An early confirmed destruction can be uploaded without pairing, stream frames, or any capability report. v2 acknowledgements must match schema, session, backend, revision and a valid setup outcome.
- A legacy record has no `runtimeV2` field and retains its original bytes and schema when merely read and saved. It always uses `PUT /v1/sessions/{sessionId}` with the original snapshot shape and no backend (historical backend remains unknown). Scope changes or active upgrades can advance the delivery revision and epoch without changing the session version or original enrollment epoch. Rejoining does not revive old rentals. An absent/unavailable v2 route never causes a v1 retry.
- Reviews (including tombstones), moderation, withdrawal, deletion and receipts keep their v1 routes. Reviews still require first-frame evidence and confirmed destruction; a v2 session's parent snapshot is sent first. Ordinary machine summaries still use v1 when the caller omits a backend. Supplying `executionBackend` to `feedback_machine_summaries` requests exact v2 backend summaries without fallback. The native `machine_runtime_compatibility` helper sends the full scope to `/v2/machines/compatibility`, including explicit `environmentFingerprint: null` when unresolved. These advisory reads require enabled participation, not v2 write eligibility. They do not admit or reject a host.

## Future real probe reporting

No probe producer is wired to this path. A native caller can obtain `capability_reporting_consent(context, provider_instance_id)` **before** a real probe, then pass the returned permit, independently verified `CurrentAllocation` (actual rental, backend, effective profile, pinned image/null, environment), and typed `QualificationReceipt` to `stage_capability_report`. Missing permission or local journal space only prevents reporting. The staging call never performs HTTP; it checks fresh local v2 authority, the original consent epoch and provider ownership, observation time within the rental, and the full shared receipt contract before saving.

The outbox retains at most eight probe runs per v2 session and 64 total, with eight KiB per wire body, within the existing 100-session/5 MiB/30-day spool bounds. Uploads use `PUT /v2/sessions/{sessionId}/capabilities/{probeRunId}` with `{reportedRevision: 1, consentEpoch, profile, receipt}` only after the latest parent snapshot is acknowledged. Retries reuse exactly that body. Consent epoch or provider authority rotation retires queued reports instead of rebasing them; expired, malformed, out-of-interval, or unverified reports are never sent. The worker limits probe PUTs to 16 per pass and validates the complete acknowledgement before marking a run delivered. This client does not edit probe runs, synthesize reports, or expose a reporting command to the webview.

## Consent, persistence, and delivery

- Defaults are off. Valid consent, readable protected credentials, a supported desktop platform, configured endpoint, and healthy journal are required for normal collection/delivery.
- `NOLAND_FEEDBACK_API_URL` is compile-time configuration; missing/invalid configuration leaves enrollment unavailable. No production endpoint or operator identity is invented. Explicit notices retrieval is separate from local-only status.
- Secrets use the existing native secure store; `state.json` holds references. Enrollment recovery proof/request identity is saved before networking. Disable/delete immediately revoke local capture; pending server controls and deletion receipt polling are durable. A server control operation can still require networking while collection is disabled.
- The atomic spool is `feedback/outbox-v1.json` beside `state.json`, bounded to 100 sessions / 5 MiB, with 30-day pruning and 64 KiB session payload bounds. Unix permissions are restricted. This spool contains feedback data, including review drafts; it is not a claim of encrypted-at-rest storage.
- Session and review revisions are independent. Delivery checks accepted revisions, uses scoped bearer authentication, bounded HTTP requests, no redirects, and retry/backoff handling including Retry-After. Remote rejection/storage failure can leave feedback pending or paused; it must not be treated as successful publication.

## Review clear / failed-destroy safety

`feedback_stage_review(providerInstanceId, null, null)` replaces the old draft with a persisted tombstone at the previous **review** revision plus one (or revision 1). Blank comments normalize to null. It does not retain the old score/comment and does not increment the session revision merely to edit a review.

Thus: stage review → provider destruction fails → Skip stages null/null successfully → later confirmed destruction cannot publish the old draft. Delivery requires confirmed destruction and first-frame eligibility; a tombstone uses DELETE with `X-Review-Revision`, not a PUT containing the old review. External disappearance clears the draft and cannot publish a review.

Important limit: this guarantee requires successful staging persistence. If the clear command fails, it returns an error; the old durable draft may remain. The frontend must report that nonblockingly and must not claim that the clear succeeded. Neither staging nor feedback HTTP invokes provider destruction.

## Measurement capabilities and limits

- Platform support is declared for macOS, Windows, and Linux; this is not device certification. Reviews require a tracked enrolled rental with genuine machine identity and first received-video-frame evidence. Existing/imported rentals are not retroactively enrolled.
- Runtime frame evidence uses the existing C receive counter with a per-start baseline and session-generation/host binding. It measures received decode units, **not** guaranteed displayed frames. The new permission and counters are Rust-side fields; the native C request/stats ABI is not extended by these edits.
- `network-agent` adds processed batch IDs and received-RTT evidence. `network-contracts/src/feedback.rs` validates fresh, watermarked, frame-active observations after a full 60-second warmup, with metric/version, coverage, and route separation. Legacy agents or insufficient/stale evidence yield N/A, not inferred jitter. No raw probe samples are contributed.
- Provider machine/rental IDs use validated decimal strings in feedback JSON, not host/offer aliases or floating-point conversions. Observation gaps/external removal do not invent successful setup or failure evidence.

## Validation

Host check from the desktop workspace root (Rust 1.97.1, no feedback URL, native bundling skipped):

```sh
env -u NOLAND_FEEDBACK_API_URL \
  PATH=/usr/lib/rust-1.97/bin:/usr/local/bin:/usr/bin:/bin \
  NOLAND_SKIP_NATIVE_BUILD=1 \
  TAURI_CONFIG='{"build":{"frontendDist":"../public"},"bundle":{"externalBin":[],"resources":[]}}' \
  cargo check --offline --locked --manifest-path src-tauri/Cargo.toml --tests
```

Eleven isolated Rust tests ran offline against the actual journal, capability, HTTP, feedback model, and atomic-file modules (with a minimal offer fixture, no OS credential access). The full desktop crate and its tests typechecked; the full native test binary was not linked or run. No live API requests, paid provider actions, or Docker execution.
