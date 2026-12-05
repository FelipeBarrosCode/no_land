# Shared Storage: KVM/Docker runtime implementation specification

Status: **implementation in progress; full integration not enabled** (2026-12-04).
See [implementation progress](docker-shared-storage-implementation.md) for the
implemented contracts/runtime code and the remaining storage integration.
This specifies concrete changes to the
[adaptation plan](docker-shared-storage-adaptation.md). Type/module/RPC names
marked proposed below do not exist yet. No storage-agent deployment, credential
handoff, cloud mutation, or restore is authorized by this document.

**Implementation detail:** [Part II](#part-ii-execution-specification) below is the
code-level execution specification. Its concrete decisions supersede the initial
options in sections 1–9. Symbols, wire formats and test names are targets unless
listed as implemented in the progress document.

## 1. Existing code and actual blockers

| Existing implementation | Required change |
| --- | --- |
| `src-tauri/src/services/docker_storage_scope.rs` | Keep lexical planning separate; connect it to remote filesystem verification and operation approval. Its current subset does not support Steam/prefix roots. |
| `state-agent/crates/noland-state-core/src/logical_path.rs::LogicalRootMap::from_home` | Add explicit validated XDG/runtime construction; Docker HOME does not imply `HOME/.config` or `HOME/.local/share`. |
| `state-agent/crates/noland-state-core/src/paths.rs::is_noland_internal` | Keep the global `/opt/noland` deny; introduce a separate narrow verified-app-data policy at authorized operation boundaries. |
| `state-agent/crates/noland-state-agent/src/lib.rs::StateAgent::boot` | Accept backend-specific roots and observation mode instead of always deriving conventional roots. |
| `state-agent/crates/noland-state-agent/src/main.rs` | Docker snapshot mode must not unconditionally start the observer, global process recovery, broad discovery, or automatic background work. |
| `state-agent/scripts/bootstrap-remote.sh` | Leave the KVM systemd/CAP_BPF/CAP_PERFMON bootstrap alone. Add a separate container installer. |
| `src-tauri/src/services/shared_storage/agent_runtime.rs` | Separate backend installation, socket selection, version/capability probing, and RPC transport. Current agent API is 18; the current socket constant is `/run/noland/state-agent.sock`. |
| `src-tauri/src/services/shared_storage/agent_handoff.rs` | `prepare_agent_operation_with_destination` currently installs rclone and calls `ensure_state_agent` before minting an ephemeral cloud session. Docker must enter only through approved backend dispatch. |
| `shared_storage_manager.rs` in that directory | Audit legacy `/home/{user}/rules.txt` and `.config/rclone` paths; do not route Docker through those helpers. |
| `src-tauri/src/commands/launch_library.rs` | Preserve the Docker restore/launch rejection until its operation-specific capability and lifecycle paths are implemented. |
| `state-agent/crates/noland-state-agent/src/restore.rs::prepare_restore_roots` | Do not automatically map unknown source Steam library IDs onto the first destination library for Docker. Require an approved destination binding. |

## 2. Proposed desktop-side modules and contracts

Add `src-tauri/src/services/shared_storage/backend.rs` as native-only dispatch,
with KVM delegating to existing behavior and Docker delegating to a new
`docker_adapter.rs`. No Rust trait object or new abstraction is required around
the chunk/crypto engine; dispatch only installation, session discovery, root
verification, capabilities, and operation admission.

Proposed native metadata:

```rust
struct StorageSessionIdentity {
    allocation_id: u64,          // Vast numeric rental ID
    agent_instance_id: Uuid,     // existing agent/storage UUID namespace
    session_generation: Uuid,    // non-secret native freshness identity
    account_epoch: u64,
}

struct StorageSessionDescriptor {
    identity: StorageSessionIdentity,
    backend: ExecutionBackend,
    uid: u32,
    gid: u32,
    home: PathBuf,
    xdg_config_home: PathBuf,
    xdg_data_home: PathBuf,
    runtime: RuntimeDescriptor,
    capabilities: StorageCapabilities,
}
```

Do not pass Vast's numeric ID as the agent's existing `NOLAND_INSTANCE_ID` UUID:
`AgentConfig::from_env` currently fails that parse and generates a fresh UUID.
Preserve both namespaces explicitly. Do not reuse or hash the desktop's secret
health token as a generation. Allocation/account change, lost continuity, runtime
replacement, or agent restart invalidate operation grants.

Proposed capabilities are operation-specific results, not one `supported` flag:
`catalog_read`, `app_discovery`, `personal_backup`, `complete_backup`, `restore`,
`launch`, `automatic_backup`, plus observation coverage and stable reason codes.
Missing eBPF must disable automatic attribution, not necessarily explicit
approved-root backup. A compatible RPC API version is not a capability grant.

Keep catalog-only operations on `local_catalog.rs`. Reading a catalog must not
install an agent or invoke `agent_handoff`.

## 3. Concrete root resolution and runtime bindings

Add a proposed `LogicalRootMap::from_session_paths(...)` constructor in
`noland-state-core/src/logical_path.rs`; validate each explicit absolute path and
keep `from_home` unchanged for existing callers. Pass operation-local roots through
discovery/reconciliation/restore as well as boot. A source audit found the other
`from_home` use in agent `lib.rs` in tests; the production problem is home-based
discovery and the use of one global root map, not multiple production calls to
that constructor.

Example of one reviewed application's portable entries:

| Source | Logical manifest entry | Destination |
| --- | --- | --- |
| KVM `/home/user/.config/example/settings.json` | `$XDG_CONFIG_HOME` + `example/settings.json` | Docker `/opt/noland/runtime/session/config/example/settings.json` |
| Docker `/opt/noland/runtime/session/data/example/save.dat` | `$XDG_DATA_HOME` + `example/save.dat` | KVM validated XDG data root + `example/save.dat` |
| Validated source installation | `$APP_INSTALL_ROOT:<canonical-app-id>` + `bin/game` | Approved destination installation root + `bin/game` |

These examples authorize no real app or directory. Never grant the complete
HOME, config, or data tree.

Proposed app/runtime policy entries contain:

- Canonical app ID and reviewed policy version.
- Backend/runtime kind, architecture and compatible runtime-version constraints.
- Logical root, permitted logical prefix, selected physical root, and entry rules.
- For PRoot/nested apps: guest path, outer backing path, and exact binding type.
- Launch recipe ID, executable-relative path and dependency recipe IDs.
- Consistency strategy: app stopped/quiesced, stable-file retry, or incomplete.

Select the backing root once; two bind aliases must not create two independent
copies of the same app data. Reject unverified guest mappings and rootfs-wide
selection. Runtime images/provider drivers are recreated from pinned recipes,
not captured as app state. Executables inside bundles are not launch authority.

Existing manifests keep their logical-root representation and crypto format.
Runtime-private root semantics require versioned metadata and reader negotiation;
Part II defines the new manifest version and isolated publication namespace.
For old bundles, produce an explicit compatibility result. Never infer a
destination from `source_path`; never rewrite arbitrary embedded absolute paths.
An application-specific file/launcher migration is a versioned reviewed policy.

## 4. Remote filesystem boundary: not a string allowlist

Add a proposed `verified_roots` module in `noland-state-agent`, used by both the
snapshot and restore operation entry points. A `PlannedScope` from the desktop
is only a candidate: the remote agent independently observes the current session,
checks the installed app policy, obtains approval binding, and opens the roots.

Proposed internal `VerifiedAppScope`:

- Private constructor, non-serializable owned directory FDs.
- Bound to identity, operation ID, app ID, policy revision, mapping digest and
  root device/inode/mount identities.
- Verify root-owned trusted ancestors where required; verify app-data ownership
  separately. A user-owned data directory does not make its contents trusted.
- For existing entries use `openat2` beneath/no-magiclink/no-symlink resolution
  with an explicit mount policy; reject unexpected mount transitions.
- If unavailable, use an audited component-by-component `openat`/`O_NOFOLLOW`
  implementation with equivalent guarantees, or report unsupported. Never
  substitute `canonicalize` followed by path-based file operations.
- Snapshot reads and restore parent creation/temp-file/rename operations stay
  relative to verified directory FDs. Recheck file identity around reads.

Policy precedence:

1. Always deny secret/control/volatile entries and special files.
2. Ordinary paths retain the existing global exclusion policy.
3. The only exception to the broad managed-tree classification is a file below
   a `VerifiedAppScope` app-data root and allowed by that app's entry policy.
4. Apply logical secret/volatile rules again after mapping; user credentials can
   live inside otherwise valid app trees.

Do not add a boolean `allow_opt_noland`, weaken `is_noland_internal`, or turn a
client-supplied list into `VerifiedAppScope`. Audit every early exclusion in
discovery, attribution, snapshot and restore: the new scoped path must be
consistent without changing unscoped/KVM behavior. The current restore planner
also needs raw relative-path validation before its normalizer strips syntax.

Initially reject symlinks/hardlinks/devices in the portable mutation path.
External symlink targets require a separate approved verified root and policy.
Report incomplete coverage instead of following an escape.

## 5. Proposed container service and credential boundary

Add a separate container bootstrap beside `state-agent/scripts/bootstrap-remote.sh`
and a new Docker installer in desktop `agent_runtime.rs`/`docker_adapter.rs`.
Use pinned architecture-specific prebuilt agents/rclone with live hash/API checks.
Do not run the KVM bootstrap as a fallback.

Proposed locations, all outside snapshot roots:

```text
/opt/noland/storage/                 root-owned, non-user-writable
  releases/<verified-build>/        pinned agent/tools
  config/                          root-only descriptor/policies
  state/                           persistent DB/journal
  run/                             private socket and ephemeral operation data
```

Use a separate supervisor configuration/process group from desktop/Xorg.
Installer starts only after explicit storage setup approval and validates
ancestors/symlinks before publication. An audio/desktop restart must not terminate
an accepted storage operation, and storage cleanup must not signal the desktop.

Initial control-service proposal: container-root agent with a root-only Unix
socket and validated filesystem operations; no public TCP listener and no new
kernel capabilities. Use pinned SSH for bounded RPC. Verify peer credentials;
the same managed desktop UID must not have access to the credential-bearing
control socket. Keep cloud transfer/key material out of desktop HOME, inherited
app environments, command-line arguments, journal payloads and logs.

This root-service choice requires a privilege review before implementation.
Where privilege separation is introduced, workers may receive only verified
file handles/operation-scoped transfer authority, not unrestricted provider
credentials. Do not switch the whole agent to `noland-stream` and assume a
mode-0600 socket protects secrets from other same-UID applications.

Add an explicit `snapshot_only` agent mode. Do not attempt BPF attachment, broad
`/proc` bootstrapping, VM inactivity/uinput logic, or unapproved background
discovery in this mode. Periodic approved-root reconciliation can follow later,
with `tracking_coverage = reconciliation`, not complete process attribution.

## 6. RPC, approval, cancellation and publication

Extend `noland-rpc` and the agent handler together. Proposed new methods:

```text
GetStorageCapabilities()
DescribeStorageSession()
PlanBackup(app_id, mode, selected_root_ids)
PlanRestore(app_id, bundle_id, destination_bindings, conflict_policy)
AuthorizePlan(plan_id, plan_digest, operation_id, explicit_approval)
StartScopedBackup(plan_id, approval_id, operation_id, ephemeral_session)
StartScopedRestore(plan_id, approval_id, operation_id, ephemeral_session)
```

Names/payloads are proposed, not existing RPC. Existing methods include
`GetHealth`, `StartBackup`, `GetAppPaths`, and `VerifyBackupCommit`.
In Docker mode reject legacy mutation methods lacking a verified scope and
reject wildcard/default `"*"` app selection. A caller cannot opt back into VM
mutation semantics by omitting the new fields.

The plan response includes version, source/destination identity, selected app
policies, logical root bindings, exclusions/coverage, conflict preview, estimated
bytes, consistency state and expiration. The agent stores canonical plan data;
the desktop confirms its digest and displays the preview. Agent-issued opaque
approval handles are bound to that exact operation/session/account scope.
Authentication of the RPC connection alone is not operation approval.
Revalidate source/destination identity before execute; stale plans require a new
preview. Refresh credentials only through existing explicit authorization rules.

Use existing operation IDs/progress/cancellation where possible. Persist no raw
ephemeral sessions/master keys in retry requests. After restart, status is
`INTERRUPTED`; resumption requires reauthorization and root revalidation, not
replaying persisted credentials. Cancellation must drain bounded mutations and
reap transfer workers before deleting secret files or releasing lifecycle locks.

Reuse content addressing, authenticated encryption, committed catalog
publication and `VerifyBackupCommit`. Verify hashes before installation and
report partial/changing-file captures. Restore stages on the destination
filesystem, checks free space and filesystem capabilities, and uses the
existing transactional recovery engine only where it satisfies no-follow scope
rules. A failed post-restore check is not `COMPLETED`.

## 7. Play/runtime orchestration and UI wiring

Change Docker routing only after the corresponding capability passes:

1. `commands/launch_library.rs` validates backend/app/capabilities and takes the
   existing `InstanceLifecycleService::begin_action` ownership.
2. Preview/approve any required installation and personal restores.
3. Restore compatible installation/dependency recipes to completion.
4. Restore the personal overlay to completion, preserving conflicts.
5. Re-observe session and verify executable/launcher/runtime compatibility.
6. Dispatch launch through the backend runtime adapter with actual HOME/XDG,
   display/Xauthority/private audio/session bus, then start a fresh Docker relay.

Refactor `docker_play::reserve_play`/prepared Play calls to accept an internal
already-owned lifecycle reservation. Do not invoke a public Play command that
tries to reserve the same operation again. Work out lock ordering in code:
lifecycle ownership → storage operation lane → verified root handles; do not
retain unrelated global setup/UI locks during transfer.

Keep current KVM launch behavior behind the existing branch. Route Docker via
its managed launcher rather than `launch_remote_software`'s KVM assumptions.
Session D-Bus is observed at launch time, not fabricated as a fixed path.

UI/model changes:

- Extend `models/launch_library.rs` and `models/application_bundle.rs` with
  capability/reason/coverage and compatibility results.
- Expose them through commands; propagate to `src/lib/types.ts` and existing
  launch-library/shared-storage-manager components.
- Keep `Unknown`, `NotChecked`, `Missing`, `Available`, `Incompatible` distinct.
- Show exact restore mode, conflicts, dependency/runtime prerequisites and
  incomplete coverage. Catalog presence never enables launch on its own.

## 8. Proposed PR sequence and executable acceptance gates

| PR | Changes | Required gate |
| --- | --- | --- |
| 1 | Backend/session types, explicit XDG root construction, runtime mapping policies and capability results | Unit tests prove Docker XDG paths, separate numeric/UUID identities, strict mappings, unchanged KVM defaults and zero mutation on catalog reads. |
| 2 | Remote verified-root module and scoped entry policy | Adversarial filesystem tests prove symlink swaps, hardlinks, mount changes, secret entries, malformed manifest paths and stale generations cannot escape. No cloud access. |
| 3 | Snapshot-only agent mode, pinned container installer, private RPC and supervisor service | Disposable container starts without systemd/BPF; desktop UID cannot access control/key material; desktop and agent restarts are independent. |
| 4 | Scoped plan/approval/backup/restore RPC and ephemeral handoff | One approved app round trip verifies bytes/crypto/publication, conflict preservation, interruption recovery and credential cleanup. |
| 5 | Full-install/Steam/prefix/runtime policies and restore-and-launch wiring | Cross-backend complete+personal restore works for the selected policy; unsupported ABI/runtime mappings fail before mutation/launch. |
| 6 | UI capability rollout and opt-in automation | End-to-end cancellation/account-switch/Play races pass; automatic shutdown cannot treat partial or unverified backup as success. |

Add test fixtures to the existing crates:

- `noland-state-core`: logical-path constructors, legacy bundle classification,
  secret/volatile rules and scoped managed-data exception isolation.
- `noland-state-agent`: observer-disabled startup, RPC compatibility/default-
  wildcard rejection, approval expiry/replay, interrupted operations.
- `noland-restore`: FD-relative staging/rollback, conflicting files, cross-device
  staging refusal, link/mount attacks and integrity failures.
- Desktop `docker_storage_scope`/backend adapter/launch command tests: stale
  account/allocation/generation, root aliases, operation admission and KVM parity.

After tests exist, run targeted crate tests with
`cargo test --locked --manifest-path state-agent/Cargo.toml -p <crate>` and
desktop tests with
`cargo test --locked --manifest-path src-tauri/Cargo.toml <test_filter>`.
Run the frontend typecheck and repository regression commands from `package.json`;
do not claim these future tests have already passed.

Live matrix uses explicitly approved disposable targets only:
KVM→KVM, KVM→Docker, Docker→KVM, Docker→Docker, each with different UID/HOME/XDG
paths. Record complete-install and personal-only cases separately. Pin runtime
and policy versions in evidence. No test writes to the user's current game
directory or cloud repository without explicit authorization.

## 9. First implementation slice

PR 1 is the immediate code task: backend/session capability contract and explicit
root construction, keeping all Docker mutations guarded. Pick a small synthetic
native-app fixture for the first full-install + personal-state round trip, then
one real reviewed Steam/Proton policy. Saves-first rollout is not a permanent
feature cap; full-install roots and runtime portability are designed from PR 1.

Before PR 3/4 deployment, settle the control-service privilege review,
credential-transfer consent/expiry, approved app fixture/destination, conflict
policy, and app quiescence requirements. These are release gates, not invitations
to provision or move credentials automatically.

---

# Part II: Execution specification

## 10. Exact outcome and implementation order

The finished flow is:

1. Register/select an app on either backend.
2. Back up its installation and personal state under one stable application ID.
3. Select that app on a fresh rental.
4. Resolve its runtime requirement and destination directories.
5. Restore the installation, then the selected personal state.
6. Recreate the destination's runtime registration and launcher.
7. Launch it with the restored state and the destination's display/audio session.
8. Make a new save and back it up under the **same** application history.

Implement in the order **A → B → C → D → E → F → G → H → I → J** below.
Each unit has an independently checkable output. This is a dependency order,
not ten independent projects or an estimate of ten days.

The first complete fixture will be `noland-storage-fixture`, a small x86-64 Linux
application with an executable, an asset, an XDG config file and a save counter.
It will run through No Land Runtime with a private home. Then qualify an AppImage,
a native Steam title and a Proton title. Selection of the real titles is the only
fixture detail still requiring user input.

### Source findings that change the implementation

| Code inspected | Actual behavior | Consequence |
| --- | --- | --- |
| `runtime-agent/src/store.rs::Store::open` | Ignores XDG; uses `HOME/.local/share/noland-runtime` and `HOME/.local/state/noland-runtime`. | Resolve store locations explicitly and preserve existing stores during migration. |
| `engine.rs::register_selected` | Creates a UUID and stores an absolute executable; does not copy the installation. | Separate portable identity/installation metadata from the machine-local record. |
| `engine.rs::supervise` | Binds `app-data/<UUID>` to `/home/runtime`, and the executable's parent to `/app`. | Export the exact private-home and install bindings, not guesses from outer HOME. |
| `engine.rs::bwrap`, `session.rs`, `main.rs::gui` | Use fixed display/socket constants; GUI and worker clear environment. | A change to the session struct alone will not fix Docker launch. Propagate the descriptor through every launch path. |
| Docker `MANAGED_APP_RUNTIME` | Runs PRoot with `-r /`; it is a managed container launcher, not the Ubuntu24 private-rootfs engine. | Add an explicit runtime engine for private-rootfs apps; keep managed Steam launch as a separate adapter. |
| `noland-discovery/src/runtime.rs` | Searches private homes to translate `/home/runtime/...`. | Replace inference for registered runtime apps with exact record-to-binding resolution. |
| `backup.rs::run_backup` | Can return an unchanged personal backup before reconciliation when no dirty events exist. | Snapshot-only mode must enumerate selected roots before deciding there is no change. |
| `noland-snapshot::create_view` | Path-based recursive copy; directory copy returns success without a tree-wide consistency check. | Add a verified capture path; do not call this a quiesced snapshot by default. |
| `restore.rs::run_restore_with_session` | Calls broad discovery, removes a Steam manifest before constructing the restore transaction, and publishes launch-critical data early. | Scoped restore needs its own preparation and registration steps inside the transaction boundary. |
| `noland-restore::RestoreTransaction` | Has rollback/journaling but stores absolute paths. | Reuse its download/CAS machinery; introduce a handle-relative publication implementation and recovery format. |

## A. Establish portable app identity and runtime records

**Files:** `runtime-contracts/src/lib.rs`; `runtime-agent/src/store.rs`,
`engine.rs`, `main.rs`; `noland-state-core/src/identity.rs`.

### A1. Add these contract types

```rust
// Illustrative Rust; serialization uses camelCase in runtime-contracts.
struct PortableRuntimeAppV1 {
    version: u32,                       // 1
    app_id: String,                     // "noland:runtime:<UUID>"
    display_name: String,
    artifact_kind: ArtifactKind,        // native_tree | appimage
    entry_relative: String,             // e.g. "bin/fixture"
    working_dir_relative: String,       // e.g. "." within install root
    arguments: Vec<String>,            // argv, never a shell command
    runtime: RuntimeRequirementV1,
    data_policy_id: String,
    data_policy_revision: u32,
}

struct RuntimeRequirementV1 {
    os: String,                        // "linux"
    architecture: String,              // initially "x86_64"
    profile: String,                   // e.g. "ubuntu24-x86_64"
    image_recipe_digest: String,
    image_content_digest: Option<String>,
    launch_recipe_version: u32,
}

struct LocalRuntimeBindingV1 {
    version: u32,
    app_id: String,
    local_registration_id: String,
    install_root: PathBuf,
    data_root: PathBuf,                 // host backing for private guest HOME
    portable: PortableRuntimeAppV1,
}
```

`PortableRuntimeAppV1` is transferable. `LocalRuntimeBindingV1` is reconstructed
on each rental. Neither source executable paths nor source numeric UID/GID are
authoritative in the portable record.

### A2. Deterministic migration of existing records

1. Read the current `App` record and retain its `id`.
2. If it has no portable ID, assign `AppId::noland("runtime:<existing-id>")`.
3. Preserve its existing `app-data/<id>` directory. Record that physical binding.
4. Record `file` relative to a selected install root. For AppImage, select only
   the AppImage file. For a native directory app, require the actual app directory
   rather than assuming its executable's parent contains the whole installation.
5. Write a versioned companion record atomically to `bindings/<local-id>.json`
   under the runtime store lock. Keep it outside `apps/`: the current `apps()`
   implementation parses every `.json` there as an `App`.
6. Store aliases from any already-indexed state-agent identity after verifying
   the local registration mapping; do not merge histories by display name.

Do not generate a fresh app ID after restore. A separately registered copy may
initially have a different ID; joining histories is an explicit identity operation.
Do not derive identity from executable hashes: an update must retain the app ID.

### A3. Store layout resolution

New store defaults:

```text
data  = ${XDG_DATA_HOME:-$HOME/.local/share}/noland-runtime
state = ${XDG_STATE_HOME:-$HOME/.local/state}/noland-runtime
```

Add `StorePaths::resolve` and a non-creating `Store::inspect`. Reading status or
exporting storage metadata must not initialize an empty store accidentally.

Initialize `bindings/` and `installations/` alongside the existing directories
when storage setup is requested. Default restore installation target is
`store.data/installations/<sha256(canonical-app-id)>`; private data remains
`store.data/app-data/<local-registration-id>`. Reuse an existing validated binding
when present. Fresh imports preserve the UUID suffix as the local registration ID
unless it belongs to a different portable identity, in which case report a conflict.

Migration rule: if only the legacy store exists, use it and persist its selected
location; if only the XDG store exists, use it; if both exist and differ, report
`STORE_LOCATION_CONFLICT` and select neither automatically. Move stores only as
a separate resumable migration. Make `create_shortcut` use selected XDG data paths.

**Acceptance A:** upgrading a record retains its UUID, save bytes and launch
target; repeated migration is a no-op; restoring it to a new HOME retains the
portable ID while creating new local bindings.

## B. Export exact roots and support operation-local namespaces

**Files:** new `runtime-agent/src/storage.rs`; runtime CLI; `runtime-contracts`;
`noland-state-core/src/logical_path.rs`; new
`noland-state-agent/src/storage_scope.rs`; `noland-discovery/src/runtime.rs`.

### B1. Add a read-only runtime command

```text
noland-runtime storage describe --app-id <local-id> --json
```

Returns portable app metadata plus **candidate** bindings, version and observed
runtime identity. No credentials, launch, package install or cloud access.
The storage agent validates candidates independently; a runtime JSON record does
not grant root filesystem access.

For the existing private-home engine:

| Manifest root | Guest view | Source/destination host binding |
| --- | --- | --- |
| `$APP_INSTALL_ROOT:<app-id>` | `/app` | Selected installation directory |
| `$HOME` | `/home/runtime` | `store.data/app-data/<local-id>` |
| `$XDG_CONFIG_HOME` | `/home/runtime/.config` | `data_root/.config` |
| `$XDG_DATA_HOME` | `/home/runtime/.local/share` | `data_root/.local/share` |
| `$DOCUMENTS` | `/home/runtime/Documents` | `data_root/Documents`, when selected |

For a native managed-desktop app, `$HOME`/XDG instead refer to the outer session.
For Steam/Proton, use their explicit library/prefix bindings.

**Critical design:** these are per-app, per-operation root maps. Never replace
`agent.roots` globally with one runtime app's private home. Two runtime apps can
both contain `.config/fixture/settings.json` without referring to the same file.

### B2. Resolve collisions deterministically

- Roots are selected by explicit policy, then longest verified physical prefix.
- Equal physical roots with different meanings require one policy-selected
  canonical root; ambiguous candidates produce `AMBIGUOUS_ROOT_BINDING`.
- Normalize separators only after validating the raw manifest relative path.
- Scoped v1 accepts UTF-8 path components, rejects NUL, `..`, absolute paths and
  empty entry names; a directory-root selection is not a file entry.
- For new filesystem directory names use a full digest of canonical app ID.
  `AppId::storage_safe()` is lossy (`:` and `_` can collide), so it is not a unique
  directory key for the new layout.

### B3. Replace inference for known runtime apps

Add `discover_runtime_apps(bindings)` to discovery. It reads exact registrations,
inserts the stable app ID and install/data roots, and provides runtime requirements.
Keep existing heuristic discovery for legacy unregistered apps; do not use it to
authorize scoped restore. Two apps with identical guest executable paths remain
distinct because their registration IDs select different backing directories.

**Acceptance B:** classify → manifest → destination resolve yields the correct
four files on different HOME/XDG paths, including two apps with the same guest
filenames. No source absolute path is used to choose the destination.

## C. Make the runtime executable on both session backends

**Files:** `runtime-contracts/src/lib.rs`; runtime `session.rs`, `engine.rs`,
`main.rs`; new `runtime-agent/src/launch_spec.rs` and `backends/{bwrap,proot}.rs`;
`scripts/runtime/install-cloud-runtime.sh`; Docker startup managed-runtime helper;
desktop `services/runtime_manager.rs`.

### C1. Replace constant-based session wiring

Extend the session contract with schema version, non-secret generation, X socket,
explicit XDG paths and execution engine. KVM supplies its existing values.
Docker supplies observed managed values, currently:

```text
HOME=/opt/noland/runtime/session
DISPLAY=:190
XAUTHORITY=/opt/noland/runtime/Xauthority
X socket=/tmp/.X11-unix/X190
XDG_CONFIG_HOME=/opt/noland/runtime/session/config
XDG_DATA_HOME=/opt/noland/runtime/session/data
PULSE_SERVER=unix:/opt/noland/runtime/session/run/pulse/native
```

These are current layout values, not a substitute for validating session identity.
Generate a root-owned descriptor during managed session setup. The fixed-function
Xauthority helper reads that descriptor and checks the calling desktop UID;
it takes no caller-supplied arbitrary Xauthority path.

Update **all** consumers: bwrap construction, GUI environment, detached worker
environment, doctor probes, pulse-cookie lookup, shortcut invocation and desktop
`runtime_manager::run`. Preserve the selected store/descriptor location when
clearing the worker environment. Do not propagate arbitrary inherited variables.

### C2. One launch specification, two command builders

Extract the existing bwrap configuration into:

```text
LaunchSpec {
  image root, app install binding, private-home binding,
  session display/audio bindings, driver bindings,
  argv, working directory, sanitized environment
}
```

- KVM renderer: constructs the existing bubblewrap launch.
- Docker renderer: constructs a PRoot launch against the **selected Ubuntu image**,
  with explicit `/app`, `/home/runtime`, X socket, audio and driver bindings.
- Managed-container Steam: remains the current
  `managed-app-runtime.py steam ...` route, with storage mapping supplied separately.

The current PRoot `-r /` wrapper is not sufficient to run a private Ubuntu24 app.
Implement and test the new renderer rather than quietly routing such apps through
the provider userspace. PRoot bindings are execution mappings, not a security
sandbox or a guarantee of read-only installation files.

`doctor` executes its current libc, X11, OpenGL, Vulkan and audio probes through
the selected renderer. A profile string alone never sets compatibility to ready.
Report exactly which probe failed. Native ARM binaries remain incompatible with
the initial x86-64 profile; no emulation is implied.

### C3. Runtime materialization

Split the installer into shared image construction and backend session integration.
Docker integration uses the existing managed account/display/audio and a
prebuilt image extraction path; it must not run the current chroot/mknod installer
or install the KVM display helper.
Add immutable image-recipe metadata: base digest, package versions, architecture,
probe version and content/build inventory digest.

The present installer runs `apt-get` against moving repositories. Its recipe hash
does not prove identical installed package bytes. Store the resolved package
inventory and package artifact hashes in the image identity. Prefer a matching
verified image; if exact artifacts are unavailable, report `RUNTIME_UNAVAILABLE`.
A newer compatible image is allowed only through a versioned compatibility rule
plus passing probes, and is reported as a substitution.

Concrete build/delivery work:

1. Add `runtime-images/ubuntu24/packages.lock.json` containing package version,
   architecture and `.deb` SHA-256 for the resolved dependency closure.
2. Add `scripts/runtime/build-image.sh`, run on the Linux image-builder, to assemble
   the pinned base and locked packages, install the libc probe, remove transient
   device/session data, and emit an archive plus a content inventory.
3. Emit `noland-runtime-ubuntu24-x86_64-<digest>.tar.gz` and measured compressed/
   extracted sizes. Add its HTTPS release location and digest to a
   `runtime-images/catalog.json` embedded in the shipped client.
4. Reuse `runtime-agent/src/artifact.rs` download, size/digest verification and
   inactive extraction logic behind a new trusted-catalog install entry point.
   Audit archive link handling before reuse. No artifact URL is accepted from
   a restored application manifest; the requirement is resolved in the catalog.
5. Activate only after inventory and runtime probes succeed. Both backends can
   consume the same image. Existing provisioned KVM images remain selectable after
   inventory/compatibility qualification.

The exact release bucket/account is a deployment choice; the artifact name,
catalog format, content checks and installation behavior are implementation work.
This avoids requiring privileged image construction inside a rental.

**Acceptance C:** the same fixture executable launches under both renderers,
sees `/home/runtime`, uses the correct desktop, and writes to its own backing
data root. A fixture requiring the Ubuntu24 libc does not accidentally run using
the Docker provider libc.

## D. Define the bundle contract and old-reader behavior

**Files:** `noland-state-core/src/manifest.rs`, `lib.rs`; storage manifest/catalog
readers and writers; desktop `local_catalog.rs`, application bundle models.

### D1. Versioned portable runtime manifests

Current manifest schema is 1. Introduce schema 2 for runtime-scoped bundles,
retaining the current file/chunk/encryption representation and adding a typed
`runtime_portability` field:

```json
{
  "schema_version": 2,
  "runtime_portability": {
    "version": 1,
    "root_namespace": "runtime_private_home",
    "portable_app": "<PortableRuntimeAppV1 object>",
    "installation_bundle_id": "<UUID or null>",
    "minimum_reader": "runtime-portability-v1"
  }
}
```

The strings in angle brackets illustrate typed values, not literal wire values.
Personal-state bundles reference the compatible installation/version. Complete
bundles identify both install and personal files using existing persistence classes.
Restore selection pins explicit bundle IDs; it does not fetch a moving “latest”
again halfway through an operation.

### D2. Old clients must not misinterpret `$HOME`

Adding a schema number alone is insufficient: the inspected code does not show
enforced schema rejection in storage readers. Add rejection before planning,
download and publication. Schema 1 continues to mean the legacy root semantics.

Publish new schema-2 runtime bundles under a distinct provider-relative collection,
`runtime-portable/v1/`, with its own catalog. New clients read both collections.
Legacy clients remain on the existing collection and cannot restore a private
runtime `$HOME` into the outer desktop HOME. This path is a new proposed storage
contract, not a claim about the current repository layout.

Add `collection` to storage identity, cache keys and operation records. Verify
existing catalog traversals do not recursively treat the new collection as legacy.
If any do, correct routing before publication is enabled.

Legacy runtime bundles are inspected and converted **locally into a restore plan**
only when a verified app policy resolves their meaning. Never rewrite historical
encrypted manifests in place. Unknown origin becomes `LEGACY_MAPPING_REQUIRED`.

**Acceptance D:** an old-format backup still restores using legacy semantics;
a schema-2 runtime bundle is invisible to a legacy catalog reader and rejected by
an unsupported direct reader; a supported reader cannot confuse outer/private HOME.

## E. Add the container agent and scoped filesystem implementation

**Files:** new `state-agent/scripts/bootstrap-container.sh`; desktop
`shared_storage/backend.rs`, `docker_adapter.rs`, `agent_runtime.rs`;
agent `lib.rs`, `main.rs`, `rpc_handler.rs`; new
`state-agent/crates/noland-scoped-fs`; workspace manifests/lockfile.

### E1. Agent lifecycle

Use the separate `/opt/noland/storage` layout from section 5. Install a verified
prebuilt binary, root-owned descriptor and independent Supervisor program.
Bootstrap is idempotent by build digest; it must not restart a busy agent during
an operation. Start with `AgentMode::ScopedSnapshot`.

Split recovery into:

1. DB integrity, credential cleanup, operation interruption and scoped journal
   recovery — runs in both modes.
2. `/proc` reconstruction, observer startup and broad discovery — legacy mode only.

Explicit scoped discovery/reconciliation is callable in snapshot mode. No-op
backup decisions must not depend on BPF dirty tracking in this mode.

### E2. Endpoint-aware transport

Change deployment to return:

```rust
struct AgentEndpoint {
    socket: PathBuf,
    request_dir: PathBuf,
    api_version: u64,
    build_digest: String,
    mode: AgentMode,
    capabilities: StorageCapabilities,
}
```

Add endpoint-aware RPC internally and retain a KVM wrapper while migrating callers.
Docker must not use hardcoded `/run/noland` request paths. Use
`RemoteExec::ssh_with_stdin` with a fixed RPC bridge for credential-bearing input;
the existing runtime manager already demonstrates stdin transport.

Keep RPC diagnostics free of raw request/response payloads containing keys.
Use the existing credential handoff consent at the operation boundary; do not add
multiple user confirmations for each internal RPC. Plans can be approved as part
of one backup/restore action.

Bump agent API 18 → 19 in agent and desktop together, with explicit capability
`scoped-storage-v1`. Unsupported version/mode must fail before handoff. Keep
legacy KVM methods functioning on the upgraded agent.

### E2a. Wire requests and operation states

Define request/result structs in `noland-rpc/src/lib.rs`; do not spread ad-hoc JSON
parsing across new handlers. Example restore-plan input:

```json
{
  "app_id": "noland:runtime:11111111-1111-4111-8111-111111111111",
  "collection": "runtime-portable/v1",
  "installation_bundle_id": "22222222-2222-4222-8222-222222222222",
  "personal_bundle_id": "33333333-3333-4333-8333-333333333333",
  "manifest_digests": ["<installation digest>", "<personal digest>"],
  "destination_binding_id": "<agent-validated binding>",
  "conflict_policy": "stop",
  "expected_session_generation": "<UUID>"
}
```

The validated manifest objects accompany those IDs/digests in the typed request.
Root paths are resolved from `destination_binding_id`, not supplied as arbitrary
write destinations. A new binding is planned from a selected app policy first.

Plan result:

```text
plan_id, plan_digest, expires_at, session_generation, agent_boot_id,
runtime_actions[], root_bindings[], required_bytes_by_filesystem[],
file_actions_summary, conflicts[], exclusions[], coverage, blockers[]
```

`AuthorizePlan` binds the native user's selected action to that digest and returns
an in-memory approval handle. `StartScopedBackup/Restore` receives plan ID,
digest, handle, operation UUID and the ephemeral transfer session/key through
stdin. Successful acceptance returns immediately with the operation UUID.
Reuse existing status/progress/cancel RPCs with scoped result fields.

Lease implementation is shared between runtime and storage: a root-controlled
per-app lock directory with readable lock files allows runtime workers to take
shared `flock` leases and the storage controller to take exclusive leases.
Derive filenames from the canonical app-ID digest; neither side may replace the
lock inode. A supervised child inherits its shared lease until exit. During
restore, the fixed registration helper receives the controller-held lease as an
inherited FD and verifies its identity, avoiding a second conflicting acquisition.
The existing runtime `install.lock` is held only briefly for record publication,
never for the whole network transfer.

Backup phases:

```text
QUEUED → VALIDATING → CAPTURING → HASHING → UPLOADING
       → COMMITTING → VERIFYING_COMMIT → COMPLETED
```

Restore phases:

```text
QUEUED → VALIDATING → DOWNLOADING → MATERIALIZING → APPLYING
       → VERIFYING_FILES → REGISTERING → COMMITTING → COMPLETED
```

Failures before mutation become `FAILED`. Failures/cancellation during apply
enter `ROLLING_BACK`; terminal states distinguish `FAILED_ROLLED_BACK`,
`CANCELLED`, `RECOVERY_REQUIRED` and `COMPLETED_WITH_CONFLICTS`.
Client disconnection does not itself turn a remote running job into a failed job.
Map these to existing operation/progress models without changing the meanings of
legacy backup/restore states.

### E3. Share verified handles across snapshot and restore

Put the reusable Linux filesystem primitives in `noland-scoped-fs`, rather than
inside `noland-state-agent`: snapshot/restore crates cannot depend on the agent.
The agent's `storage_scope` module alone constructs app/policy-specific grants.

Proposed primitive interface:

```rust
open_root(candidate, expected_identity) -> VerifiedRoot
open_regular(root, relative) -> OwnedFd
enumerate(root, selected_prefix) -> bounded entry iterator
create_staged_file(root, operation, relative) -> staged file handle
publish(root, staged, relative, expected_destination) -> PublishReceipt
rollback(root, receipt, expected_published_identity) -> RollbackOutcome
```

Initial Docker capability requires working `openat2` beneath/no-magiclink checks.
If the kernel/seccomp denies it, return `SCOPED_FS_UNAVAILABLE`; an audited fallback
is a later implementation, not a conditionally weaker first release.
Validate single-link regular inputs initially; add explicitly allowed internal
symlinks in I for install trees/prefixes. Device and credential exclusions apply
at enumeration, read and restore.

**Acceptance E:** a disposable container starts the agent without BPF/systemd;
explicit roots can be read and staged; changing a parent directory to a symlink
cannot redirect a mutation; desktop services remain healthy during agent restart.

## F. Implement the actual backup algorithm

**Files:** agent `backup.rs`, `reconcile.rs`, `storage_scope.rs`;
`noland-snapshot/src/lib.rs`; new `noland-snapshot/src/scoped.rs`;
state DB migration; existing CAS/pack/storage crates.

Add `run_scoped_backup` as a separate entry point. Extract the existing
hash/chunk/pack/upload/commit tail into reusable helpers; do not duplicate crypto.
It takes an immutable operation plan and verified source set, not global roots.

### F1. Ordered algorithm

1. Acquire per-app mutation ownership and a runtime **exclusive data lease**.
   Runtime launches hold a shared lease for their lifetime. A running app causes
   `APP_RUNNING`; the user can close it and retry. Do not SIGSTOP an application
   and claim its databases are consistent.
2. Enumerate the complete selected file set, even with no observer events.
   Include approved personal paths; add the selected install root in complete mode.
3. Compare with the pinned parent manifest in the same collection and policy
   revision. In initial scoped mode, hash stable captured bytes; do not trust
   mtime/inode-only equality or an empty dirty-event list.
4. Capture each file through an opened descriptor into operation-owned staging,
   comparing source device/inode/size/mtime/ctime before and after. Retry unstable
   files at most twice after the first attempt. Re-enumerate to detect file-set
   changes. Failure produces `SOURCE_CHANGED` and no complete-bundle publication.
5. Classify logical paths using the operation-local map. Preserve destination-
   appropriate executable bits; retain source UID/GID as provenance only.
6. Pass captured regular files to existing FastCDC/CAS/pack/encryption/upload logic.
7. Compute tombstones only after a successful complete enumeration under the same
   policy. A missing mount, failed read or removed policy root is not a deletion.
8. Upload packs, index and manifest; publish through the existing committed catalog
   protocol. Use `VerifyBackupCommit` before reporting verified completion.
9. Release capture/transfer resources and the runtime lease; retain the operation
   result and reusable content-addressed caches.

The shared lease covers launches managed by No Land. Unmanaged external writers
cannot be proven absent by that lease: policies that permit them must report
best-effort coverage or require app-specific quiescence. Never label stable
individual files as a guaranteed application-consistent database snapshot.

### F2. Capacity and progress

Preflight each filesystem using allocated staging bounds, not only source logical
size. Initial bound includes selected source copies, pending chunks/packs and a
configurable reserve. Report the estimate before transfer; handle ENOSPC at every
write because free space can change.

Progress reports separate enumeration files, captured bytes, logical bytes,
uploaded bytes, reused chunks and commit verification. A reused parent is a
successful no-op only **after** scoped enumeration/hash comparison.

**Acceptance F:** modify a save without BPF events and the next backup captures it;
remove a selected file and a verified tombstone appears; inject a read error and
no deletion or completed backup is reported; unchanged captures reuse remote chunks.

## G. Implement restore, conflicts and durable recovery

**Files:** agent `restore.rs`; new `noland-restore/src/scoped.rs`;
`noland-scoped-fs`; state DB `schema.rs`, `store.rs`, `persistence.rs`;
runtime `storage.rs`, `store.rs`.

### G1. Preparation and capacity

The desktop reads/decrypts the selected manifest using local catalog/provider
access and sends it for destination planning. The agent later re-fetches it using
the authorized transfer session and verifies the pinned manifest digest. This
resolves the planning/credential dependency: preview does not secretly mint a
remote transfer session.

Plan every destination entry as `create`, `reuse_identical`, `conflict` or
`excluded`; fail before writes on incompatible runtime, unknown roots, duplicate
destinations or unsupported file types. Download with the existing verified pack
cache. Stage publication on each destination filesystem.

Initial conflict decision: **stop before applying when existing bytes differ**.
The preview offers `keep_destination` or `replace_with_preserved_copy` per conflict
set. Keeping a different destination produces `COMPLETED_WITH_CONFLICTS`, not an
exact-restore result. Restore-and-launch requires an explicit resolved selection.
No timestamp-wins merge for save databases.

For each filesystem calculate:

```text
required = new staged bytes + preserved conflicting bytes
         + active materialization/cache bytes on this filesystem + reserve
```

Count only actual co-resident phases, but start with the conservative full bound.
Never assume all destination roots share a filesystem.

### G2. Apply as a recoverable multi-step transaction

1. Acquire the runtime exclusive data lease and revalidate destination fingerprints.
2. Materialize and hash-check all selected install/personal files.
3. Preserve replaced files in private same-filesystem rollback storage.
4. Journal intent and fsync before each publish; publish via directory handles;
   fsync file/parent and record receipt.
5. Apply installation files before personal overlay files. Apply tombstones only
   for paths tracked as belonging to this app and present in the approved plan.
6. Set ownership to destination UID/GID. Remove setuid/setgid bits and reject
   unsupported capabilities/xattrs rather than importing source privileges.
7. Validate the restored entry point and file inventory.
8. Write the **local** runtime registration with the stable portable app ID and
   new paths. Create shortcuts from the fixed local launch template.
9. Commit the durable receipt, update DB associations, then clean rollback staging.

This is a recoverable transaction, not a claim of atomic multi-filesystem rename.
The exclusive app lease prevents managed launch from observing partial installation.
`READY_TO_LAUNCH` is informational for scoped restore; launch waits for complete
file publication and registration.

### G3. Journal and database additions

Current DB schema is 2. Add a version-3 migration with:

```text
storage_plans(
  plan_id PK, operation_kind, app_id, identity_json, policy_digest,
  manifest_digest, plan_digest, plan_json, created_at, expires_at, state
)
storage_operation_bindings(
  operation_id PK REFERENCES operations,
  plan_id, repository_identity, collection, app_id,
  session_generation, agent_boot_id, state, result_json
)
runtime_app_bindings(
  app_id PK, local_registration_id, binding_version,
  binding_json, mapping_digest, updated_at
)
runtime_app_aliases(
  alias_app_id PK, canonical_app_id, evidence_digest, created_at
)
```

Plans contain no provider session or master key. Approval handles are memory-only,
single-use, bound to the plan digest; proposed preview expiry is 10 minutes.
Expiry limits **start**, not an already accepted operation.

Scoped journal v2 stores root ID, logical relative path, prior/published identity,
rollback artifact ID, step sequence and registration action. Absolute source paths
are diagnostics only. Roots must be re-opened and revalidated during recovery.

On crash: mark operation interrupted, recover file actions idempotently, reconcile
registration, then require fresh transfer authorization for additional cloud work.
If a file has changed since publication, recovery preserves it and reports
`RECOVERY_CONFLICT`; it must not overwrite newer user edits to force rollback.
A failed rollback retains its journal and blocks automatic launch for that app.

### G4. Retry and cancellation

- Same operation ID + same plan digest: return existing state/result.
- Same operation ID + different digest: `OPERATION_ID_CONFLICT`.
- Repeated start must not create a second worker.
- Network loss: remote status remains queryable by operation ID.
- Cancel during download: reap workers, discard private partials, retain verified
  reusable cache.
- Cancel during apply: complete/undo the current journaled step, roll back, then
  report terminal cancellation. Do not release the lease while writes continue.
- Unknown remote completion is `STATUS_UNKNOWN`, not success or confirmed cancel.

**Acceptance G:** kill the agent after each journal boundary, restart, and observe
either the old committed state or the completed new state; a user edit introduced
before recovery survives with a conflict. Source numeric UID is never restored.

## H. Re-register, launch and expose the flow in the application

**Files:** `commands/launch_library.rs`; `services/docker_play.rs`,
`runtime_manager.rs`, `shared_storage/agent_handoff.rs`;
`models/{launch_library,application_bundle}.rs`; `src/lib/types.ts`;
`src/features/launch-library/{LaunchLibraryCard,LaunchLibraryModal}.tsx`;
shared-storage-manager export/sync components.

### H1. Runtime import is registration, not arbitrary execution

Add `noland-runtime storage import --json-stdin` to install a local record from
validated portable metadata and restored destination bindings. Run it as the
desktop UID. It validates entry type/architecture, writes the record atomically,
and returns the registration ID. It does not launch the payload.

Add structured launch status for the worker: requested → started → exited/failed,
including process start identity. Desktop success requires a worker startup
acknowledgment, not merely successful `spawn()`. Keep stream failure distinct from
app failure: a relay failure after restore must not roll back restored saves.

### H2. Orchestration ownership

Use one `InstanceLifecycleService::begin_action` owner across planning/execution.
`docker_play::reserve_play` is a **separate** existing streaming-admission lease,
not that lifecycle reservation. Carry both explicitly where needed.
Extract an internal prepared-play entry point accepting the existing operation
owner; do not bypass stream-admission checks or invoke a public command that
reserves a second lifecycle action.

Sequence:

```text
resolve selected app/bundles
→ verify backend/session
→ plan runtime + restore
→ execute selected runtime setup if required
→ re-plan roots if runtime identity changed
→ restore installation + personal state
→ import local runtime registration
→ verify launch target
→ launch worker and receive startup acknowledgment
→ acquire/transfer stream admission and connect fresh relay
```

Use a new composite job step record so reconnecting the UI cannot resubmit restore
after it has completed. Plan approval and actual runtime setup are part of the
requested Restore & Launch flow. A runtime setup that changes root identities
invalidates the old file-operation plan.

### H3. Concrete UI behavior

Each app row gets structured fields:

```text
source: local | shared_storage | both
runtime_requirement
installation_status: unknown | missing | installed | incompatible
personal_state_status: unknown | available | restored | conflicts
actions: backup_personal, backup_complete, restore, restore_and_launch
action_blockers[]: { code, stage, message }
coverage: policy_scoped | best_effort | incomplete
```

Buttons derive from native capabilities, not merely `backend == Docker`.
Preview shows installation/personal bundle versions, runtime setup, destination
paths, bytes, conflicts and omitted entries. Progress uses explicit phases from
F/G/H. Refresh catalog and local registration only after completion.

Capability failures include `AGENT_SETUP_REQUIRED`, `RUNTIME_UNAVAILABLE`,
`UNSUPPORTED_ARCH`, `APP_RUNNING`, `LEGACY_MAPPING_REQUIRED`, `SOURCE_CHANGED`,
`DESTINATION_CHANGED`, `INSUFFICIENT_SPACE`, `RESTORE_CONFLICT`,
`RECOVERY_CONFLICT`, `SESSION_CHANGED`, `STATUS_UNKNOWN`.
These become actionable messages rather than generic “Docker unsupported”.

**Acceptance H:** from a cloud-only app row, Restore & Launch reconstructs the
app on a fresh target, opens it with its prior save counter, and a subsequent backup
appears in the same app history.

## I. Complete Steam/Proton and link-aware installation portability

**Files:** discovery `steam.rs`, `wine.rs`; agent backup/restore;
core path/persistence policy; scoped filesystem; Docker managed launcher.

### I1. Steam

- Resolve Steam root and every library from the selected session's actual
  installation. Map source library IDs to destination library IDs explicitly.
- Capture the selected game's install directory and required app manifest fields.
  Keep the game ID as `steam:<appid>`.
- Treat `libraryfolders.vdf`, client login/config and running client state as
  machine/account-local; regenerate destination registration.
- Move `remove_steam_appmanifest_before_restore` and final app-manifest publication
  into the scoped journal. No unjournaled removal before transaction creation.
- Require Steam/game quiescence for registration-changing work.
- Launch with the destination Steam launcher. Steam may still require account
  login, ownership verification or download verification.

### I2. Proton/Wine

Record the runner requirement separately from personal data and installation.
Resolve selected `$PROTON_PREFIX:<appid>`/`$WINE_PREFIX:<id>` roots and explicit
save/config policies. Include user-installed prefix content required by the app;
rebuild generated runner files from a compatible pinned runner.

Add internal symlink preservation for qualified install/prefix policies:
validate link targets within the selected logical root set, restore links after
their targets, and never follow them for traversal. Handle common drive mappings
as destination-generated runtime bindings; do not archive `dosdevices/z:` as an
instruction to access `/`. Materialize hardlinked file content as separate files
initially and account for the increased disk requirement.

Perform only reviewed app-specific path/registry migrations. A prefix with unknown
absolute dependencies is `INCOMPATIBLE` or `INCOMPLETE`, not silently rewritten.
Bottles remains a manual optional policy; automatic provisioning stays Steam-only.

**Acceptance I:** a native Steam title and a Proton title each survive the four
backend transfer directions, load their save, update it and produce the next
verified backup; runner incompatibility is caught before application.

## J. Qualification, rollout and exact deliverables

### Test implementation

Add tests with these specific assertions:

| Test/fixture | Required assertion |
| --- | --- |
| `runtime_identity_migration_preserves_history` | Existing UUID/data directory survive upgrade and restore; no history split. |
| `runtime_store_xdg_legacy_conflict` | Both-store ambiguity never selects or merges silently. |
| `private_home_is_scoped_per_app` | Two identical guest paths produce distinct host destinations. |
| `runtime_launch_spec_backend_equivalence` | Both renderers preserve app/home/session bindings and argv. |
| `schema2_not_visible_to_legacy_catalog` | Old catalog enumeration cannot offer a runtime-private bundle. |
| `snapshot_mode_detects_unobserved_write` | Save modification without dirty events is backed up. |
| `scoped_capture_does_not_publish_unstable_tree` | Mutation/read failure cannot yield verified complete status. |
| `restore_revalidates_destination_after_preview` | A post-preview edit blocks replace. |
| `scoped_restore_crash_boundaries` | Every journal failpoint recovers without escaping roots or losing newer edits. |
| `runtime_import_after_restore_is_idempotent` | Lost response/retry creates one registration and shortcut. |
| `launch_waits_for_registration_commit` | Early restore milestone cannot start the application. |
| `steam_manifest_is_transactional` | Failure restores old registration and game data consistently. |
| `account_switch_cancels_scoped_handoff` | Stale account/session cannot start or resume an operation. |

Create `state-agent/crates/noland-testkit/tests/runtime_portability.rs` for synthetic
filesystem round trips and `runtime-agent/tests/storage_portability.rs` for record/
binding/launch contracts. Add Linux-only syscall and crash-injection suites;
macOS unit tests alone cannot qualify Linux filesystem/PRoot behavior.

Verification commands, once the corresponding implementation exists:

```sh
cargo test --locked --manifest-path runtime-contracts/Cargo.toml
cargo test --locked --manifest-path runtime-agent/Cargo.toml
cargo test --locked --manifest-path state-agent/Cargo.toml -p noland-state-core
cargo test --locked --manifest-path state-agent/Cargo.toml -p noland-scoped-fs
cargo test --locked --manifest-path state-agent/Cargo.toml -p noland-snapshot
cargo test --locked --manifest-path state-agent/Cargo.toml -p noland-restore
cargo test --locked --manifest-path state-agent/Cargo.toml -p noland-testkit --test runtime_portability
env TAURI_CONFIG='{"bundle":{"resources":[]}}' cargo test --locked --manifest-path src-tauri/Cargo.toml shared_storage
npx tsc --noEmit
```

Run relevant runtime/launch/lifecycle desktop filters as those tests are added.
Update `runtime_manager.rs::SOURCES` for every new runtime module and its existing
embedded-archive completeness test. Update prebuilt agent packaging/manifests and
the workspace lockfiles in the same changes; local source success is insufficient
if the distributed client still deploys the old agent.

### Live qualification procedure

For each of KVM→KVM, KVM→Docker, Docker→KVM, Docker→Docker:

1. Launch fixture on source; set counter to 17 and config to a known value.
2. Stop it; complete-backup and record app ID, bundle ID and commit verification.
3. Restore onto target with different UID, HOME and XDG paths.
4. Launch; verify counter 17, config and asset hash.
5. Change counter to 18; personal-backup.
6. Restore that personal bundle on source; verify counter 18.
7. Repeat with interrupted upload, interrupted apply and an existing conflicting
   destination save. Save the expected and actual operation states.

Repeat for the qualified real app policies. Check stream/audio and input during
the fixture launch, and verify the provider desktop is not selected accidentally.

### Delivery packages and their visible results

| Package | Units | Concrete result |
| --- | --- | --- |
| 1 | A + B | Existing runtime apps have stable portable identities; a command exports exact installation/data bindings. |
| 2 | C | The same private-rootfs fixture runs on KVM and Docker using the correct session. |
| 3 | D + E | Versioned catalog/manifest routing and a container agent capable of scoped local operations. |
| 4 | F + G | Manual full-install + personal-state round trip works with conflict handling and crash recovery. |
| 5 | H | Restore & Launch is available from the app library with meaningful status/progress. |
| 6 | I + J | Qualified Steam/Proton policies and all four transfer directions pass. |

Only then connect opt-in scheduled/exit backups. Automatic destruction must consume
the existing verified-backup result, including coverage/conflict status, rather
than interpreting an upload process exit as proof of durable state.

**Completion means the end-to-end counter-17 → counter-18 round trip passes on
both backends with the same application history, full installation and correct
runtime launch—not merely that root mappings or RPC structs compile.**

## 11. Decisions fixed by this specification

- Identity: preserve runtime UUID; portable ID `noland:runtime:<UUID>`.
- Runtime roots: per-app maps, never one global private HOME.
- Store migration: retain detected legacy stores; no automatic merge.
- Docker private-runtime engine: explicit PRoot launch spec against the verified
  runtime image; managed Steam keeps its existing launcher.
- Runtime delivery: pinned prebuilt image, shared across backends.
- Manifest: schema 2 + isolated `runtime-portable/v1/` collection for private-root
  bundles; schema 1 remains readable.
- Agent: snapshot-only mode, independent Supervisor service, endpoint-aware API 19.
- Backup: full selected-root enumeration before no-op decisions.
- Restore: conflict-stop default, journaled replacement, destination ownership.
- Launch: after complete restore and registration, with startup acknowledgment.
- Initial fixture: synthetic native app; then AppImage, native Steam and Proton.

Remaining external inputs are the real qualification app IDs, disposable live
targets/repository, and release-artifact hosting. They do not block implementing
the contracts, local fixtures, migrations, filesystem engine or runtime builders.

## 12. Worked example: one full KVM → Docker → KVM transfer

Assume the source app's existing UUID is `11111111-1111-4111-8111-111111111111`,
shortened below to `<uuid>`. Its canonical app ID becomes `noland:runtime:<uuid>`.

**Source KVM, before backup:**

```text
/home/alice/Games/Fixture/bin/fixture
/home/alice/Games/Fixture/assets/level.dat
/home/alice/.local/share/noland-runtime/app-data/<uuid>/.config/fixture/settings.json
/home/alice/.local/share/noland-runtime/app-data/<uuid>/.local/share/fixture/save.json
```

Select `/home/alice/Games/Fixture` as installation root. Capture:

```text
$APP_INSTALL_ROOT:noland:runtime:<uuid>  + bin/fixture
$APP_INSTALL_ROOT:noland:runtime:<uuid>  + assets/level.dat
$XDG_CONFIG_HOME                        + fixture/settings.json
$XDG_DATA_HOME                          + fixture/save.json
```

Manifest metadata says `root_namespace=runtime_private_home`, entry
`bin/fixture`, profile `ubuntu24-x86_64` and the pinned runtime identity.
The four file entries contain hashes/chunks. Personal backup selects the last
two entries; complete backup selects all four.

**Fresh Docker target:** let
`R=/opt/noland/runtime/session/data/noland-runtime` and
`K=sha256("noland:runtime:<uuid>")`.

```text
Installation: R/installations/K/bin/fixture
Asset:        R/installations/K/assets/level.dat
Config:       R/app-data/<uuid>/.config/fixture/settings.json
Save:         R/app-data/<uuid>/.local/share/fixture/save.json
Local record: R/apps/<uuid>.json
Binding:      R/bindings/<uuid>.json
```

The outer desktop XDG config directory is **not** the destination for this
private-runtime app's settings. The runtime presents `R/app-data/<uuid>` as
`/home/runtime` and `R/installations/K` as `/app`. It launches
`/app/bin/fixture`, with the destination display/audio bindings.

After the app changes its save counter from 17 to 18, snapshot-only backup scans
its private roots, detects the changed save, reuses unchanged remote chunks and
publishes a new personal-state bundle under the same canonical app ID.

Restore that bundle onto KVM using the existing local binding, or onto a different
KVM user using a newly constructed binding. The saved counter becomes 18; no
Docker absolute path, numeric UID or runtime registration file is copied into
the KVM session.
