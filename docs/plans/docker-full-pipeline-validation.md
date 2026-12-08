# Docker pipeline and Feedback Program v2 — validation report

See [implementation and rollout](docker-full-pipeline-implementation.md) and [the KVM baseline inventory](docker-full-pipeline-baseline-inventory.md) for the two baselines, operation-by-operation changes and unresolved adapter work.

## Follow-up: persistent Docker service and shared Moonlight wiring

The Docker Provision command now continues past artifact installation through managed
X11/XFCE/audio configuration, persistent Sunshine startup, authenticated QUIC relay
startup, and the existing embedded Moonlight pairing and authenticated app-list core.
It reuses `SunshineService::render_config` for the KVM encoder/quality settings and the
shared Moonlight manager rather than creating a separate identity/state repository.
KVM orchestration is unchanged: VM driver replacement/reboot, udev and kernel
WireGuard are not called inside a container.

The container adapter creates a separate `noland-stream` desktop with cookie-authenticated
X11 and its own Supervisor. It does not restart the template's existing desktop.
The app holds a session-scoped relay; private certificates/PINs travel through pinned
SSH stdin, and Sunshine management remains remote-loopback-only. Provision errors
retain the installed service state for diagnosis rather than deleting it.

Validation for this change (host only, no Docker execution or remote provisioning):
- Focused Rust `cargo test ... docker_`: **34 passed**, including relay credentials,
  lifecycle, pairing-state preservation and Vast mapping tests.
- Python container-adapter fixtures: **55 passed**.
- TypeScript checking and UI/control regressions: **19 passed**.
- Native validation uses the existing staged host toolchain and
  `TAURI_CONFIG='{"bundle":{"resources":[]}}'`; it does not validate release packaging.

Still not established: live video/audio/input, stream reconnect, automatic service
startup after container restart, Windows relay artifact/private-file handling, or
container-confined storage/lifecycle/microphone adapters. The relay currently pins
UDP source sockets for its session, so a new stream with different client UDP ports
must replace the relay. Docker Play remains disabled; successful provisioning means
services plus authenticated pairing/control access, not qualified streaming.
The older evidence tables below describe their original validation milestones.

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

## Follow-up: country paging and per-rental storage

- **378 native workspace tests and 65 UI/control regressions passed** on the Linux host. The desktop build and localization lint passed. Fixtures cover stable page slicing, country/template filters across requests, an understated provider response limit, a quote at the edited disk size, and rejection of stale or substituted approvals.
- A read-only public Vast scan for the saved template observed **273 unique matching on-demand offers in seven requests**, with **64 at most in any single response**. It reached an empty tail for that scan; changing markets and account filters can produce different results. Separate requests for one unchanged offer at 100 GB and 150 GB returned different rates. No paid request was used to validate either behavior.

## Release evidence still missing

| Gate | Status |
| --- | --- |
| Pinned image, startup, and resolved provider template | **None.** The supplied generic Vast template is not a No Land release image or verified request configuration. No production image digest or effective profile hash exists. `noland-full-pipeline-v1` / `noland-probe-v1` with the mirrored fixture hashes is a wire test only. |
| Container service supervision and live observer isolation | **Not implemented.** Build a real service adapter and positive per-allocation observer confinement before attaching a probe to a shared kernel. Establish real PID/parent identity and nested-runtime attribution. |
| Actual full-pipeline checks | **Not run.** There was no allocated container on which to validate Xorg/EDID/NvFBC/NVENC, Moonlight, WireGuard and policy readback, input/audio, BPF attribution, nested Bubblewrap, storage round trip, or recovery. No capability denial was observed either. |
| Performance | **Not measured.** A valid comparison must match resolution, refresh, codec, bitrate, FEC and measurement definitions; separate capture/encode, decode/presentation and RTT/jitter, and record medians and tails. The earlier ~8 ms observation was a user report, not a measured acceptance criterion. |
| Feedback production rollout | **Not done.** Existing v1 production remains unchanged. Review and publish v2 documents, verify v2 on staging with the registry migration, then enable the API gate before releasing this desktop enrollment requirement. |

No Docker commands, real Vast create/destroy, production migration, Worker deployment, or image publication were performed during validation. Release builds do not expose Docker selection or paid creation. Dev builds can rent a test candidate after explicit confirmation; neither confirmed allocation nor SSH access qualifies it to stream.
