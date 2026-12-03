# Arguments: nonce, allocation id, artifact kind, byte length, SHA-256. Artifact on stdin.
set -eu
umask 077
export LC_ALL=C
nonce=$1
report() { printf 'NOLAND_DOCKER_INSTALL_V1 %s %s\n' "$nonce" "$1"; }
fail() { report "$1"; exit 0; }
[ -f /.dockerenv ] || [ -f /run/.containerenv ] || fail not_container
[ -z "${CONTAINER_ID:-}" ] || [ "$CONTAINER_ID" = "$2" ] || fail wrong_rental
[ "$(id -u)" = 0 ] || fail needs_root
case $3 in sunshine) filename=sunshine.deb ;; relay) filename=noland-docker-relay ;; *) exit 2 ;; esac
work=$(mktemp -d /tmp/noland-stream-install.XXXXXXXX) || fail temp_failed
trap 'rm -rf -- "$work"' EXIT
trap 'exit 1' HUP INT TERM
artifact=$work/$filename
if ! timeout --kill-after=3s 90s head -c "$(( $4 + 1 ))" > "$artifact"; then
    fail transfer_failed
fi
[ "$(wc -c < "$artifact")" -eq "$4" ] || fail invalid_size
printf '%s  %s\n' "$5" "$artifact" | sha256sum -c - >/dev/null 2>&1 || fail invalid_digest

case $3 in
    sunshine)
        [ "$(dpkg-deb -f "$artifact" Package)" = noland-sunshine-x11 ] || fail wrong_package
        case $(dpkg-deb -f "$artifact" Version) in 2026.516.143833+noland.*) ;; *) fail wrong_package ;; esac
        [ "$(dpkg-deb -f "$artifact" Architecture)" = "$(dpkg --print-architecture)" ] || fail wrong_package
        dpkg-deb -e "$artifact" "$work/control" >/dev/null 2>&1 || fail wrong_package
        # Do not use the stock package's udev, setcap, or service scripts.
        for hook in preinst postinst prerm postrm config triggers; do
            [ ! -e "$work/control/$hook" ] && [ ! -L "$work/control/$hook" ] || fail package_hooks
        done
        # APT reads the local package while resolving its dependencies from the image's sources.
        chmod 755 "$work" && chmod 644 "$artifact" || fail temp_failed
        DEBIAN_FRONTEND=noninteractive timeout --kill-after=5s 60s apt-get \
            -o Acquire::Retries=0 -o APT::Update::Error-Mode=any update >/dev/null 2>&1 || fail apt_update
        DEBIAN_FRONTEND=noninteractive timeout --kill-after=5s 180s apt-get \
            -o DPkg::Lock::Timeout=20 -o Acquire::Retries=0 install -y \
            --reinstall --no-remove --no-install-recommends "$artifact" >/dev/null 2>&1 || fail apt_install
        [ -x /opt/noland/sunshine-x11/bin/sunshine ] || fail missing_binary
        # Dev rebuilds can share a version: verify payload, not just dpkg status.
        dpkg-deb -x "$artifact" "$work/payload" >/dev/null 2>&1 || fail wrong_package
        cmp -s "$work/payload/opt/noland/sunshine-x11/bin/sunshine" \
            /opt/noland/sunshine-x11/bin/sunshine || fail invalid_digest
        ;;
    relay)
        # Do not execute the relay as root during installation.
        dir=/opt/noland/docker-relay
        for path in /opt /opt/noland "$dir"; do
            [ ! -L "$path" ] || fail relay_install
            if [ -e "$path" ]; then
                [ -d "$path" ] && [ "$(stat -c '%u' "$path")" = 0 ] || fail relay_install
                mode=$(stat -c '%a' "$path") || fail relay_install
                case $mode in *[2367]?|*[2367]) fail relay_install ;; esac
            fi
        done
        install -d -m 755 "$dir" || fail relay_install
        staged=$(mktemp "$dir/.relay.XXXXXXXX") || fail relay_install
        trap 'rm -f -- "$staged"; rm -rf -- "$work"' EXIT
        install -m 755 "$artifact" "$staged" && mv -fT -- "$staged" "$dir/noland-docker-relay" || fail relay_install
        ;;
esac
report installed
