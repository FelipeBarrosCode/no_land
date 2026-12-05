# Shared Storage / Runtime implementation progress

Tracks execution of [the specification](docker-shared-storage-technical.md).
The original plan remains the target; the entries below distinguish implemented
code from remaining integration.

## Implemented locally

- Versioned portable app metadata and machine-local binding contracts.
- Existing runtime UUID preservation through explicit adoption.
- XDG-aware store selection, legacy-store retention and conflict detection.
- Non-creating status/description reads.
- Per-application private HOME/config/data/install candidate mappings.
- Import of already-restored local files using the original portable identity.
- Relative executable, working directory and argv used by registered launches.
- Explicit state-core session root construction and per-app runtime maps.
- One launch specification rendered as bubblewrap or PRoot against a private image.
- Managed session descriptor with dynamic display, X socket and audio endpoint.
- Docker descriptor provisioning and a standalone container runtime installer.
- Embedded client source bundle includes the new modules.
- Docker runtime commands use pinned SSH and the managed-session user bridge.

The metadata inspection/import layer does not transfer or restore file contents.
Candidate paths do not authorize privileged filesystem operations.

## Runtime commands

```sh
# Explicitly adopt a native installation; retain registration and personal data.
noland-runtime storage adopt --app-id <existing-uuid> --install-root /path/to/app

# Read-only metadata export. An AppImage can be described before adoption.
noland-runtime storage describe --app-id <existing-uuid> --json

# Register files already restored at this destination, without launching them.
noland-runtime storage import --json-stdin
```

Import input is `{ "portable": <PortableRuntimeAppV1>, "installRoot": "/local/app" }`.
It validates the local ELF entry, refuses identity collisions and is repeatable
after a partial metadata write. It is not the future privileged restore RPC.

The development installer is
`scripts/runtime/install-container-runtime.sh <rental-id> <source-archive-sha256>`.
It requires a verified source delivery and existing managed Docker session,
builds/tests the companion with a pinned compiler, and creates a separate image.
The development builder probes for private-device/chroot support, with a PRoot
fallback; application execution uses PRoot on Docker. Its resolved package inventory
is recorded, but it is not a published
reproducible runtime artifact.

## Remote qualification — rental 64146781

Verified on 2026-12-04:

- Installed `/usr/local/bin/noland-runtime` and development image
  `ubuntu24-container-8f7e8410bcfcfb0c`.
- Deployed source archive SHA-256:
  `d88e8a1e35e5fd901146312b8a3e3f6fe809fec804b0c70799bc76ca27b71ce9`.
- Linux tests passed: 18 unit, 8 CLI, and 7 storage-portability tests.
- `doctor --json` returned `validated-session`: all seven checks passed
  (glibc, newer-glibc symbol, X11, OpenGL, Vulkan, audio, rendered surface).
- Hardware rendering used NVIDIA RTX 4000 Ada / driver 595.99.02; the rendered
  surface probe reported approximately 60 FPS.
- `scripts/runtime/verify-container-runtime.py` compiled, registered, adopted,
  and launched the fixture twice. Both windows appeared on `:190`; the fixture
  verified `/home/runtime` and the private image recipe receipt. Its private
  save counter advanced from 17 to 18.
- Retained qualification registration:
  `noland:runtime:fab35935-6f93-439a-98f7-9c67e7b7e54e`.
- The managed-session command bridge successfully returned runtime status.
- Original Xorg, private PipeWire, pipewire-pulse, and Sunshine processes
  remained running with their original PIDs (4152, 4166, 4170, 4182).

Deployment exposed and fixed three issues: PRoot/dpkg file replacement during
image construction (capability-probed chroot build path), optional legacy NVIDIA
OpenSSL adapter selection, and overlong translated D-Bus socket paths (short,
private per-launch session directories).

This qualifies this Docker session and the fixture's local save persistence.
Cross-machine cloud backup/restore and real Steam/Proton titles remain pending.

## Remaining work

- Exact registered-runtime discovery and verified alias integration in state-agent.
- Published locked runtime images and artifact catalog.
- Schema-2 manifests with isolated catalog/reader routing.
- Finish runtime-portable scopes and scoped operation APIs beyond the Docker
  selected-app upload path documented below.
- External cloud-provider qualification of the snapshot upload path.
- Scoped restore transaction, conflict handling and crash recovery.
- App-library Restore & Launch orchestration and capability UI.
- Steam/Proton policy qualification and the four-backend-direction matrix.

Linux/runtime smoke checks and remote deployment results are recorded separately
from the local registration/mapping tests; synthetic byte-copy fixtures do not
constitute a Shared Storage backup/restore test.

## Shared Storage agent installation — rental 64146781

Development installation verified at 2026-12-05 02:12 UTC:

- Built source archive
  `d310d81d6db53a9ecf87d06b9dcfdb4b0e932bb6bb2e0efc749a0a99c2a20899`
  using the rental's pinned Rust toolchain. Compiler/libelf build dependencies
  were extracted into `/opt/noland/state-agent-build/dependencies`.
- Installed `/usr/local/bin/noland-state-agent`; Supervisor service
  `noland-state-agent` runs directly in the container as `noland-stream`,
  outside PRoot and the private application runtime image.
- Supervisor configuration:
  `/etc/supervisor/conf.d/noland-state-agent.conf`.
- State: `/var/lib/noland/state`; RPC: `/run/noland/state-agent.sock`;
  log: `/opt/noland/runtime/control/state-agent.log`.
- `NOLAND_HOME` uses the real managed HOME. XDG environment values use the
  managed session, and `XDG_DATA_DIRS` includes its launcher directory.
- RPC API 18 responds. Health is **degraded**, with observer state
  `missing_capability`: effective `CAP_BPF` and `CAP_PERFMON` are unavailable.
- Original desktop, Sunshine, and private audio processes remained running.

### Initial disposable save-file test: blocked

Created and discovered
`desktop:storage-sync-fixture-844eb478ea1c4951abd6e0eaece2df9d`.
Its save is at
`/opt/noland/runtime/session/data/storage-sync-fixture-844eb478ea1c4951abd6e0eaece2df9d/save.json`.

Explicitly bound the fixture directory and invoked `ReconcileApp` before and
after updating its counter from 17 to 18. Both calls returned `reconciled: 0`;
the fixture had zero indexed files and the save had no path association.
The result is retained as `qualification-result.json` beside the save.

The current agent's `/opt/noland` internal-path exclusion includes this managed
HOME, so merely starting the KVM-oriented agent does not enable Docker sync.
Its global logical roots also still come from `LogicalRootMap::from_home`.
The scoped Docker filesystem/discovery integration and observer replacement
remain required. No cloud backup/restore round trip was attempted or verified.

## Docker sync-before-upload

Implemented an explicit `NOLAND_STORAGE_MODE=docker-on-demand`. The default
`observed` mode keeps the existing KVM backup implementation and eBPF observer.
Docker starts no eBPF observer or event-driven checkpoint loop. Its health reports
`pre-upload-scan`, `on_demand`, and no required kernel capabilities.

The selected-app upload path:

1. Resolves exact known installation and explicitly bound state roots under the
   managed HOME, using its configured XDG layout.
2. Enumerates and copies the current files on every upload, before any parent
   lookup or clean/no-op decision. Directory traversal uses Linux descriptor-relative
   no-follow opens, bounded depth/entry counts, cancellation checks, and mutation
   checks. Missing/unreadable roots and unstable files fail the operation.
3. Hashes only the staged bytes. Fresh enumeration identifies additions,
   same-size/same-mtime edits, removals, and renames without filesystem events.
4. Uses the selected repository's catalog for ancestry, rather than another
   profile's machine-local latest commit.
5. Publishes through the existing encrypted pack, index, commit-marker, and
   catalog APIs; then refreshes the local file index.

Every request currently builds a fresh bundle, including unchanged uploads.
It does not claim an application-wide atomic snapshot (`BestEffort` consistency).
Symlinks and special files currently fail explicitly instead of following them
or silently omitting content. Broad HOME/XDG/control/cache roots are rejected;
the global `/opt/noland` exclusion remains intact for KVM.

### Client and installation

- Docker's Save action lists the discovered inventory, annotates upload readiness,
  and calls `GetUploadPreparation` before `StartBackup`.
- The export dialog describes the pre-upload scan; progress and cancellation use
  the separate Docker transport.
- `scripts/runtime/call-container-storage.py` verifies the managed rental,
  session user, agent executable/peer UID, and on-demand capability through pinned
  SSH, then calls the Unix socket directly as `noland-stream`.
- Credentials and the repository key travel over stdin to the existing ephemeral
  session handoff; no KVM/systemd deployment helper is invoked.
- `scripts/runtime/install-container-storage.py RENTAL_ID BINARY SHA256` installs
  an already-built/tested development binary and configures only the separate
  Supervisor service. It preserves the agent UUID and stores the previous binary
  and configuration for rollback.

Automatic Docker deployment, registered-runtime identity/dependency capture,
schema-2 portability, and Docker Restore & Launch remain separate unfinished
integration. Current scopes do not imply complete portability of system-installed
applications or arbitrary runtime images.

### Live service qualification

Rental `64146781` now runs the on-demand mode, directly outside PRoot, with the
same agent UUID `54e99758-f182-4386-80f5-ef2eaab4ba9e`.
The initial final sync-before-upload source archive was
`09c997a87a6c91f9b7f946533b4535632d3b996ea8d8e99cc5ba48d392ff1f89`;
with binary SHA-256
`a90c6ce7975b34ad98eeae6f3dd6ab0252b515d83d8a42ee056a1a0aeef36eee`.

The retained desktop fixture was given a private test installation under
`session/Games/storage-sync-fixture-844eb478ea1c4951abd6e0eaece2df9d`.
Through the production bridge, `ListDockerUploadApps` and
`GetUploadPreparation` identified its installation and manually bound data root.
Two `StartBackup` operations successfully committed encrypted bundles:

- First: `727352a5-7c40-47d5-80da-83789b2105b1`.
- Second: `a5190f36-6997-4acd-9ef2-f454cd33bb4b`.
- Save counter: **18 → 19**, preserving size and mtime.
- New file and rename appeared in the index; deleted/old-name files disappeared.
- The second upload rescanned/rehashed five files (27,888 bytes) without events.
- Original Xorg, private PipeWire, pipewire-pulse, and Sunshine PIDs
  `4152/4166/4170/4182` remained alive.
- An unchanged upload after the final service upgrade also rescanned all five
  files and committed `933ca601-6646-40e3-9b30-36b4a6845eca` (12,117 encrypted
  pack bytes). Its receipt is `latest-result.json` alongside the original receipt.

This was an rclone **local qualification repository**, not an external cloud
transfer. Its receipt is:
`/opt/noland/runtime/session/.local/state/storage-upload-qualification-cb6557ac89be4ec89c2d74d929aca0de/result.json`.
An encrypted backup/download/verified restore to a different HOME/XDG mapping
also passes in the Linux tests.

The full Linux agent suite must run from an ordinary user-files directory, not
`/opt/noland`, `/root`, or `/tmp`: those locations intentionally exercise existing
KVM internal/system/volatile exclusions. The suite passed from a disposable
`/home/noland-agent-tests-*` directory: **54 tests passed**, including six
Docker tests and the existing backup/reconciliation tests. TypeScript checking
and all 19 instance-control tests passed. Desktop Rust and test-target checking use
`NOLAND_SKIP_APP_BUILD_RS=1` because the checkout lacks the packaged
`state-agent/prebuilt/*/agents.tar.gz` resource required by the full app build.

## Inventory and backup-performance correction

The export dialog no longer offers a performance selector. Requests use `fast`;
the agent's backup RPC enforces that policy for older requests/retries too.
Default/manual/seal backup callers use fast mode, and automatic provider tuning
uses the throughput profile. This retains incremental hashing where applicable
instead of forcing the slower `full` verification mode.

The previous Docker list silently dropped every application without a complete
upload scope. The remaining “All discovered applications” row was also invalid
for Docker's exact-app upload API. Both issues are corrected:

- The first inventory read discovers desktop entries from the managed XDG data
  directory with user overrides, plus system desktop entries.
- Docker-only parsing unwraps VirtualGL and the known managed Python/PRoot
  launcher protocol to identify the actual program without executing launchers.
- Runtime registrations are displayed using `noland:runtime:<UUID>`.
- Apps without upload mappings remain visible with an explicit readiness reason.
  They are not falsely offered as complete portable backups.
- The Docker list contains actual applications, not a wildcard pseudo-app;
  Refresh reruns inventory discovery.

System-package installation/dependency mappings and runtime-portable upload
mapping remain unfinished. This correction makes those limitations visible;
discovery alone does not authorize new filesystem roots.

Deployed and verified on rental `64146781`:

- Source archive: `82f3cff34719f1989fde262a330b8bfbcc922048f46ab1ef916ac98ea1ddf701`.
- Binary: `44232152356f2152f6a22babb9134aec640a7f6d265cc35ac89a288d07af43c5`.
- Fresh inventory: **61 entries**, including Firefox, Chrome, Blender, Steam,
  and the original runtime registration. **One upload-ready fixture**;
  the other entries report their missing mapping rather than disappearing.
- A compatibility request specifying `balanced` completed with effective mode
  `fast`, bundle `b5b619f9-4646-4633-8ea1-dc3d1f61948e`.
- Receipt: `inventory-result.json` in the retained local qualification directory.
- Original desktop/audio/Sunshine PIDs remained alive.
- Linux: 32 discovery tests and 55 agent tests passed.
- Local: TypeScript and desktop Rust test-target checks passed; all 20
  instance-control UI tests passed.

## Google Drive verification and Docker Sync

Google Drive verification now queries the saved destination directly from the
desktop. It resolves each folder segment by exact name and parent, rejects
ambiguous duplicates, and requires `bundles`, `packs`, `catalog`,
`catalog/commits`, and `checkpoints`. Settings performs this read-only check when
the connected Drive profile is opened. Explicit destination setup may create
missing folders; normal verification and transfers do not create them.
The verification result updates `destinationReady` only for the same saved
destination and credentials. Folder verification does not claim that a
write/delete probe was performed. Other providers retain their existing probe.

On the saved Google Drive profile, `Noland_storage` and all five required
subfolder paths were verified through Google's API. No folders needed creation.
The saved profile was marked verified after that check.

Docker Sync now uses the pinned managed-session bridge for `ListCloudCatalog`
and `StartRestore`, including operation progress and cancellation. It does not
enter the KVM installation path. Restore validates all manifest files and
tombstones against the selected app's explicit local install/state mappings
before publication; control directories, other apps, traversal, and symlink
destinations are rejected. The agent advertises `scoped_restore_supported`;
the bridge requires it before enabling restore on older deployments.

This enables restoring mapped application bundles. It does not add portable
runtime dependency mapping or unrestricted restoration of arbitrary files from
Drive, and a fresh machine still needs application-root mappings.

Live Google Drive qualification on rental `64146781` completed:

- Uploaded fixture bundle `c04c172f-2976-4d93-83fc-63e3391d591a` into the saved
  `Noland_storage` repository using the saved profile's encryption key.
- Read the authenticated cloud catalog (three applications), changed the local
  fixture save, then restored the selected bundle through `StartRestore`.
- Both operations reached `COMPLETED`; the restored save matched its original
  SHA-256 `77d4ad7880ca501257ff46ca5991a720e762d2b31d21241e75faf47e2f1ffc96`.
- The original Xorg, PipeWire, pipewire-pulse, and Sunshine PIDs stayed alive.
- Receipt: `drive-sync-result.json` beside the earlier qualification receipts.
- Linux: 32 discovery and 56 agent tests passed, including cross-app/control
  path and symlink restore rejection. All 20 UI tests and TypeScript passed.
- Desktop Rust test-target checking passed. Executing the desktop unit test
  binary with `NOLAND_SKIP_APP_BUILD_RS=1` is blocked by unresolved native
  Moonlight symbols; it is not counted as a passing unit-test run.

Final deployment (including the restore capability handshake): source
`11b9561ce5f195cdc35b3fe490b08da6818a900213fc9edc086a088aa13fa67f`,
binary `64b74ae178c4b38840181f568d571d75500b128f9ca65738e15d0998a9dcb1b3`.
Health returned `ok` with `scoped_restore_supported=true`; the agent UUID and
original desktop/audio processes were preserved.

Sync presents one selectable row per application, bound to its current complete
bundle (or the latest bundle in legacy catalogs without a complete head).
Selecting an app restores that entire bundle. Bundle history and file/folder
selection are no longer exposed in the Sync dialog.
