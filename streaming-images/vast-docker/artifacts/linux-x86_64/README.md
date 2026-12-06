# Pinned Sunshine and relay artifacts for No Land Docker provisioning

- File: `noland-sunshine-x11-fixed.deb`
- Package: `noland-sunshine-x11`
- Version: `2026.516.143833+noland.2`
- Target: Linux x86-64 / Debian architecture `amd64`, Ubuntu 24.04-compatible userspace.
- Size: 12,600,258 bytes.
- SHA-256: `768dbe41b0df63aedcec9d6501d039bb6863d6eab5ffeb6bf0f678f30dc25f39`.
- Installation prefix: `/opt/noland/sunshine-x11`.

The No Land artifact descriptor pins these exact bytes. It contains XTEST input,
the Selkies gamepad add-ons, NvFBC capture and Sunshine assets. The package has no
maintainer hooks. The add-ons are built from [Selkies 2.3.0](https://github.com/selkies-project/selkies/tree/17d85ae9b882af28f238d512124eae129dd1697a/addons)
under MPL-2.0.

## No Land QUIC relay

- File: `noland-docker-relay-diagnostics` (the existing pinned filename).
- Target: Linux x86-64, dynamically linked ELF64 executable.
- Size: 5,670,432 bytes.
- SHA-256: `66ea89e10a7d1385e49aabca7833be711d32eb7ae0cf67a4c4a3f8f1e6d9143d`.
- Highest required GLIBC symbol version: 2.34; requires the glibc loader,
  `libc.so.6`, `libm.so.6` and `libgcc_s.so.1` (not an Alpine/musl binary).
- Remote installation: `/opt/noland/docker-relay/noland-docker-relay`.

This is the approved precompiled relay, not a new build. Provision uploads verified
bytes and installs the executable without compiling Rust on the rental. Later
stages configure/start the authenticated relay. The same artifact is also the
native desktop relay default on Linux x86-64 only, not Windows, macOS or ARM.

Debug builds find both tracked files automatically, with no staging or environment
variables required. An explicit override may set `NOLAND_DOCKER_RELAY_ARTIFACT` to this binary's absolute path and
`NOLAND_DOCKER_RELAY_SHA256` to its pin. The Tauri resource list now includes these
files; release binaries never search a development checkout. Native desktop
overrides use the separate `NOLAND_DESKTOP_RELAY_*` pair; macOS Apple Silicon
automatically selects its own prebuilt under `artifacts/macos-aarch64`.
No live relay/network test was performed for this handoff.

## Use in provisioning

Debug builds resolve the tracked package and relay directly when the corresponding
original file is absent under `src-tauri/target/host-dev-tools/streaming-artifacts/`,
independently of the dev launch command. Select Provision / Resume for an authorized Docker rental.
No Land validates the local SHA-256, uploads over pinned managed SSH, validates the
remote length and checksum, then installs the package and runtime dependencies
through APT. Later provisioning stages configure and start the managed desktop and
Sunshine. No C++ compiler, CUDA toolkit, npm, or Sunshine source build is required
on the rental.

For an explicit artifact override on another development machine, set both
`NOLAND_DOCKER_SUNSHINE_DEB` to its absolute local file path and
`NOLAND_DOCKER_SUNSHINE_SHA256` to the SHA-256 above before launching No Land.
`SHA256SUMS` is a convenience for manual checking, not an automatically trusted pin.

## Compatibility and limits

The package depends on `libc6 >= 2.38`, Ubuntu's t64 library names, and `libicu74`.
It is not a universal Linux package and is not compatible with stock Ubuntu 22.04
or 32-bit x86. Rental GPU driver/runtime access and the managed X11 environment
are still required. PRoot Next is installed separately by provisioning; it does
not make incompatible system libraries compatible. The QUIC relay is provided
alongside the package as a separate artifact.

No live rental installation or GPU/streaming test was performed when preparing this
copy. The Tauri resource list now includes these artifacts;
these approved artifacts, checksums and README are tracked here for distribution.
The optional `dist/sunshine/` handoff copy remains ignored. Source, patch and build instructions remain under
`streaming-images/vast-docker/`.
