# Early PRoot Next provisioning (Docker rentals)

`install-proot-next.py` installs the reviewed x86_64 PRoot Next executable at:

```text
/opt/noland/tools/proot-next/proot
```

This is an **installation-only prerequisite**, not an app launcher, namespace
probe, sandbox replacement, or streaming-readiness check. It does not execute
PRoot, even for `--version`. No existing `/usr/local/bin/proot`, `bwrap`, parent
image binary, or executable found through `PATH` is adopted or overwritten.

## Reviewed artifact provenance

Read-only upstream research on 2026-12-04 identified the official repository as
[selkies-project/proot-next](https://github.com/selkies-project/proot-next), not
classic C PRoot or an unofficial binary distribution.

| Property | Pin |
| --- | --- |
| Version / release tag | `0.3.11` (no `v` prefix) |
| Source commit | `1a771365622d8596bc74406b793572ee8eeaee88` |
| Release ID | `466068865` |
| Binary asset ID | `821523799` |
| Asset | `proot-x86_64` |
| Build target | `x86_64-unknown-linux-musl` |
| Exact bytes | `7387560` |
| SHA256 | `e3885742b77e3ebe6cf7fa8919d925fc3d33433b3b7d495a4ba4f0ec7ab6e93f` |

Exact pinned download URL:

```text
https://github.com/selkies-project/proot-next/releases/download/0.3.11/proot-x86_64
```

Evidence:

- [Release metadata](https://api.github.com/repos/selkies-project/proot-next/releases/tags/0.3.11)
  supplies that binary asset's size, URL and `sha256:` digest.
- [Official checksum file](https://github.com/selkies-project/proot-next/releases/download/0.3.11/proot-x86_64.sha256)
  was fetched and contains exactly the same binary digest and `proot-x86_64`
  filename. This is the binary digest, **not** the checksum file's own digest.
- [Tag reference](https://api.github.com/repos/selkies-project/proot-next/git/ref/tags/0.3.11)
  resolves to the source commit above.
- [Pinned Cargo.toml](https://github.com/selkies-project/proot-next/blob/1a771365622d8596bc74406b793572ee8eeaee88/Cargo.toml)
  declares `proot-next` version `0.3.11`, the `proot` executable, MPL-2.0, and
  Rust seccomp user notification plus a thin ptrace layer. This matches the
  user-reported remote `/usr/local/bin/proot` version description; it does **not**
  establish the provenance or hash of that remote file.
- [Pinned release workflow](https://github.com/selkies-project/proot-next/blob/1a771365622d8596bc74406b793572ee8eeaee88/.github/workflows/release.yml)
  checks the tag against the crate version and calls the
  [build workflow](https://github.com/selkies-project/proot-next/blob/1a771365622d8596bc74406b793572ee8eeaee88/.github/workflows/build.yml),
  which builds static musl binaries and publishes `sha256sum` sidecars.

The trust anchor is the reviewed official GitHub release over HTTPS plus the
checksum pinned in this source. The metadata and sidecar are from the same
publisher, not independent signatures or a reproducible-build attestation.
GitHub reports this release as **not immutable**; a replaced asset must still
match the hardcoded digest and size or installation fails closed. No `latest`,
network-supplied checksum, environment override, source build, mirror, or distro
PRoot fallback is allowed. Updating the pin requires a new source review.

An official aarch64 asset exists, but this installer intentionally supports
**Linux x86_64 only**. Every other architecture, including aarch64, returns
`unsupported_arch` before downloads or filesystem changes. Adding another target
requires reviewing and pinning its artifact and its runtime integration.

## Pipeline placement and exact invocation

The caller must already have authorized the allocation and established the
rental's pinned SSH host identity. Run after `WaitForSsh` and successful
`PrepareContainer` (native tools/Python and working system HTTPS CA trust), and
**before `PrepareNvidia`**. The desktop account and runtime need not exist yet.
No extra APT install, host repair, driver change, or reboot is performed here.

Send the checked-in Python file bytes on the existing authorized, pinned SSH
command's stdin, with this remote command (replace the angle-bracket argument
with the canonical positive decimal allocation ID, not a nonce):

```text
python3 -I -B - <instance-id>
```

Equivalently, when already inside that authorized container with the script
available, the stdin contract is:

```text
python3 -I -B - <instance-id> < install-proot-next.py
```

The first `<instance-id>` is notation, not shell redirection; the second `<`
is the actual redirection operator. The managed caller should pipe the script
bytes rather than rely on an uploaded script path. `-I` and `-B` are required.
Root is required **inside the container**, without `sudo`. No remote command was
run as part of implementing these files.

Successful exit status is `0` and stdout is exactly one line:

```text
NOLAND_DOCKER_SETUP_V1 <instance-id> proot_next_ready
```

On failure, exit status is `1` and the last field is a fixed failure token. An
invalid argument uses `-` as the instance field and `invalid_arguments`, so
untrusted argument text cannot inject protocol lines. The caller must require
successful exit **and exactly one matching success line**, reject duplicate or
missing results, retain the existing SSH host pin, and bound both output streams
(e.g. the existing 4096-byte limit). Allow a 150-second SSH deadline around the
installer's 120-second process deadline. Missing output after termination is
failure, never readiness.

**Integration is not wired by this two-file change.** In
`src-tauri/src/services/docker_provisioning.rs`, `parse_setup_result` currently
accepts `NOLAND_DOCKER_SETUP_V1 <nonce> pass`; `run_scoped_step` accepts a nonce
and normally requires `started`. Neither accepts this new instance-ID
`proot_next_ready` contract. A subsequent pipeline change must add the step at
the location above, pipe stdin, and parse this exact contract separately. Do
not feed it to the old parsers, pretend the instance ID is their nonce, or
translate arbitrary output into success. Instance IDs are correlation/scope
checks, not authentication or replay-resistant nonces; the authorized pinned SSH
invocation supplies the trust boundary.

## Filesystem and scope safeguards

- Requires real/effective UID 0, a `/.dockerenv` or `/run/.containerenv` marker,
  and an exact `CONTAINER_ID` match when that environment variable is set.
  Container markers are a guardrail, not proof of rental identity; the caller
  still verifies the allocation and SSH endpoint. No remote resources are created
  by this development task.
- Pins every managed directory component through directory file descriptors
  with `O_NOFOLLOW`, checks root ownership and rejects group/world write access,
  including `/`, `/opt`, and `/opt/noland`. Shared executable ancestors must
  already allow public traversal. Only newly created directories get normalized
  to root:root `0755`; existing policies are never loosened.
- If `/opt/noland/runtime` exists, requires its existing `startup.lock` and
  `manifest.json`, takes the lock non-blockingly, and checks a bounded root-owned,
  regular, non-group/world-writable manifest. As in
  `startup-sunshine-x11.py`, its UID/GID must match `noland-stream` and its home
  must be `/opt/noland/runtime/session`; the non-root account must also have a
  nologin shell. Symlinks, special files, unsafe permissions and incomplete
  runtimes fail closed, except the recognized preprovision state containing only
  a safe `startup.lock` and no desktop account, which can resume after hardware
  validation fails. No runtime files, account, credentials, pairing data,
  services, or desktop settings are modified.
- Legacy Sunshine manifests may lack an instance-ID field. The installer does not
  invent one; when `instance_id` is present, it must match. Desktop setup separately
  records the caller's authorized allocation ID after checking the tool ownership record.
  The installer's own root-owned `0600` `manifest.json` records schema `1`,
  `managed_by: noland-proot-next`, and the exact string `instance_id`. A different
  rental or unrecognized record is refused. This record establishes ownership,
  **not artifact trust**: it cannot supply a trusted checksum or download URL.
- `/opt/noland/tools/.proot-next.lock` serializes installer calls without
  deleting/replacing a lock inode. Busy desktop or installer locks return `busy`.
- The installed executable is a root:root, single-link regular file with mode
  `0555`: no write bits, set-ID bits, capabilities added, or global PATH changes.
  Every rerun reads bounded bytes and compares the hardcoded size/SHA256 before
  reporting readiness. Correct bytes are reused without a network call.

## Downloads, atomic updates and recovery

Network access is a credential-free HTTPS GET to the pinned GitHub URL and its
GitHub release CDN (`release-assets.githubusercontent.com`). Redirects are
restricted to HTTPS on those reviewed destinations, at most three hops; HTTP,
URL credentials and other hosts are rejected. Inherited proxies, credentials
and custom CA environment settings are discarded, TLS verification stays on,
and signed redirect URLs/raw exception text are never printed.

The response is bounded to the exact 7,387,560-byte artifact plus one overflow
byte, with 15-second network-operation timeouts, a 90-second download loop
deadline (an in-flight read may consume its timeout), and a 120-second total
process alarm including DNS/download/filesystem work. SHA256, exact size and
ELF64 little-endian x86_64 identity are checked **before** executable permissions
or publication. Failure never falls back to an unofficial or preinstalled binary.

For a first install, a private random sibling directory holds the completed
binary and ownership manifest. Files and directory are fsynced, then the whole
directory is renamed into place. An already-existing unmanaged/incomplete target
is refused rather than adopted. For an update in a recognized installation:

1. Read the existing safe `0555` binary without executing it (maximum 16 MiB).
2. Download and verify the new pinned bytes before changing the active file.
3. Preserve the old bytes as a root-owned, non-executable `0400`
   `proot.backup-<old-sha256>` using no-clobber publication and fsync. Existing
   backups must match their bytes and safe metadata; they are never overwritten.
4. Write and fsync a private staged executable, set root:root `0555`, and atomically
   replace `proot`. The allocation-ownership manifest does not change, avoiding
   a binary/manifest two-file commit problem. Artifact provenance is the reviewed
   source pin above, not a mutable manifest version field.

Before replacement, any download/verification/backup/staging failure leaves the
old active binary untouched. Across the atomic commit, readers see either the
complete old or complete verified new binary, never a partial executable. If
interrupted or an fsync fails after rename, the verified new binary may already
be active even though no success was reported; the old backup is retained.
Resume revalidates the active bytes. There is no automatic downgrade or execution
of backup bytes. This preserves recovery state without trusting an arbitrary old
binary as an installer input.

Catchable failures clean up this invocation's temporary files. SIGKILL, power
loss or filesystem errors may leave private staging files; they are never used
for readiness or automatically swept on a later run. A crash during backup
hard-link publication can leave a second temporary link, which is refused on
resume until operator review. Do not delete the managed active file, ownership
manifest, backups, or runtime state to bypass a refusal. Backups have no automatic
retention/deletion policy; changing a pin can consume another binary's worth of
disk space. Root-owned ancestry protects against unprivileged modification, not
against another malicious root administrator or a compromised kernel/filesystem.

Failure tokens include:

| Result | Meaning / next action |
| --- | --- |
| `invalid_arguments`, `isolated_python_required` | Repair the caller invocation; require `-I -B` and one positive u64 decimal ID. |
| `root_required`, `invalid_scope`, `wrong_rental` | Reconfirm authorized container identity and root SSH account; no escalation. |
| `unsupported_arch`, `artifact_unverified` | No reviewed usable pin for this invocation; do not substitute another binary. |
| `unsafe_path`, `manifest_invalid`, `managed_runtime_required`, `account_changed`, `existing_install_conflict` | Review ownership, permissions, record/account consistency or incomplete installation; do not relax safeguards. |
| `busy` | Another managed operation owns a lock; retry after it finishes. |
| `download_failed`, `artifact_mismatch`, `size_limit` | Check HTTPS/CA access or reviewed artifact provenance; never accept a new checksum automatically. |
| `backup_conflict` | Review the retained backup; it was not replaced. |
| `total_timeout`, `interrupted` | Deadline or signal reached; resume revalidates, without treating missing success as readiness. |
| `install_failed`, `installer_error` | Filesystem/OS or internal failure; inspect disk space and safe paths. Raw exception data is suppressed. |

## Namespace compatibility is not a security boundary

The [pinned upstream README](https://github.com/selkies-project/proot-next/blob/1a771365622d8596bc74406b793572ee8eeaee88/README.md)
explains that PRoot Next translates filesystem-related syscalls in userspace
using seccomp user notifications and a thin ptrace layer (with a notification
fallback for some ptrace-denied environments). It can provide a filesystem view
for selected desktop applications where kernel user/mount namespaces are
unavailable. **It does not enable kernel namespaces, grant privileges, or provide
the security boundary of a real namespace sandbox.** Upstream explicitly warns
that it is not a boundary against a hostile guest; permissions remain those of
the user running it.

Installing these bytes does not prove that Steam, Bottles, Flatpak, Chromium, or
pressure-vessel can run on a particular rental. It does not silently replace
Flatpak/bubblewrap protections. No `bwrap` alias, `BWRAP` override, app-wrapper
edit, fake-root flag (`-0`/`-S`), `--no-sandbox`, `sudo`, host sysctl, capability,
AppArmor or seccomp-policy relaxation is introduced. Existing namespace-denied
app behavior remains fail-closed until a separately reviewed integration exists.

A later bounded runtime probe must use the dedicated **non-root** desktop account,
its validated private home/cache/runtime directories, a clean environment and the
absolute managed executable path. It must report compatibility separately from
installation readiness and streaming readiness; it must not fall back to running
the application as root or disabling its sandbox on failure.

## Validation of this change

Only in-memory Python syntax compilation is intended for local validation;
never execute the installer locally. No Docker, test suites, build, remote
mutation, artifact execution, or resource creation is needed. Upstream research
reads GitHub metadata, source and the checksum sidecar; it does not authenticate
the previously installed remote binary. The installer verifies actual artifact
bytes on its eventual authorized invocation.
