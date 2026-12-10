# Pinned local Docker provisioning and desktop relay artifacts

Release CI builds the Docker artifacts on native Ubuntu 24.04 x86-64 and ARM64
runners. It bundles both sets of Sunshine, relay and PRoot artifacts with the
desktop. The existing remote-agent CI job supplies state-agent archives for
both architectures. The desktop build verifies the Docker build outputs and
embeds their checksums.

Provision checks the scoped rental's `uname -m` and `dpkg --print-architecture`
over SSH, then validates the corresponding local artifacts before configuring
the rental. The x86-64 private application runtime uses the precompiled runtime
companion and PRoot audit binary from CI; its Ubuntu userspace is still prepared
on the rental. ARM64 provisions the managed desktop, native PRoot, Shared
Storage and streaming, but skips Steam and the x86-64 portable app profile.
Cloudflare TURN and the native desktop relay remain separate from selecting
the remote CPU architecture.

The compiled snapshot pins described below are also used for the tracked
development fallback and the existing desktop relay snapshots. To stage CI
outputs locally, use `scripts/ci/build-docker-artifacts.sh` on matching Linux
hosts and place both output directories under `bundled/` before building the
desktop. Prepare the remote-agent resources separately.

`src-tauri/src/services/docker_provisioning_artifacts.rs` owns the approved local
snapshot descriptors for **rental installation** and the **Linux x86-64 desktop
relay** used by Provision and Play. Resolution happens in Rust, not in an npm
wrapper or shell profile. No download, build, directory scan,
`PATH` lookup, or automatically trusted adjacent checksum file is involved.
Nothing is uploaded until the existing Provision workflow authorizes installation.

## Resolution order (independently for each artifact read)

The tracked development fallback uses Linux artifact descriptors regardless of desktop OS.
The native desktop relay loader shares the resolver through `read_desktop_relay()`:
complete explicit env pairs are supported on every platform, but default lookup
uses separate compiled descriptors for **Linux x86-64** and **macOS Apple Silicon**.
The native override pair is `NOLAND_DESKTOP_RELAY_ARTIFACT` /
`NOLAND_DESKTOP_RELAY_SHA256`; Linux rental overrides never select the desktop
executable. The native file's OS/architecture is validated before execution.

1. **Explicit environment override:** both variables in the pair below must be
   present. A partial pair, empty path, invalid pin, missing/unreadable file,
   non-regular file, size violation, or checksum mismatch fails; it never falls
   back to a default. Pins accept upper/lowercase hex but must be exactly 64
   ASCII hex characters without whitespace. Relative override paths retain
   their existing process-working-directory semantics; prefer absolute paths.
2. **Debug builds only:** the compile-time `CARGO_MANIFEST_DIR` plus
   `target/host-dev-tools/streaming-artifacts/<filename>`. This is the existing
   ignored host-tool directory, independent of launch cwd and `CARGO_TARGET_DIR`.
   If absent, debug builds also check the tracked
   `streaming-images/vast-docker/artifacts/linux-x86_64/<filename>` directory.
   Linux rental artifacts are included there; native macOS uses `macos-aarch64`.
   No manual staging or environment
   variables are required; both locations enforce the compiled checksum.
3. **Packaged resources:**
   `<Tauri resource directory>/streaming-artifacts/linux-x86_64/<filename>`.
   `main.rs` already publishes Tauri's platform-specific resource directory as
   `NOLAND_TAURI_RESOURCE_DIR`; no new launcher configuration is required.

Only a missing default candidate allows trying the next location. An existing
invalid/unreadable candidate fails closed. Release binaries never consult the
compile-time development tree. If the required files are not shipped, resolution
fails with the searched paths and override instructions; it does not imply that
release provisioning is supported.

| Artifact | Filename | Override path | Override SHA-256 |
| --- | --- | --- | --- |
| Patched Sunshine | `noland-sunshine-x11-fixed.deb` | `NOLAND_DOCKER_SUNSHINE_DEB` | `NOLAND_DOCKER_SUNSHINE_SHA256` |
| Rental relay / Linux x86-64 desktop relay | `noland-docker-relay-diagnostics` | `NOLAND_DOCKER_RELAY_ARTIFACT` | `NOLAND_DOCKER_RELAY_SHA256` |
| Apple Silicon desktop relay | `macos-aarch64/noland-docker-relay` | `NOLAND_DESKTOP_RELAY_ARTIFACT` | `NOLAND_DESKTOP_RELAY_SHA256` |

## Prepared Sunshine package

The approved Sunshine snapshot is an `amd64` Debian package, version
`2026.516.143833+noland.2` (12,600,258 bytes). It targets **Ubuntu 24.04-compatible
userspace**, not every x86-64 distribution: dependencies include `libc6 >= 2.38`,
Ubuntu t64 library names, and `libicu74`. Stock Ubuntu 22.04 and 32-bit x86 are not
supported by these bytes. Rental NVIDIA driver/runtime access is still required.
Docker provisioning checks the rental's architecture and glibc before uploading these
components. The common remote agents use the Ubuntu 22.04 (glibc 2.35) build
for both KVM and Docker. KVM provisioning checks the chosen agent bundle with
the rental's own loader before replacing installed binaries.

The approved package, relay binary, `SHA256SUMS` and README are tracked under
`streaming-images/vast-docker/artifacts/linux-x86_64/`. An optional local handoff
copy is at `dist/sunshine/noland-sunshine-x11-fixed.deb`; that output stays ignored.
Debug builds resolve both tracked artifacts directly if the corresponding original
`src-tauri/target/host-dev-tools/streaming-artifacts` copy is absent. No environment
override or copy is needed on a fresh checkout. The ignored `dist` handoff directory
is not searched. These copies reuse the approved builds rather than compiling new ones.

Provision uploads the verified package, checks its length/SHA-256 and `amd64`
metadata remotely, then uses APT to install it and its runtime dependencies.
There are no package maintainer hooks; subsequent managed provisioning stages
configure/start Sunshine. **The rental does not compile Sunshine** and does not
need a C++ compiler, CUDA toolkit or npm for this install. PRoot Next and the QUIC
relay remain separate provisioning artifacts/stages. Local archive validation is
not proof of successful installation or GPU streaming on a new rental.

The accompanying `noland-docker-relay-diagnostics` is the approved 5,670,432-byte
Linux x86-64 ELF binary. Its highest required GLIBC symbol version is 2.34; it
requires the glibc loader, libc, libm and libgcc_s, not Alpine/musl. Provision
uploads and installs it at `/opt/noland/docker-relay/noland-docker-relay` without
compiling Rust on the rental. Its filename and compiled checksum pin are unchanged.
The copy was checked for architecture, dependencies and checksum, not exercised
against a live rental. It is also usable as the desktop relay only on Linux x86-64.

The project-owned snapshot pins are:

```text
768dbe41b0df63aedcec9d6501d039bb6863d6eab5ffeb6bf0f678f30dc25f39  noland-sunshine-x11-fixed.deb
66ea89e10a7d1385e49aabca7833be711d32eb7ae0cf67a4c4a3f8f1e6d9143d  noland-docker-relay-diagnostics
```

Each file must be regular, nonempty, and at most 128 MiB. The resolver hashes the
bounded bytes it returns; SSH uploads those same bytes, not a reopened pathname.
For desktop execution, `artifact()` retains its `verify_artifact` check and writes
those verified bytes into the existing exclusive private executable file (0700
inside a 0700 directory on Unix). Only that private pathname is executed; the
source file is not reopened. Existing verification tests are preserved.
The existing remote installer also verifies the upload. These pins identify
specific existing Linux x86-64 snapshots, not a reproducibility, signature,
platform compatibility, or end-to-end deployment certification. New builder
output must be reviewed and explicitly repinned, or selected with a complete
trusted override pair. Do not replace a checked-in pin with an automatically
computed hash of arbitrary local contents.

## Packaging contract and limits

The approved Sunshine `.deb` and relay binary are tracked in Git, not embedded in Rust.
The default Tauri bundle config includes both Linux artifacts and the native
Apple Silicon relay as explicit resources. The resolver supports the normal
`streaming-artifacts/<platform>` mappings and Tauri's `_up_/streaming-images/…`
layout for these source files. The corresponding canonical destinations are:

```text
streaming-artifacts/linux-x86_64/noland-sunshine-x11-fixed.deb
streaming-artifacts/linux-x86_64/noland-docker-relay-diagnostics
streaming-artifacts/macos-aarch64/noland-docker-relay
```

Use Tauri `bundle.resources` source-to-destination mappings rather than bundling
`target/host-dev-tools` wholesale. The compiled descriptor remains the trust pin;
a packaged sidecar manifest cannot silently change it. Target paths refer to the
**Linux x86-64 snapshot target**. The snapshot relay also serves as the desktop
default on that matching OS/architecture. ARM rental artifacts come from CI.
A fresh debug checkout resolves both included artifacts automatically.
The resolver neither fetches nor rebuilds either artifact.

Both provisioning artifact reads and the native desktop relay loader now share
resolution. Linux x86-64 no longer needs artifact env vars for Provision or Play
when these pinned local files are present. This removes an artifact-selection
requirement, not the remaining SSH, provider, desktop-library, pairing, and stream
health requirements; no end-to-end run is asserted by this change.

Apple Silicon macOS automatically uses its included native executable, not the
Linux rental upload. Other desktop OS/architectures still need supported native
artifacts; Windows private identity storage remains unimplemented and fails closed.

Provisioning validates both local artifacts during the initial verification stage,
before waiting for SSH or changing the container. Those verified bytes are retained
for the later uploads; neither artifact is compiled on the runtime host. A later
remote installation failure does not roll back earlier provisioning steps. Remote
authorization and Play call sites are unchanged.

### Separate upload and installation stages

Before both upload and installation, read-only checks inspect the live installed
files. The Linux relay must match the exact pinned SHA-256 and safe ownership.
Sunshine must have the expected executable hash (derived from the pinned `.deb`),
an installed package status and a clean `dpkg --verify`. Matching installations
skip upload and reinstallation; missing or changed files follow the normal path.
Steam likewise skips APT update/install only when the live package database,
i386 dependencies, managed launcher source and package verification all pass.
PRoot and prerequisite setup already verify/reuse their installed files. Desktop
configuration/startup remain idempotent and recheck the live session. Authentication,
ownership, GPU health and ephemeral relay/pairing control checks still run: their
results cannot safely be inferred from an old completed-stage flag.

The timeline shows Upload Sunshine → Install Sunshine → Upload relay → Install
relay. Each upload has a 300-second remote receive window and a 330-second SSH
operation bound. It writes only to a fresh root-owned `0700` temporary directory,
then checks the byte count and pinned SHA-256 before reporting upload completion.
The receiver reads exactly the declared payload length rather than waiting for
an extra byte or SSH EOF, so a proxy keeping stdin open cannot stall a complete
upload. Trailing stream bytes are not part of the artifact and are never installed.
The sender also explicitly closes its stdin pipe. Upload-only network interruptions,
timeouts and truncated frames get up to three attempts with short backoff and fresh
staging directories. Each attempt rechecks cancellation and account authorization;
host-key, authentication, checksum, ownership and protocol failures are not retried.
Package installation is never automatically retried.
The separate installation command accepts no artifact stream and rechecks the
staged file's ownership, permissions, link count, length and checksum before use.
Failed uploads do not modify installed artifacts; installation cleans up its
staging directory. Interrupted jobs can leave a private staging directory under
`/tmp`; Resume creates a new verified upload rather than trusting an old one.

## Why the old selection error could occur with env vars present

The previous `read_artifact` used the same “Select a local … and its SHA-256 pin”
error for missing variables, malformed pins, open/metadata/read failures, and
non-regular files. Presence of both variables did not establish a valid selection;
a relative path also depended on the app's cwd.

The Sunshine pin supplied during this fix was only 58 characters:
`41c7ab5286c54e4c8b4aa32b4f4c8407bcb3c250b71a63ac6e49f48afb`.
It omitted `3d03cb` from the full file digest above, and would fail the old
`digest.len() != 64` check before file access. The full digest was read from the
existing artifact locally; the relay digest matched the supplied pin. No running
app process was available to establish which env values caused an earlier UI
failure. Errors now distinguish partial overrides, malformed pins, I/O paths and
causes, invalid file type/size, and expected versus actual SHA-256.
