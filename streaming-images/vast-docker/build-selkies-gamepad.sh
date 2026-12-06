#!/bin/sh
set -eu
if [ "$#" -ne 2 ]; then
    echo 'Usage: build-selkies-gamepad.sh BUILD_DIR STAGED_SUNSHINE_PREFIX' >&2
    exit 2
fi
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
work=$1
prefix=$2
commit=17d85ae9b882af28f238d512124eae129dd1697a
archive=$work/selkies.tar.gz
mkdir -p "$work" "$prefix/lib/noland-gamepad" "$prefix/libexec"
curl -qfsSL --retry 2 --max-time 90 --proto '=https' --proto-redir '=https' \
    -o "$archive" "https://codeload.github.com/selkies-project/selkies/tar.gz/$commit"
printf '%s  %s\n' c70a4c29c8b9b3401b9eaed392494985dbd122715b25f3e1c9f2ef4612917df5 "$archive" | sha256sum -c -
tar -xzf "$archive" -C "$work" "selkies-$commit/addons/input-interposer" \
    "selkies-$commit/addons/fake-udev" "selkies-$commit/LICENSE"
src=$work/selkies-$commit
git -C "$src" apply "$here/selkies-dynamic-evdev-stat.patch"
make -C "$src/addons/input-interposer"
make -C "$src/addons/fake-udev"
install -m 0644 "$src/addons/input-interposer/selkies_input_interposer.so" \
    "$prefix/lib/noland-gamepad/selkies_input_interposer.so"
install -m 0644 "$src/addons/fake-udev/libudev.so.1.0.0-fake" "$prefix/lib/noland-gamepad/libudev.so.1"
install -m 0644 "$src/LICENSE" "$prefix/lib/noland-gamepad/LICENSE-Selkies"
cc -std=c11 -O2 -Wall -Wextra -Werror "$here/x11_gamepad_helper.c" \
    -o "$prefix/libexec/noland-x11-gamepad"
