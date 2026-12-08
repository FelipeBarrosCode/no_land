#!/bin/sh
# Build on the same Linux distribution and architecture as the target rental.
set -eu
if [ "$#" -lt 2 ]; then
    echo 'Usage: build-sunshine-x11.sh EMPTY_WORK_DIR OUTPUT.deb [CMake flags...]' >&2
    exit 2
fi
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
work=$(CDPATH= cd -- "$1" && pwd)
output=$(realpath -m -- "$2")
shift 2
for tool in git cmake curl tar dpkg dpkg-deb dpkg-shlibdeps npm sha256sum cc make patchelf; do
    command -v "$tool" >/dev/null || { printf 'Missing host build tool: %s\n' "$tool" >&2; exit 1; }
done
[ -z "$(ls -A -- "$work")" ] || { echo 'Build directory must be empty.' >&2; exit 2; }
[ ! -e "$output" ] && [ ! -L "$output" ] || { echo 'Refusing to overwrite the output package.' >&2; exit 2; }
[ -d "$(dirname -- "$output")" ] || { echo 'Output directory must exist.' >&2; exit 2; }
commit=14ffa6fdaa53f7b51512be2b3d24f3939695403c
export GIT_TERMINAL_PROMPT=0
src=$work/source
printf '%s\n' 'Fetching pinned Sunshine source and submodules…'
git clone --depth 1 --branch v2026.516.143833 https://github.com/LizardByte/Sunshine.git "$src"
[ "$(git -C "$src" rev-parse HEAD)" = "$commit" ] || { echo 'Upstream Sunshine tag did not match the pin.' >&2; exit 1; }
git -C "$src" submodule update --init --depth 1 --jobs 4 -- third-party
git -C "$src" submodule update --init --recursive --depth 1 --jobs 4 -- third-party/moonlight-common-c third-party/libdisplaydevice
git -C "$src/third-party/build-deps" submodule update --init --depth 1 -- third-party/FFmpeg/Vulkan-Headers
# Pin the upstream archive from the release matching the build-deps gitlink.
[ "$(git -C "$src/third-party/build-deps" rev-parse HEAD)" = fce763bb09c73b5952ccdcbc90efb8ba8f53a7de ]
case $(dpkg --print-architecture) in
    amd64) ffmpeg_arch=x86_64; ffmpeg_sha=c32319fcc2867befe8ff3ae26b4d3a58378c3a9c1bfef9029c9969321c3bc6ec ;;
    arm64) ffmpeg_arch=aarch64; ffmpeg_sha=10b6c9440ba6178ec3b944f6c6f697253497cad5196d23a2d32d335daae0062e ;;
    *) echo 'No pinned Sunshine FFmpeg archive for this architecture.' >&2; exit 1 ;;
esac
archive=$work/ffmpeg.tar.gz
curl -q --fail --silent --show-error --location --max-time 90 --proto '=https' --proto-redir '=https' \
    -o "$archive" "https://github.com/LizardByte/build-deps/releases/download/v2026.516.30821/Linux-$ffmpeg_arch-ffmpeg.tar.gz"
printf '%s  %s\n' "$ffmpeg_sha" "$archive" | sha256sum -c -
tar -xzf "$archive" -C "$work"
[ -f "$work/ffmpeg/lib/libcbs.a" ] || { echo 'Pinned FFmpeg archive lacks libcbs.a.' >&2; exit 1; }
git -C "$src" apply --check "$here/sunshine-v2026.516.143833-x11.patch"
git -C "$src" apply "$here/sunshine-v2026.516.143833-x11.patch"
git -C "$src" apply --check "$here/sunshine-container-capture.patch"
git -C "$src" apply "$here/sunshine-container-capture.patch"
cp -- "$here/x11_input.c" "$here/x11_input.h" "$here/x11_gamepad.h" \
    "$here/x11_gamepad_driver.hpp" "$src/src/platform/linux/input/"
cmake -S "$src" -B "$work/build" "$@" -DCMAKE_BUILD_TYPE=Release \
    -DCMAKE_INSTALL_PREFIX=/opt/noland/sunshine-x11 -DBUILD_DOCS=OFF -DBUILD_TESTS=OFF \
    -DFFMPEG_PREPARED_BINARIES="$work/ffmpeg" \
    -DSUNSHINE_ENABLE_CUDA=ON -DCUDA_FAIL_ON_MISSING=ON \
    -DSUNSHINE_ENABLE_X11=ON -DSUNSHINE_NOLAND_X11_INPUT=ON
cmake --build "$work/build" --parallel "${CMAKE_BUILD_PARALLEL_LEVEL:-2}"
DESTDIR="$work/stage" cmake --install "$work/build"
sh "$here/build-selkies-gamepad.sh" "$work/selkies" "$work/stage/opt/noland/sunshine-x11"

# Derive runtime dependencies from Debian metadata on the matching build host.
mkdir -p "$work/metadata/debian"
printf 'Source: noland-sunshine-x11\n\nPackage: noland-sunshine-x11\nArchitecture: any\nDescription: No Land Sunshine\n' > "$work/metadata/debian/control"
elf=$work/stage/opt/noland/sunshine-x11/bin/sunshine
metadata=$(cd "$work/metadata" && dpkg-shlibdeps -O -e"$elf")
depends=$(printf '%s\n' "$metadata" | sed -n 's/^shlibs:Depends=//p')
[ -n "$depends" ] || { echo 'Could not resolve Sunshine runtime dependency metadata.' >&2; exit 1; }
# Add the private, libc-only filter after resolving system package dependencies.
sh "$here/link-sunshine-nvenc-filter.sh" "$work/stage/opt/noland/sunshine-x11" "$work/nvenc-filter"
sh "$here/package-sunshine-x11.sh" "$work/stage" "$output" "$(dpkg --print-architecture)" "$depends"
