# Pinned local Docker provisioning and desktop relay artifacts

`src-tauri/src/services/docker_provisioning_artifacts.rs` owns the approved local
snapshot descriptors for **rental installation** and the **Linux x86-64 desktop
relay** used by Provision and Play. Resolution happens in Rust, not in an npm
wrapper or shell profile. No download, build, directory scan,
`PATH` lookup, or automatically trusted adjacent checksum file is involved.
Nothing is uploaded until the existing Provision workflow authorizes installation.

## Resolution order (independently for each artifact read)

Rental installation uses the Linux artifact descriptors regardless of desktop OS.
The native desktop relay loader shares the resolver through `read_desktop_relay()`:
complete explicit env pairs are supported on every platform, but default lookup
is enabled **only** for `target_os = "linux"` and `target_arch = "x86_64"`.
Other desktop targets fail before looking for Linux defaults if no pair is set.

1. **Explicit environment override:** both variables in the pair below must be
   present. A partial pair, empty path, invalid pin, missing/unreadable file,
   non-regular file, size violation, or checksum mismatch fails; it never falls
   back to a default. Pins accept upper/lowercase hex but must be exactly 64
   ASCII hex characters without whitespace. Relative override paths retain
   their existing process-working-directory semantics; prefer absolute paths.
2. **Debug builds only:** the compile-time `CARGO_MANIFEST_DIR` plus
   `target/host-dev-tools/streaming-artifacts/<filename>`. This is the existing
   ignored host-tool directory, independent of launch cwd and `CARGO_TARGET_DIR`.
   The current checkout already has both pinned files, so provisioning artifact
   installation and the local relay used by Provision and Play need no artifact
   environment variables on Linux x86-64 after rebuilding the app.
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

## Prepared Sunshine package

The approved Sunshine snapshot is an `amd64` Debian package, version
`2026.516.143833+noland.1` (12,485,170 bytes). It targets **Ubuntu 24.04-compatible
userspace**, not every x86-64 distribution: dependencies include `libc6 >= 2.38`,
Ubuntu t64 library names, and `libicu74`. Stock Ubuntu 22.04 and 32-bit x86 are not
supported by these bytes. Rental NVIDIA driver/runtime access is still required.

The approved package, relay binary, `SHA256SUMS` and README are tracked under
`streaming-images/vast-docker/artifacts/linux-x86_64/`. An optional local handoff
copy is at `dist/sunshine/noland-sunshine-x11-fixed.deb`; that output stays ignored.
The original debug-resolver copy stays in `target/host-dev-tools/streaming-artifacts`
under `src-tauri`. Provisioning does not scan either handoff directory automatically:
on a fresh checkout, stage both tracked artifacts in the debug-resolver location or
select it with the complete explicit path/pin override. These copies reuse the
approved build rather than compiling a new one.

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
41c7ab5286c54e4c8b4aa32b4f4c8407bcb3d03cb3c250b71a63ac6e49f48afb  noland-sunshine-x11-fixed.deb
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
The default Tauri bundle config
**does not currently ship these snapshots**. A packaging pipeline that explicitly
approves them must stage the exact files and add resource mappings to these
relative destinations, preserving all other bundle resources:

```text
streaming-artifacts/linux-x86_64/noland-sunshine-x11-fixed.deb
streaming-artifacts/linux-x86_64/noland-docker-relay-diagnostics
```

Use Tauri `bundle.resources` source-to-destination mappings rather than bundling
`target/host-dev-tools` wholesale. The compiled descriptor remains the trust pin;
a packaged sidecar manifest cannot silently change it. Target paths refer to the
**Linux x86-64 artifact target**. The relay also serves as the desktop default only
on that matching OS/architecture. No ARM rental artifact is supplied here.
A fresh checkout includes both artifacts but must stage/select them as above.
The resolver neither fetches nor rebuilds either artifact.

Both provisioning artifact reads and the native desktop relay loader now share
resolution. Linux x86-64 no longer needs artifact env vars for Provision or Play
when these pinned local files are present. This removes an artifact-selection
requirement, not the remaining SSH, provider, desktop-library, pairing, and stream
health requirements; no end-to-end run is asserted by this change.

Other desktop OS/architectures must explicitly select a trusted **native** relay
and its pin. They never default to this Linux executable, even if its resource is
present. Explicit pairs retain the existing operator responsibility to select a
compatible executable. Existing platform limits remain: Windows private identity
storage is not implemented and still fails closed. The shared env pair also
continues to select the rental upload, so a non-Linux desktop executable is not
thereby qualified for Linux rental installation.

The existing workflow installs Sunshine before resolving the rental relay; it
does not validate both files atomically before the first upload or roll back
earlier provisioning steps if the second artifact fails. Remote authorization,
stage order, and Play call sites are unchanged.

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
