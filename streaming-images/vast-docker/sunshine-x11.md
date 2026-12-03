# Restricted Sunshine X11 input

This source overlay is for Linux Sunshine **`v2026.516.143833`**, resolved to upstream commit **`14ffa6fdaa53f7b51512be2b3d24f3939695403c`**. It is for the separate opt-in Docker build only. The KVM installer and its stock Sunshine binary are unchanged. Nothing here builds or publishes a container, changes a rental, or enables the profile in No Land.

## Apply and build

Use a clean Sunshine checkout with its pinned submodules and usual Linux build dependencies, plus X11 and XTEST development headers (`libx11-dev`, `libxtst-dev` on Ubuntu). Run from the Sunshine checkout, with `overlay` set to the absolute path of No Land's `streaming-images/vast-docker` directory:

```sh
test "$(git rev-parse HEAD)" = 14ffa6fdaa53f7b51512be2b3d24f3939695403c || exit 1
git apply --check "$overlay/sunshine-v2026.516.143833-x11.patch" || exit 1
git apply "$overlay/sunshine-v2026.516.143833-x11.patch" || exit 1
cp "$overlay/x11_input.c" "$overlay/x11_input.h" src/platform/linux/input/ || exit 1
cmake -S . -B build-x11 -DSUNSHINE_ENABLE_X11=ON -DSUNSHINE_NOLAND_X11_INPUT=ON &&
    cmake --build build-x11 --target sunshine
```

Use the usual upstream flags for the intended capture/encode dependencies. The new option defaults **OFF**, leaving upstream inputtino/uinput selected. With it ON, XTEST replaces inputtino; display setup failure is fatal, not a trigger to fall back to host input. Use a non-root service account and a dedicated, single-screen, allocation-owned X server. The supervisor must enforce cookie authentication and disable TCP listening; pass its `DISPLAY` (`:N` or `:N.0`) and readable `XAUTHORITY` to Sunshine. Never pass through a host desktop socket or cookie. The XTEST connection acts on the whole target X display; it is not an application isolation boundary.

## Provisioning artifact

There are two paths. **Builder:** use an Ubuntu build machine or rental with the CUDA development toolkit to produce the pinned `.deb`. **Runtime-only:** install that same `.deb` on a matching Ubuntu rental without a CUDA compiler, C++ compiler, or npm. The runtime rental still needs a compatible NVIDIA driver and runtime libraries from its provider. Ordinary Provision never compiles Sunshine or installs the CUDA toolkit.

On a Linux build host matching the rental's distribution and architecture, run `sh streaming-images/vast-docker/build-sunshine-x11.sh EMPTY_WORK_DIR OUTPUT.deb`. It checks out the pinned source and submodules into a separate workspace, checks the matching upstream FFmpeg archive's SHA-256, applies the patch, and stages the install under `/opt/noland/sunshine-x11`. It requires Sunshine's native build dependencies (including the libcurl and X11/XTEST development packages) and a CUDA toolkit suitable for the target GPU; it does not silently disable CUDA/NvFBC. The builder uses `dpkg-shlibdeps` for linked runtime libraries and packages the staged tree without maintainer hooks. Test the result on the target distribution and review dependencies loaded at runtime before approving the package's SHA-256 pin. For the restricted X11 profile, `-DSUNSHINE_ENABLE_PORTAL=OFF -DSUNSHINE_ENABLE_KWIN=OFF` omits those optional capture integrations and their PipeWire development dependency; keep the desktop's existing PulseAudio-compatible audio service and Sunshine's `libpulse` support.

**Provision** resolves the [pinned local artifacts](provisioning-artifacts.md) independently of the dev launcher: debug builds use the existing ignored host-dev directory, and packaged builds use explicitly staged Tauri resources. The complete `NOLAND_DOCKER_SUNSHINE_DEB`/`NOLAND_DOCKER_SUNSHINE_SHA256` and `NOLAND_DOCKER_RELAY_ARTIFACT`/`NOLAND_DOCKER_RELAY_SHA256` pairs remain authoritative overrides. Package setup runs first; Provision verifies each local pin immediately before uploading that artifact. The native desktop relay loader used by Provision and Play shares the pinned default on Linux x86-64; other desktop targets still require an explicit native relay/pin pair. See the artifact document for scope and release packaging limits. The remote installer uses the existing per-rental SSH host pin and verifies both uploads. Apt resolves the Sunshine dependencies and installs the hook-free package without replacing the stock `sunshine` package. The relay is installed at `/opt/noland/docker-relay/noland-docker-relay`. Docker Provision starts from package setup, uses Vast’s injected NVIDIA runtime instead of running VM driver repair, then installs both artifacts. The following stage briefly starts Sunshine as the one eligible existing X11 desktop user, queries a temporary loopback GameStream endpoint, and stops Sunshine. It does not change the desktop services or expose any listener publicly. Persistent Sunshine and relay supervision and Moonlight pairing still need setup.

## Supported behavior

- Moonlight VK keyboard events translated through the X keymap (ordinary keys, modifiers, navigation, keypad and function keys where mapped), with X server auto-repeat. This is not a scancode or Unicode text injector. Use a matching client/server layout; custom layouts and pointer mappings are not qualified.
- X11 absolute root and relative pointer motion, left/middle/right and side buttons when available, plus vertical and horizontal wheel steps. Fractional deltas accumulate to whole detents.
- One active RTSP stream in the opt-in build. Disconnect discards queued input for that client and releases tracked keys/buttons on the same worker before any later stream's input. Clean destruction also releases tracked inputs and synchronizes with X. This does not guarantee cleanup on a hard kill or a lost X connection; tear down the dedicated X server with the service on failure.
- No gamepad, touch, pen, Unicode text packets, evdev devices, or raw-input compatibility claim. No change to pairing, streaming transport, capture, or audio is included.

## Local test

From No Land, run `sh streaming-images/vast-docker/x11_test.sh` with a C compiler, `pkg-config`, X11/XTEST development headers, `Xvfb`, `xvfb-run`, and `xauth`. The runner compiles the backend and creates a disposable, TCP-disabled X server with a fresh cookie. The fixture rejects missing authorization configuration and verifies event delivery, pointer position, wheel accumulation, duplicate transitions, and release on disconnect and destruction. Do not launch the fixture against an existing display.

This is a local input test, not deployment evidence. A full patched Sunshine build and a Moonlight pairing/stream/disconnect/reconnect run in the intended restricted session are still needed before enabling the profile.
