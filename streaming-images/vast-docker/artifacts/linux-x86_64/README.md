# Patched Sunshine package for No Land Docker provisioning

- File: `noland-sunshine-x11-fixed.deb`
- Package: `noland-sunshine-x11`
- Version: `2026.516.143833+noland.1`
- Target: Linux x86-64 / Debian architecture `amd64`, Ubuntu 24.04-compatible userspace.
- Size: 12,485,170 bytes.
- SHA-256: `41c7ab5286c54e4c8b4aa32b4f4c8407bcb3d03cb3c250b71a63ac6e49f48afb`.
- Installation prefix: `/opt/noland/sunshine-x11`.

This is a copy of the existing approved local build, not a newly compiled package.
The compiled No Land artifact descriptor already pins these exact bytes. It contains
XTEST input support and NvFBC markers, assets, and no package maintainer hooks.

## Use in provisioning

The current checkout already resolves the original package under
`src-tauri/target/host-dev-tools/streaming-artifacts/` in debug builds, independently
of the dev launch command. Select Provision / Resume for an authorized Docker rental.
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
not make incompatible system libraries compatible. The QUIC relay remains a
separate artifact.

No live rental installation or GPU/streaming test was performed when preparing this
copy. Release No Land installers do not yet automatically bundle these artifacts;
this approved package, checksum and README are tracked here for distribution.
The optional `dist/sunshine/` handoff copy remains ignored. Source, patch and build instructions remain under
`streaming-images/vast-docker/`.
