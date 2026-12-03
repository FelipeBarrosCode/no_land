# Default Steam + Bottles stage

`install-default-apps.py` is a separate, allocation-authorized provisioning stage.
It installs the stable Flathub apps `com.valvesoftware.Steam` and
`com.usebottles.bottles`. It does not configure or restart the desktop, change the
account's nologin shell, alter Docker/host policy, or modify streaming readiness.
The caller must already have explicit authorization for this managed allocation
and these default downloads. Expect substantial network traffic and disk use for
apps and runtimes; this is not a small bootstrap package operation.

## Integration contract

The Docker provisioning backend embeds `install-default-apps.py` with
`include_str!` and runs the tracked `InstallDefaultApps` stage immediately after
`StartSunshine`, before `StartRelay` and `PairMoonlight`. Container preparation
supplies `/usr/bin/flatpak`; desktop configuration and Sunshine startup must
succeed first. The existing job authorization checks and pinned, container-scoped
SSH apply. The backend passes the nonce as `$1` and delivers the embedded source
through a quoted heredoc:

```sh
timeout --kill-after=5s 1500s python3 -I -B - "$1" <<'NOLAND_DEFAULT_APPS_PY'
# Embedded install-default-apps.py source
NOLAND_DEFAULT_APPS_PY
```

Run as root in the authorized container, not on the host. `NONCE` must match
`[A-Za-z0-9_-]{1,128}`. There are no other arguments or configurable remotes.
The stage runs after the configure/start lock is released, not from inside that
lock. A concurrent configure/start/install returns
`busy` without waiting. The installer holds the existing `startup.lock` for its
whole operation, so do not schedule desktop control/provisioning concurrently.

Exactly one stdout line is emitted on normal completion or handled failure:

```text
NOLAND_DEFAULT_APPS_V1 NONCE started
NOLAND_DEFAULT_APPS_V1 NONCE REASON
```

Exit code is 0 only for `started`, otherwise 1. The backend requires exactly one
line matching the protocol version and current nonce, with the exact `started`
status and exit code 0 for success. Duplicate matching records fail, even if both
say `started`. Invalid nonces are replaced
with literal `invalid` in the response. A missing line, transport failure, or
external termination is failure, never implicit success.

`started` means both stable refs were installed successfully, subsequently
verified using `flatpak info --user` (exact ref and `flathub` origin), and launcher
publication completed or existing entries were preserved. **It does not mean
that either app launched, that bwrap works, or that streaming is ready.** Existing
user launchers may deliberately differ from the managed launch command.

Aggregate failure reasons:

- `partial_failure`: one app completed and one did not.
- `namespace_blocked`: no app completed and an install emitted a recognized bwrap
  namespace-denial diagnostic. No broad inference from unrelated permission errors.
- `install_failed`: neither completed, without a recognized namespace diagnostic.
- Setup/protocol reasons: `invalid_nonce`, `invalid_arguments`, `root_required`,
  `managed_runtime_required`, `account_changed`, `unsafe_path`, `busy`,
  `flatpak_missing`, `unsupported_arch`, `remote_download_failed`, `remote_conflict`,
  `remote_add_failed`, `command_timeout`, `output_limit`, `total_timeout`,
  `installer_error`.

Root-owned, mode-0600 `/opt/noland/runtime/default-apps/last-status.log` contains
only fixed status records for the latest attempt that reached log initialization.
Earlier validation failures do not overwrite an older log; stdout is authoritative
for the current attempt. Per-app records use `steam` / `bottles` and may report
`installed`, `install_failed`, `namespace_blocked`, `verification_failed`,
`command_timeout`, `output_limit`, `total_timeout`, `remote_conflict`, `unsafe_path`,
or `app_error`. Preserved launchers get app-ID `launcher_preserved` records.
The final `result` record matches stdout. There is no raw Flatpak output, nonce,
manifest token, environment dump, or exception text in the log.

Both apps are attempted after remote setup, even if one package install fails.
Partial installations/downloads are retained for a retry, not removed or rolled
back. Global setup failure prevents both attempts. An installation failure is
shown explicitly at `InstallDefaultApps` and pauses provisioning (the job becomes
`failed`) before relay startup and pairing. Existing desktop and Sunshine services
are retained; failure does not destroy the rental or roll back installed apps.
Explicit Resume revalidates all stages, including default apps, before continuing.
Older v1 journals remain readable, but prior completion is not treated as proof
that the default apps were installed.

This is a required provisioning step, not a streaming-qualification check: success
does not establish app launchability, decoded video, or delivered input, and failure
does not declare the existing streaming services unhealthy.

## Time and output bounds

- Each app installation: at most **580 seconds**, including pipe draining.
- Remote add: at most **60 seconds**; each verification command: **30 seconds**.
- Official repository-description HTTPS request: **20-second socket timeout**,
  additionally covered by the global deadline.
- Installer: **1440-second deadline** with a real-time alarm; subprocess group
  termination/reaping has up to 2 seconds of cleanup. Each subprocess is bounded
  below 600 seconds.
- Remote wrapper: **1500 seconds**, with `--kill-after=5s` escalation.
- Backend SSH stage: **1530 seconds** (`DEFAULT_APPS_TIMEOUT`), allowing time beyond
  the remote wrapper deadline. These are the actual wired values, not a suggested
  transport timeout. As with any userspace deadline, a kernel-uninterruptible
  process cannot be given an absolute wall-clock guarantee.
- stdout and stderr are drained together into at most **64 KiB per command**;
  excess output fails the command instead of allowing unbounded memory/disk use.
  Raw output is inspected in memory only, then discarded. Child process groups are
  killed on timeout/output overflow. No command uses a shell.

No bwrap preflight blocks package installation. A rental may allow downloading and
installing refs but prohibit launching their sandboxes. This stage does not test
launchability and never uses sandbox-disabling flags or changes namespace policy.

## Trust and filesystem boundaries

The installer requires the existing root-owned managed manifest, checks its
backend/desktop, display, token/digest format, UID/GID and home against passwd,
and requires a non-root `noland-stream` with its nologin shell. This is a manifest
ownership/identity check, not a duplicate of the desktop worker/hardware digest
recomputation in startup control. It assumes successful desktop configuration.
Root runtime ancestors, the existing lock, private session directories, and the
root-only log are checked without following symlinks. The log is opened and
validated before truncation; hard-linked files are rejected.

After opening the log and taking the lock, the process permanently clears
supplementary groups and drops GID/UID to `noland-stream`. All Flatpak commands,
network access and session file writes occur without root privileges. The process
environment is replaced with a small fixed allowlist: no inherited credentials,
proxies, Python/loader hooks or session bus. No login shell, sudo or su is used.
The custom paths match startup:

| Setting | Path |
| --- | --- |
| `HOME` | `/opt/noland/runtime/session` |
| `XDG_CONFIG_HOME` | `/opt/noland/runtime/session/config` |
| `XDG_DATA_HOME` | `/opt/noland/runtime/session/data` |
| `XDG_CACHE_HOME` | `/opt/noland/runtime/session/cache` |
| `XDG_RUNTIME_DIR` | `/opt/noland/runtime/session/run` |

All operations explicitly use Flatpak's user installation. The only configured
remote permitted in that installation is `flathub`; additional remotes cause a
closed failure rather than being deleted or silently used. The official HTTPS
`https://flathub.org/repo/flathub.flatpakrepo` supplies the key and remote definition.
Redirects are restricted to that URL and its official `dl.flathub.org` counterpart.
The repository URL must be `https://dl.flathub.org/repo/`, both GPG verification
settings must be true, and conflicting filters/authenticator/content URL settings
are rejected. No GPG-disabling option is used.

The existing remote's primary/subkey fingerprint set must match the official
repository description, using isolated bounded `gpg --show-keys` calls. Preparation
supplies GPG. This accepts serialization changes made by OSTree's key import but
rejects extra keys. Key rotation, disabled remotes, alternate URLs, extra remotes,
and custom filters require operator review. The installer never repairs
or overwrites these conflicts. A new remote is created with `remote-add --from`
using the official HTTPS URL, then checked against the independently fetched key
before any package install. Existing apps are not forcibly reinstalled or upgraded.

Managed launchers are create-only at:

- `session/Desktop/<app-id>.desktop` (the managed default Desktop directory)
- `session/data/applications/<app-id>.desktop`

They explicitly set the custom HOME/XDG paths before `flatpak run --user`, while
inheriting the interactive desktop's display, audio and session-bus environment.
No application is launched during installation. Parent directories are opened
component-by-component with no-follow directory descriptors; publication uses
exclusive no-follow file creation. Existing files or symlinks at launcher names
are left unchanged. A user-customized desktop-directory location is not rewritten
or parsed as shell code; shortcuts go to the managed default `Desktop` directory.
No desktop cache rebuild or restart is required by this stage.

The session user is not a trust boundary from itself: it can change its own
Flatpak configuration or launcher content. Flatpak's own internal file operations
run as that UID, not root; this script does not claim to constrain a malicious
same-UID process's concurrent edits to Flatpak internals. Do not run concurrent
user package-management operations during provisioning.

## Validation scope

This change is intended for syntax-only local validation. No Docker, test suite,
remote installer invocation, downloads, sandbox diagnostic, or app launch is part
of local validation. End-to-end installation and app launchability must be checked
separately on an explicitly authorized allocation.
