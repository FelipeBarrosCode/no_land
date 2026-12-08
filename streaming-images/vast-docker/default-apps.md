# Managed Docker applications: PRoot Next compatibility

Automatic provisioning installs **Steam only**. It does not add Flathub, download
Bottles or its Flatpak dependencies, run its compatibility probe, or require Bottles
to finish provisioning. Existing Bottles packages and downloads are left untouched.
The manual Bottles compatibility helpers below remain available separately.

## Safety and validation scope

This explicitly authorized rollout trades application isolation for compatibility.
PRoot uses the container filesystem (`-r /`) with the real non-root managed UID;
it is **not a security sandbox** or isolation from that UID's files, credentials,
processes, X11, audio or network. The container/kernel remains the security boundary.
Its bwrap emulation ignores namespace/UID/GID/capability and some synchronization
options; caller-supplied seccomp filters remain. Third-party app fallbacks are not controlled.
No fake-root, `--no-sandbox`, global bwrap replacement, host-policy relaxation,
steamdeps stub, or fallback to root/native execution is introduced.
Sunshine, Xorg, relay, agents, Plasma, audio, D-Bus and the terminal are not wrapped;
only selected apps and their descendants are. Do not launch infrastructure from wrapped apps.
**Rental runtime remains unverified.** Python syntax, TypeScript and whitespace checks passed.
Rust checking is blocked by missing packaged agent resources. No test suites or remote deployment ran.

## Artifact and integration contract

The early pipeline must run `install-proot-next.py` before desktop configure/start.
Reviewed PRoot Next **0.3.11**, source commit `1a771365622d8596bc74406b793572ee8eeaee88`:
- Executable: `/opt/noland/tools/proot-next/proot`; root-owned, `0555`, 7,387,560 bytes.
- SHA256: `e3885742b77e3ebe6cf7fa8919d925fc3d33433b3b7d495a4ba4f0ec7ab6e93f`.
- [Release](https://github.com/selkies-project/proot-next/releases/tag/0.3.11); pin/download safeguards: [proot-next.md](proot-next.md).

`MANAGED_APP_RUNTIME` is embedded in `startup-sunshine-x11.py`; existing Rust
`include_str!`/stdin delivery carries it. **No additional helper include is required.**
Startup publishes root-owned `/opt/noland/runtime/managed-app-runtime.py` and the
private, off-PATH `app-compat/bwrap` symlink to the pinned executable.
Helper conflicts fail closed; future helper versions require explicit migration. Hashed workers are unchanged.
Root provisioning cross-checks the PRoot ownership record against the runtime allocation ID.
First/legacy configure needs `CONTAINER_ID` or caller-supplied `NOLAND_INSTANCE_ID`; without either,
`allocation_identity_required` refuses adoption. The scoped Rust provisioning wrapper always supplies the authorized allocation ID.
The ownership record stays `0600`; user launches verify its root-attested inode/change metadata.

## Exact upstream dispatch evidence

All PRoot links below reference the pinned commit, not a moving branch:
- [`src/main.rs:15–25,37`](https://github.com/selkies-project/proot-next/blob/1a771365622d8596bc74406b793572ee8eeaee88/src/main.rs#L15-L37): basename of `argv[0]` ending in `bwrap` selects `cli::bwrap::parse`; its configuration goes to `launch::run`.
- [`src/exec/nested.rs:67–85`](https://github.com/selkies-project/proot-next/blob/1a771365622d8596bc74406b793572ee8eeaee88/src/exec/nested.rs#L67-L85): an ELF matching the supervisor inode or recognized name is intercepted; `argv[0]`/execution name ending in `bwrap` selects `FrontEnd::Bwrap`.
- [`nested.rs:302–305,337–339`](https://github.com/selkies-project/proot-next/blob/1a771365622d8596bc74406b793572ee8eeaee88/src/exec/nested.rs#L302-L339): that branch calls `cli::bwrap::parse`, composes bindings and creates the nested view. This is real dispatch, not an assumed alias.
- [`install-steam.sh:124,146–148`](https://github.com/selkies-project/proot-next/blob/1a771365622d8596bc74406b793572ee8eeaee88/install-steam.sh#L124-L148): upstream creates `bwrap -> proot`, exports `BWRAP` pointing there, then executes Steam. We do not execute its installer/diversions.
- [Flatpak 1.14.6 `flatpak-utils.c:745–751`](https://github.com/flatpak/flatpak/blob/1.14.6/common/flatpak-utils.c#L745-L751): `flatpak_get_bwrap()` returns `FLATPAK_BWRAP` when set, otherwise `HELPER`.

Thus the **`bwrap` basename matters**; setting either variable to a path named
`proot` alone does not select this dialect. The managed symlink preserves that name.
This proves source-level selection/dispatch, not successful execution on a rental.
[Upstream bwrap limitations](https://github.com/selkies-project/proot-next/blob/1a771365622d8596bc74406b793572ee8eeaee88/docs/content/docs/bwrap.mdx) apply; overlay options are refused.

## Installation and managed environment

Steam supports Ubuntu **Jammy/Noble, native amd64**, enabling i386 with dpkg.
APT uses isolated temporary indexes/sources for HTTPS `archive.ubuntu.com/ubuntu`
and `security.ubuntu.com/ubuntu`, release/updates/security pockets, all four Ubuntu
components, and `signed-by=/usr/share/keyrings/ubuntu-archive-keyring.gpg`.
Unauthenticated/insecure sources are disabled; provider source files are untouched.
It installs `steam-installer` (also `steam:i386` on Jammy), fonts/tools and explicit
amd64/i386 graphics/audio dependencies with `--no-install-recommends --no-remove --no-upgrade`.
Dependency upgrades can still occur; reused dpkg metadata is not independent provenance proof.
Root APT uses a deny-service-start policy; existing policies are never overwritten.
The installer then permanently drops groups/GID/UID to `noland-stream`.
Steam launches `/usr/games/steam`, not provider wrappers; package verification tolerates
only modifications to `steam.desktop`, which is bypassed. No automatic license acceptance.
Matching 32-bit NVIDIA libraries, Steam client downloads and GPU/game operation remain unverified.

The optional manual Bottles helper uses fixed non-root `bottles-install` mode under PRoot/FLATPAK_BWRAP, including dependency extra-data.
It accepts no extra arguments; only the stable Bottles ref from verified Flathub is selected. APT stays native.
Signed remote/key checks remain. [Bottles' Flatpak sandbox claim](https://docs.usebottles.com/getting-started/installation)
**does not apply here**; complete Bottles compatibility remains experimental and unverified.

The helper validates account/manifest/Xauthority/private directory ownership and the
pinned binary. It rebuilds DISPLAY from the manifest (`:190`–`:289`), managed HOME/XDG,
Xauthority and PulseAudio settings; inherited provider `:0`, VGL, loader/proxy hooks are discarded.
Only a supported Unix session bus with matching peer UID is retained; no process environments
are scraped. `BWRAP`/`FLATPAK_BWRAP` are scoped to managed apps, not global service settings.

## Launchers and supported subset

Provisioning publishes `noland-proot-steam.desktop`; the optional manual Bottles
helper can publish `noland-proot-bottles.desktop`. Both use
`session/data/applications` and the enabled, literal configured Desktop path under the managed home.
Missing/conflicting/unsafe launchers are not installed-ready; existing different files are preserved.
Generic scans cover top-level regular entries in `/usr/{local/share,share}/applications`
and `session/{data,.local/share}/applications`, at most 4096 entries/directory and 256 KiB/file.
Byte-exact legacy managed Steam/Bottles shortcuts and native system overrides are backed up and migrated at the same desktop ID;
other entries stay create-only, with separate user companions. User edits/unsupported entries remain untouched.
Exec uses a conservative Desktop Entry grammar, never shell parsing: simple arguments,
whole double quotes without escapes, standalone `%f/%F/%u/%U/%i/%c/%k/%%`, at most one file/URL code.
Only bare leading `vglrun` is stripped. Actions must pass too. Unsupported entries remain unchanged:
DBus/KDE activation, terminal/UID substitution, complex wrappers/escapes/field codes,
shell/interpreter/env wrappers, generic Flatpak exports, recursive directories and unsafe files.
Executable slots—not document arguments—exclude utilities/agents. Publication uses no-follow descriptors;
legacy replacement rechecks inode/bytes and preserves backups, but is not CAS against malicious same-UID races.
Stale create-only overlays after package changes/removal require explicit review/retirement.
Refresh runs at provisioning and every 30 seconds via native KDE autostart (next login for
existing sessions); scans are bounded to 10 seconds, cache refresh to 8. Busy watchers retry; one-shot refresh waits up to 3 seconds.
Immediate refresh, **from the managed desktop terminal, not root**:
`/usr/bin/python3 -I -B /opt/noland/runtime/managed-app-runtime.py refresh`.

## Readiness, bounds and recovery

After `StartSunshine`, invoke `install-default-apps.py` through `python3 -I -B - NONCE`;
outer wrapper: `timeout --kill-after=5s 1500s`. Nonce: `[A-Za-z0-9_-]{1,128}`.
Require exit zero and exactly one `NOLAND_DEFAULT_APPS_V1 NONCE started` record;
missing/duplicate records or termination are failure. Other results use a fixed reason token.
Automatic success requires Steam package checks, its managed launcher, menu refresh and a bounded PRoot probe:
- Non-root pinned `proot -r / ... /usr/bin/true`: 8 seconds, outer wait 12.
- The optional manual Bottles helper (not provisioning) runs `flatpak run --user --command=true com.usebottles.bottles//stable` through PRoot:
  35 seconds, outer wait 40; temporary private D-Bus session if no validated bus exists.
Failure is `proot_probe_failed`/`bottles_compatibility_failed`, not a sandbox-disabling retry.
Passing probes does not establish Steam/Bottles UI, portals, Wine/Proton, GPU, games or streaming readiness.
APT update/install: 120/450 seconds; total installer: 1440; SSH: 1530.
The optional manual Bottles helper has its own 580-second install bound.
Captured child output is limited to 64 KiB/command; probes discard output; group cleanup allows 2 seconds.
Kernel-uninterruptible processes cannot have a hard wall-clock guarantee.
The installer holds `startup.lock`; root-only `default-apps/last-status.log` records fixed statuses.
Stdout is authoritative if validation failed before log initialization. `packages_installed` is not ready.
Automatic provisioning no longer emits `partial_failure`; Steam failures retain their specific reason.
Failure pauses provisioning without destroying the rental or stopping existing streaming services.
Resume revalidates; packages/i386/user data/old Flatpaks are retained. Interrupted dpkg/policy locks,
helper conflicts and stale launchers need operator review, not forced deletion or weakened safeguards.
Shared Storage backup/restore and the portable Runtime's Bubblewrap execution are not adapted by this change; their agents remain native.
