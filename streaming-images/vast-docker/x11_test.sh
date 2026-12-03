#!/bin/sh
# Run from any directory: sh streaming-images/vast-docker/x11_test.sh
set -eu
here=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
for tool in pkg-config xvfb-run Xvfb xauth timeout; do
    command -v "$tool" >/dev/null || { printf 'Missing host tool: %s\n' "$tool" >&2; exit 1; }
done
pkg-config --exists x11 xtst || { echo 'Install X11 and XTEST development headers.' >&2; exit 1; }
work=$(mktemp -d "$here/x11-test.XXXXXXXX")
trap 'rm -rf -- "$work"' EXIT
trap 'exit 1' HUP INT TERM
# pkg-config output is a sequence of compiler arguments.
# shellcheck disable=SC2046
"${CC:-cc}" -std=c11 -Wall -Wextra -Werror -pedantic $(pkg-config --cflags x11 xtst) \
    "$here/x11_input.c" "$here/x11_input_fixture.c" -o "$work/x11-fixture" \
    $(pkg-config --libs xtst x11) -lm
# Ignore any existing desktop credentials. xvfb-run supplies a fresh cookie.
env -u DISPLAY -u XAUTHORITY TMPDIR="$work" timeout --kill-after=2s 15s \
    xvfb-run -a -e /dev/stderr -s '-screen 0 640x480x24 -nolisten tcp' sh -ec '
        env -u XAUTHORITY "$1" --expect-unavailable
        exec "$1"
    ' sh "$work/x11-fixture"
