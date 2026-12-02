# Docker pipeline and Feedback Program v2 — validation report

See [implementation and rollout](docker-full-pipeline-implementation.md) and [the KVM baseline inventory](docker-full-pipeline-baseline-inventory.md) for the two baselines, operation-by-operation changes and unresolved adapter work.

## Local results

| Area | Command and result |
| --- | --- |
| Desktop native | `cargo test --locked --offline --manifest-path src-tauri/Cargo.toml --workspace`: **356 passed** (339 desktop, 11 MCP unit/localhost, 6 network helper). Host Linux, Rust 1.97.1, staged GTK/WebKit and native Moonlight/GStreamer dependencies, `CARGO_PROFILE_TEST_DEBUG=0`, `TAURI_CONFIG='{"bundle":{"resources":[]}}'`. Native Moonlight was built/linked; skipping packager resource staging is not a release packaging test. |
| Shared contracts and network agent | `npm run test:unit`: **44 passed** (20 contracts, 24 network agent). Rust and API manifest/hash JSON files are byte-identical; both runtimes tested the canonical profile-hash fixture. |
| Frontend | `npm run build` and `npm run i18n:check` passed on Node 22.16.0; all nine locales checked. Vite noted mixed static/dynamic event imports and bundle size. |
| Frontend regression tests | `node --test scripts/feedback-ui.test.mjs scripts/feedback-build-env.test.mjs scripts/instance-controls.test.mjs scripts/state-preservation.test.mjs`: **62 passed**. Native ranking stays in recommended order; unqualified Docker controls cannot launch or run VM setup, while recovery/destroy stay available. |
| Environment preflight | `python3 -I -B -m unittest discover -s streaming-images/vast-docker -p 'test_*.py' -v`: **20 passed**. Mocked uinput registration, permissions, ABI, timeout, scope and redaction; no live uinput or BPF run. |
| Feedback API | `npm run typecheck`, `npm run build` passed. `npm test`: **436 passed, 1 skipped** (PostgreSQL integration requires a designated `TEST_DATABASE_URL`). `npm run cf:test`: **223 passed**, overlapping the full suite. Includes scoped queries, committed consent transitions, deletion-journal replay, and v1/v2 compatibility. |
| D1 migrations | `npm run cf:migrate:local` applied `0001_initial.sql`, `0002_deletion_journal.sql`, and `0003_runtime_registry.sql` to Wrangler's local database only. The PostgreSQL `004_runtime_registry.sql` migration was not applied to a live or test PostgreSQL server. |
| Source checks | `git diff --check` passed in both worktrees; changed contract, runtime admission, provider, offer rank, and state-store Rust modules passed `rustfmt --check`. |

During validation the first offline standalone Rust run lacked a locked cached dependency; the locked run with registry access succeeded, then the normal unit command passed. Intermediate desktop checks exposed a test import and an MCP call site using the old offer response shape; both were fixed before the linked workspace suite. The localization/static UI fixtures were updated to exercise backend-qualified keys and the native ranking. No unresolved local test failure is being counted as a pass.

## What the results establish

- KVM offer payload fixtures still select only VM-enabled offers. The KVM create template, launch mode, SSH provisioning, streaming, and storage service sequence were not changed to make Docker pass. The new user-visible entry requirement applies only to initiating paid creates.
- Runtime identity can be unknown rather than inferred from a host or offer ID. The same offer ID can have separate KVM and Docker keys without going through a JavaScript float. A missing or wrong detail record cannot substitute a different paid rental. Recovery uses a confirmed ID, or the exact durable label when no ID has been returned.
- The launcher handles the verified/missing/unknown distinction without destructive fallbacks. Local unit and host tests do not demonstrate restoration of a real application on Vast.
- Registry fixtures prove that the API derives and scopes evidence rather than trusting a submitted verdict. They are not provider attestation and cannot certify a current rental.

## Follow-up: dev Docker rental path

- Linux host workspace tests: **363 passed** (346 desktop, 11 MCP, 6 network helper). Loopback fixtures verify the exact Vast create request and non-VM payload, retained paid ID after detail failure, and recovery by exact label without changing the active KVM rental. Quote checks cover price changes, machine/offer substitution, and disk capacity.
- `npm run build`, `npm run i18n:check`, and the four desktop regression suites passed (**65 tests**). A UI fixture verifies that selection is free and explicit confirmation submits once.
- The isolated v2 feedback service reports `available: true` and `collectionPaused: false`. Its notices and data are for development only. No real allocation was made by validation; provider acceptance, SSH and the container pipeline still need the user's live test.

## Release evidence still missing

| Gate | Status |
| --- | --- |
| Pinned image, startup, and resolved provider template | **None.** The supplied generic Vast template is not a No Land release image or verified request configuration. No production image digest or effective profile hash exists. `noland-full-pipeline-v1` / `noland-probe-v1` with the mirrored fixture hashes is a wire test only. |
| Container service supervision and live observer isolation | **Not implemented.** Build a real service adapter and positive per-allocation observer confinement before attaching a probe to a shared kernel. Establish real PID/parent identity and nested-runtime attribution. |
| Actual full-pipeline checks | **Not run.** There was no allocated container on which to validate Xorg/EDID/NvFBC/NVENC, Moonlight, WireGuard and policy readback, input/audio, BPF attribution, nested Bubblewrap, storage round trip, or recovery. No capability denial was observed either. |
| Performance | **Not measured.** A valid comparison must match resolution, refresh, codec, bitrate, FEC and measurement definitions; separate capture/encode, decode/presentation and RTT/jitter, and record medians and tails. The earlier ~8 ms observation was a user report, not a measured acceptance criterion. |
| Feedback production rollout | **Not done.** Existing v1 production remains unchanged. Review and publish v2 documents, verify v2 on staging with the registry migration, then enable the API gate before releasing this desktop enrollment requirement. |

No Docker commands, real Vast create/destroy, production migration, Worker deployment, or image publication were performed during validation. Release builds do not expose Docker selection or paid creation. Dev builds can rent a test candidate after explicit confirmation; neither confirmed allocation nor SSH access qualifies it to stream.
