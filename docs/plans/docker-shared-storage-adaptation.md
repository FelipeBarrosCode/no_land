# Docker Shared Storage: staged adaptation plan and implementation status

Status: **first read-only increment implemented; full storage adaptation is not complete**. The user approved attempting this plan. That implementation does not authorize or perform remote storage-agent installation, credential handoff, uploads, restores, or home migration. See [runtime parity](../docker-runtime-parity.md) for the broader runtime status.

## Implemented increment (2026-12-03)

- Docker's library command now reads catalog metadata locally, instead of calling the KVM state-agent bootstrap. The existing KVM loader and Docker mutation guards remain intact.
- Only an explicitly active saved provider profile, existing credentials, and existing repository key are used. No key generation, OAuth refresh, bucket creation, tool installation, or credential transfer to the rental is performed.
- A bounded Unix local-rclone reader checks `catalog/LATEST`, its `.COMMITTED` marker and encrypted catalog, using the existing state-core types and crypto. It checks schema/commit identity and bounded metadata, authenticated decryption and bounded decompression. Only an authenticated empty catalog is reported empty. Missing/incomplete publication or authentication/read failure is not empty; historical-commit recovery is not yet implemented.
- Catalog contents are metadata only. Remote target state stays `Unknown`, not `Missing`; game launch and restore remain disabled. The shared launcher loads automatically on open, shows failure/prerequisite details, and does not send these catalog titles to automatic artwork lookup.
- Account/profile/credential changes advance a native epoch, including A→B→A changes. Frontend generations reject late results. Random request IDs plus acknowledged registration/cancellation stop superseded/closed reads; subprocesses are killed/reaped before temporary credential files are removed. Registration count, output sizes, read concurrency and process deadlines are bounded.
- `docker_storage_scope.rs` supplies a **pure lexical planning contract**, with exact reviewed source→logical mappings, canonical application identities, traversal/overlap rejection and explicit pending native requirements. It is compiled but deliberately **not connected to remote enumeration, approval, backup or restore**. No reviewed app policies are silently added. The state-agent's `/opt/noland` exclusion remains unchanged.

### Current prerequisites and limits

- The local metadata reader requires an existing Unix `rclone` 1.60+ in the 1.x series on an absolute PATH. Local development tooling now includes checksum-verified rclone 1.76.0; see preparation evidence below. Release/cross-platform packaging remains outstanding. The UI reports `NotChecked` when prerequisites are missing rather than falling back to rental execution. Windows and SFTP return an explicit unsupported reason.
- Expired OAuth credentials require reauthorization; this reader does not refresh them. Validated catalog metadata is not evidence of manifest/pack availability, Docker compatibility, or restorable content. The current encrypted format contains no repository/account ID binding; it authenticates with the saved key and is isolated by the selected local connection, not by a new identity guarantee.
- Runtime session observation, native no-follow/mount verification, app-policy selection, snapshot/reconciliation, observer adaptation, credential lifecycle, restore, game dispatch and shutdown integration are still future milestones below.
- Validation: host `cargo check --locked --no-default-features --target x86_64-unknown-linux-gnu` passed with the existing development resource override; TypeScript `tsc --noEmit` and tracked-file `git diff --check` passed. Rust still reports unused-code warnings for the deliberately unintegrated scope planner and existing unrelated code. Added regression test source, but did not run tests under the existing no-tests instruction. No live cloud catalog, backup or restore round trip was attempted. No Docker commands or remote storage changes ran.

Implementation files: `src-tauri/src/services/shared_storage/local_catalog.rs`, `src-tauri/src/services/docker_storage_scope.rs`, catalog command/model/UI integration and `AppContext::storage_catalog_epoch`.

## Local preparation and read-only rental inspection (2026-12-03)

- Installed only the official Linux amd64 rclone 1.76.0 executable into the existing ignored development tooling directory, `src-tauri/target/host-dev-tools/root/usr/bin/rclone`. No system-wide installation or remote tool installation occurred.
- Source: `https://downloads.rclone.org/v1.76.0/rclone-v1.76.0-linux-amd64.zip`. Archive SHA-256 matched the published official HTTPS checksum before extraction/execution: `b00f00b3266c3764413afe599d3ec316f6f43b3e0ea8a0bc1d186d2133e46df7`. PGP signature verification was not performed. Executable SHA-256: `62e4d3e5432f2c685f1834b8bb342058ff0611c99d048aeb44bb8d8fd611527e`.
- `rclone version` succeeded and absolute PATH discovery succeeded with the existing host development PATH. Future dev launches must retain this tooling directory in PATH. This is local preparation, not application bundling across operating systems.
- Local state inspection found no configured storage profiles, no explicitly active profile, and no global repository key. A live authenticated catalog read remains blocked; do not create a new key for an existing repository or invent a provider connection.
- Pinned managed SSH to the existing rental succeeded. Bounded, non-recursive metadata inspection opened each config/data path component with no-follow directory handles. The dedicated account and inspected config/data roots belong to UID 996, GID 989. These observations are not snapshot approval, complete mount validation, or allocation/session continuity proof.
- The inspected roots contain desktop settings alongside wallet, PKI and runtime-related entries. No file contents were read, and neither whole config/data root was selected. A specific application/data root still needs explicit selection and review before snapshot implementation/use.
- No cloud read, upload, restore, agent installation, credential transfer, test suite, or local Docker execution occurred. The dev service was inactive when checked; no app relaunch was performed in this preparation step.

## Reuse versus adaptation

Keep the existing storage engine: content-addressed chunks, compression/encryption, manifests, transactional publication, restore verification and application/personal-overlay ordering. Adapt its environment and authorization boundaries, not its storage format merely because the execution backend is Docker.

Do not call the current KVM library loader unchanged. Its `ensure_state_agent` path can install agents/rclone and transfer provider sessions or repository keys. Opening a library should not silently perform those mutations or cross that credential boundary.

The current Docker desktop is a dedicated non-root session at `/opt/noland/runtime/session`, with `config`, `data`, and `cache` XDG directories. The state core excludes `/opt/noland`; existing logical paths expect conventional home/XDG locations. Neither removing that entire exclusion nor assuming `/workspace` is persistent is safe.

## Decisions requested

| Decision | Recommended first milestone | Alternative / consequence |
| --- | --- | --- |
| What to preserve | Saves/settings for approved apps first; define full-install roots in the same contract | Full application/game installations from day one require dependency/runtime ownership and much larger transfer validation |
| Remote roots | Explicit approved data and installation roots, with logical mappings into the existing dedicated desktop | A new home/data layout needs an approved migration; do not move existing files automatically |
| Tracking | Bounded snapshot/reconciliation of approved roots with honest incomplete/changed-file status | Continuous observation needs a container-confined observer design; current eBPF agent is not a drop-in unprivileged watcher |
| Cloud catalog | Read from the local client using the existing authorized provider connection | Reading on the rental requires an explicit credential/key handoff and cleanup policy |
| Backup trigger | User-approved backup, then approved automatic backup at defined session/application boundaries | Continuous uploads need conflict, cost, consistency, and shutdown policies agreed first |
| Restore conflicts | Preview differences and preserve divergent data; never silently overwrite it | Automatic conflict resolution needs an explicit per-app rule |
| Rental lifetime | Never auto-stop/destroy based on an unverified or incomplete backup | A later shutdown policy must verify publication and detect activity without uinput |

The first three decisions determine implementation scope. Complete game restoration and automatic launch are a later milestone if saves/settings-only is selected initially; a personal-only bundle cannot recreate a missing installation.

## Proposed delivery order

### 1. Read-only library contract

- Split catalog reads, remote discovery, agent installation, and authorization into separate operations.
- Prefer client-side cloud catalog reads without sending provider credentials to a rental.
- Return `notChecked`, `unknown`, `missing`, and `available` distinctly. A failed read is not an empty library.
- Validate entries against account/repository identity and supported manifests before presenting restore actions.

### 2. Container session/root adapter

- Resolve the actual session owner, home, XDG config/data/cache, display, Xauthority, D-Bus and Pulse endpoints from a validated session descriptor.
- Approve narrow application/personal roots; exclude private runtime controls, SSH/pairing material, authorities, caches and logs unless explicitly part of a reviewed policy.
- Map logical roots rather than replacing path strings. Preserve portability across KVM and Docker without assuming identical filesystem layouts or installed dependencies.
- For a symlink outside a root, identify the target and require a separate approved root or record incomplete coverage. Do not silently follow it into the host/provider filesystem.
- Verify ownership, mount boundaries and allocation identity; do not assume any provider path survives rental destruction.

### 3. Explicit snapshot/restore capability

- Run the storage service under the private supervisor, not systemd or a VM bootstrap.
- Start only approved functionality without requiring an unavailable observer. RPC health must not imply complete tracking coverage.
- Keep observation confined to this allocation. The current eBPF/libbpf observer is not a fanotify fallback and must not attach host-wide on a shared kernel.
- Require explicit approval before transferring credentials/repository keys; minimize their scope/lifetime and define teardown. A client-side catalog does not decide where backup/restore data transfer runs.
- Use existing encryption/publication/verification contracts. Report changing or unreadable files, unsupported links and interrupted operations instead of silently accepting a partial backup as complete.
- Demonstrate backup/restore into a disposable approved target before enabling overwrite or automatic jobs. Future tests require user authorization.

### 4. Complete restore and launch

Order must remain:

1. Validate the destination and application identity.
2. Restore complete application to `COMPLETED`, when required.
3. Restore personal overlay to `COMPLETED`.
4. Reload and reverify the launch target.
5. Start/reuse the managed desktop and launch as `noland-stream` with the real session environment.

Use one lifecycle reservation across restore and Play, with an internal already-reserved path. Do not bypass guards or nest independent reservations. `READY_TO_LAUNCH` is not proof of a completed restore. Steam/external-library roots and binary/runtime compatibility need explicit support rules.

### 5. Automation after verification

- Agree on backup scheduling, conflict behavior, transfer limits and recovery on interruption.
- Provide honest coverage for periodic reconciliation versus observed filesystem activity.
- Replace the VM lifecycle agent's uinput-based inactivity assumptions with an authenticated activity source compatible with XTEST.
- Keep stop/destroy blocked from claiming backup success when publication or verification failed. Do not silently delete a paid rental as a retry/cleanup action.
- Qualify the portable runtime separately: dynamic session paths, namespaces/Bubblewrap, and non-login execution. No unconfined fallback.

## Acceptance evidence before enabling storage

Record account switch/cancellation/restart behavior, denied roots, symlink escapes, session-control exclusion, changed-file handling, cross-backend logical mapping, full+personal restore ordering, integrity verification and remote secret cleanup. Explicitly distinguish compiled code from actual disposable-target backup/restore evidence. No production storage testing is implied by this plan.
