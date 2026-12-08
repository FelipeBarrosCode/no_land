# Restricted Sunshine X11 input

This source overlay is for Linux Sunshine **`v2026.516.143833`**, resolved to upstream commit **`14ffa6fdaa53f7b51512be2b3d24f3939695403c`**. It is for the separate opt-in Docker build only. The KVM installer and its stock Sunshine binary are unchanged. Nothing here builds or publishes a container, changes a rental, or enables the profile in No Land.

## Apply and build

Use a clean Sunshine checkout with its pinned submodules and usual Linux build dependencies, plus X11 and XTEST development headers (`libx11-dev`, `libxtst-dev` on Ubuntu). Run from the Sunshine checkout, with `overlay` set to the absolute path of No Land's `streaming-images/vast-docker` directory:

```sh
test "$(git rev-parse HEAD)" = 14ffa6fdaa53f7b51512be2b3d24f3939695403c || exit 1
git apply --check "$overlay/sunshine-v2026.516.143833-x11.patch" || exit 1
git apply "$overlay/sunshine-v2026.516.143833-x11.patch" || exit 1
cp "$overlay/x11_input.c" "$overlay/x11_input.h" "$overlay/x11_gamepad.h" \
   "$overlay/x11_gamepad_driver.hpp" src/platform/linux/input/ || exit 1
cmake -S . -B build-x11 -DSUNSHINE_ENABLE_X11=ON -DSUNSHINE_NOLAND_X11_INPUT=ON &&
    cmake --build build-x11 --target sunshine
```

Use the usual upstream flags for the intended capture/encode dependencies. The new option defaults **OFF**, leaving upstream inputtino/uinput selected. With it ON, XTEST replaces inputtino; display setup failure is fatal, not a trigger to fall back to host input. Use a non-root service account and a dedicated, single-screen, allocation-owned X server. The supervisor must enforce cookie authentication and disable TCP listening; pass its `DISPLAY` (`:N` or `:N.0`) and readable `XAUTHORITY` to Sunshine. Never pass through a host desktop socket or cookie. The XTEST connection acts on the whole target X display; it is not an application isolation boundary.

## Provisioning artifact

There are two paths. **Builder:** use an Ubuntu build machine or rental with the CUDA development toolkit to produce the pinned `.deb`. **Runtime-only:** install that same `.deb` on a matching Ubuntu rental without a CUDA compiler, C++ compiler, or npm. The runtime rental still needs a compatible NVIDIA driver and runtime libraries from its provider. Ordinary Provision never compiles Sunshine or installs the CUDA toolkit.

On a Linux build host matching the rental's distribution and architecture, run `sh streaming-images/vast-docker/build-sunshine-x11.sh EMPTY_WORK_DIR OUTPUT.deb`. It checks out the pinned source and submodules into a separate workspace, checks the matching upstream FFmpeg archive's SHA-256, applies the patch, and stages the install under `/opt/noland/sunshine-x11`. It requires Sunshine's native build dependencies (including the libcurl and X11/XTEST development packages) and a CUDA toolkit suitable for the target GPU; it does not silently disable CUDA/NvFBC. The builder uses `dpkg-shlibdeps` for linked runtime libraries and packages the staged tree without maintainer hooks. Test the result on the target distribution and review dependencies loaded at runtime before approving the package's SHA-256 pin. For the restricted X11 profile, `-DSUNSHINE_ENABLE_PORTAL=OFF -DSUNSHINE_ENABLE_KWIN=OFF` omits those optional capture integrations and their PipeWire development dependency; keep the desktop's existing PulseAudio-compatible audio service and Sunshine's `libpulse` support.

**Provision** resolves the [pinned local artifacts](provisioning-artifacts.md) independently of the dev launcher. Debug builds find the tracked artifacts directly; packaged builds use the explicit Tauri resources. Linux rental overrides remain `NOLAND_DOCKER_SUNSHINE_DEB`/`NOLAND_DOCKER_SUNSHINE_SHA256` and `NOLAND_DOCKER_RELAY_ARTIFACT`/`NOLAND_DOCKER_RELAY_SHA256`. The local desktop relay is separate: Linux x86-64 and Apple Silicon macOS each have a native prebuilt, and optional native overrides use `NOLAND_DESKTOP_RELAY_ARTIFACT`/`NOLAND_DESKTOP_RELAY_SHA256`. Initial verification checks both remote artifacts and the native desktop client before remote setup.

Resume checks actual installed files rather than treating saved history as proof. Matching Sunshine executable/package checks and exact relay hashes skip reupload and reinstallation; mismatches follow the verified upload/install path. SSH uses the existing per-rental host pin. Apt installs the hook-free Sunshine package and runtime dependencies without replacing the stock `sunshine` package. The Linux relay is installed at `/opt/noland/docker-relay/noland-docker-relay`; the macOS executable is never uploaded there.

Docker Provision uses Vast’s injected NVIDIA runtime instead of VM driver repair. Managed desktop configuration and startup revalidate their existing files and services and preserve matching sessions. Authentication, service readiness, fresh allocation-scoped relay credentials and Moonlight control/pairing checks still run. No management listener is exposed publicly.

## Supported behavior

### Managed audio (PipeWire)

The dedicated `noland-stream` session runs its own PipeWire, WirePlumber and
`pipewire-pulse` processes, not the provider desktop's services. Private,
root-owned configs use 48 kHz, quantum/minimum 512, maximum 1024 and quantum
limit 8192. KVM retains its 256 default/128 minimum. Docker has no guaranteed
realtime scheduling: even aligned 256-frame graph/capture settings produced
12 new Sunshine capture errors in a 60-second live sample on rental `64267494`.
The 512-frame profile buffers 10.67 ms, adding 5.33 ms over the previous profile;
this is not end-to-end audio latency.

Pulse request, capture-fragment and quantum minima/defaults also use 512/48000.
Exact previous 128/256 configurations are backed up before migration. The
managed audio services must restart for these settings to take effect.
On rental `64267494`, a 120-second sample at quantum 512 recorded two additional
Sunshine capture errors (counter 4→6), versus 12 in 60 seconds at quantum 256.
The observed error rate improved roughly twelvefold but was not zero; this does
not establish glitch-free end-to-end playback. Raw samples are retained in the
managed control directory as `audio-minimum256-sample.txt` and
`audio-minimum512-sample.txt`.
All sockets stay in the managed user's private
runtime directory. The policy profile disables physical, Bluetooth and camera
device discovery, and applications follow the selected default output.

Sunshine uses automatic sink/monitor selection, matching its Linux capture code:
it can switch to a `sink-sunshine-*` virtual output while recording that same
output's monitor. Pinning capture to `noland` while switching default playback to
another sink is deliberately avoided. `pactl info` correctly identifies this
compatibility endpoint as **PulseAudio (on PipeWire …)**.

Recognized older managed PulseAudio sessions migrate with byte-exact `.pulse.bak`
backups, preserving Xorg/EDID, credentials and pairing state. Only the managed
desktop group is restarted; provider services are never stopped. Unknown edits
fail closed. Configuration requires WirePlumber's 0.5+ profile format. Realtime
scheduling still depends on container/host permissions; no host policy is changed.

`probe-managed-pipewire.py` can test the reviewed configuration in an isolated
temporary runtime before migration, including real tone playback/monitor capture.
A successful host-side loopback test is not proof of client speaker delivery;
reconnect Play and verify the actual stream.

- Moonlight VK keyboard events translated through the X keymap (ordinary keys, modifiers, navigation, keypad and function keys where mapped), with X server auto-repeat. This is not a scancode or Unicode text injector. Use a matching client/server layout; custom layouts and pointer mappings are not qualified.
- X11 absolute root and relative pointer motion, left/middle/right and side buttons when available, plus vertical and horizontal wheel steps. Fractional deltas accumulate to whole detents.
- One active RTSP stream in the opt-in build. Disconnect discards queued input for that client and releases tracked keys/buttons on the same worker before any later stream's input. Clean destruction also releases tracked inputs and synchronizes with X. This does not guarantee cleanup on a hard kill or a lost X connection; tear down the dedicated X server with the service on failure.
- Standard Xbox-style gamepad input in managed PRoot apps: buttons, D-pad, analog sticks and triggers. Sunshine starts an unprivileged per-controller helper preloaded with Selkies Input Interposer. The helper creates a userspace evdev device over a private Unix socket and refuses to open a real `/dev/uinput`. The packaged Selkies fake-udev makes the controller discoverable inside the game process. Neither Moonlight nor the game needs a patch.
- The package builder checks the Selkies 2.3.0 source archive against its pin and applies a small compatibility patch: modern glibc `stat()` and `lstat()` need to report dynamic evdev nodes so SDL can enumerate them.
- Gamepad support currently targets 64-bit managed Linux apps. Rumble, motion, touchpad, battery, pen and Unicode text packets are outside this backend.

## Local test

From No Land, run `sh streaming-images/vast-docker/x11_test.sh` with a C compiler, `pkg-config`, X11/XTEST development headers, `Xvfb`, `xvfb-run`, and `xauth`. The runner compiles the backend and creates a disposable, TCP-disabled X server with a fresh cookie. The fixture rejects missing authorization configuration and verifies event delivery, pointer position, wheel accumulation, duplicate transitions, and release on disconnect and destruction. Do not launch the fixture against an existing display.

This is a local input test, not deployment evidence. A full patched Sunshine build and a Moonlight pairing/stream/disconnect/reconnect run in the intended restricted session are still needed before enabling the profile.

Run `python3 streaming-images/vast-docker/test_x11_gamepad.py STAGED_SUNSHINE_PREFIX`
as an unprivileged user without `/dev/uinput`. It tests udev discovery, an evdev
ioctl, delivered analog and button events, and removal on disconnect.
