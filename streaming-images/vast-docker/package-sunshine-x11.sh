#!/bin/sh
# Package an upstream install tree staged under DESTDIR with the /opt prefix.
set -eu
if [ "$#" -ne 4 ]; then
    echo 'Usage: package-sunshine-x11.sh STAGED_ROOT OUTPUT.deb ARCH DEPENDS' >&2
    exit 2
fi
stage=$1
output=$2
arch=$3
depends=$4
case $arch in amd64|arm64) ;; *) echo 'Unsupported Debian architecture' >&2; exit 2 ;; esac
case $depends in ''|*[!a-zA-Z0-9.,\ +:~\(\)\<\>=\|-]*) echo 'Invalid or empty Debian dependency list' >&2; exit 2 ;; esac
prefix=$stage/opt/noland/sunshine-x11
[ -f "$prefix/bin/sunshine" ] && [ -x "$prefix/bin/sunshine" ] || {
    echo 'Staged Sunshine executable is missing' >&2; exit 1;
}
scratch=$(mktemp -d)
trap 'rm -rf -- "$scratch"' EXIT
trap 'exit 1' HUP INT TERM
work=$scratch/package
mkdir -p "$work/DEBIAN" "$work/opt/noland/sunshine-x11"
cp -a -- "$prefix/." "$work/opt/noland/sunshine-x11/"
# Build work can stay private; archive directories must be traversable after installation.
chmod 755 "$work" "$work/DEBIAN" "$work/opt" "$work/opt/noland"
chmod -R u=rwX,go=rX "$work/opt/noland/sunshine-x11"
cat >"$work/DEBIAN/control" <<EOF
Package: noland-sunshine-x11
Version: 2026.516.143833+noland.3
Section: video
Priority: optional
Architecture: $arch
Maintainer: No Land
Depends: $depends
Description: No Land opt-in Sunshine build with X11 input for restricted containers
EOF
chmod 644 "$work/DEBIAN/control"
dpkg-deb --root-owner-group --build "$work" "$output"
sha256sum "$output"
