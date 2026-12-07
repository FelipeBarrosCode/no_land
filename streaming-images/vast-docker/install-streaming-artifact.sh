# Arguments: nonce, allocation id, artifact kind, byte length, SHA-256, upload|install.
# Upload receives stdin and retains a verified private staging file. Install never
# reads stdin and revalidates that file before changing any installed artifact.
set -eu
umask 077
export LC_ALL=C
nonce=$1
report() { printf 'NOLAND_DOCKER_INSTALL_V1 %s %s\n' "$nonce" "$1"; }
fail() { report "$1"; exit 0; }
[ -f /.dockerenv ] || [ -f /run/.containerenv ] || fail not_container
[ -z "${CONTAINER_ID:-}" ] || [ "$CONTAINER_ID" = "$2" ] || fail wrong_rental
[ "$(id -u)" = 0 ] || fail needs_root
case $3 in sunshine) filename=sunshine.deb ;; relay) filename=noland-docker-relay ;; state-agent) filename=noland-state-agent ;; runtime-sources) filename=runtime.tgz ;; *) exit 2 ;; esac
case $nonce in ''|*[!a-f0-9]*) exit 2 ;; esac
[ "${#nonce}" -eq 32 ] || exit 2
# Read-only checks use current files, not a saved completed-stage flag.
if [ "${6:-}" = check ]; then
    # The container installer checks the live RPC identity, capabilities, service
    # config and binary together. A matching binary alone cannot skip that step.
    case $3 in state-agent|runtime-sources) report needs_install; exit 0 ;; esac
    current=yes
    case $3 in
        sunshine)
            # This executable is extracted from the reviewed, pinned .deb.
            [ "$5" = 768dbe41b0df63aedcec9d6501d039bb6863d6eab5ffeb6bf0f678f30dc25f39 ] || current=no
            [ "$(dpkg --print-architecture)" = amd64 ] || current=no
            target=/opt/noland/sunshine-x11/bin/sunshine
            expected=591d0ef5c1a4333e5ebca13bda6200c983e96857979411abe9d2b4f3496066ea
            parents="/opt /opt/noland /opt/noland/sunshine-x11 /opt/noland/sunshine-x11/bin"
            [ "$(dpkg-query -W -f='${Status}' noland-sunshine-x11 2>/dev/null)" = "install ok installed" ] || current=no
            # Check the rest of the installed package, not just the executable.
            verified=$(timeout 10s dpkg --verify noland-sunshine-x11 2>&1) || current=no
            [ -z "$verified" ] || current=no
            ;;
        relay)
            target=/opt/noland/docker-relay/noland-docker-relay
            expected=$5
            parents="/opt /opt/noland /opt/noland/docker-relay"
            ;;
    esac
    for parent in $parents; do
        [ ! -L "$parent" ] && [ -d "$parent" ] &&
            [ "$(stat -c '%u' "$parent")" = 0 ] || current=no
        mode=$(stat -c '%a' "$parent" 2>/dev/null) || current=no
        case $mode in *[2367]?|*[2367]) current=no ;; esac
    done
    [ ! -L "$target" ] && [ -f "$target" ] && [ -x "$target" ] &&
        [ "$(stat -c '%u:%h' "$target")" = 0:1 ] || current=no
    mode=$(stat -c '%a' "$target" 2>/dev/null) || current=no
    case $mode in *[2367]?|*[2367]) current=no ;; esac
    if [ "$current" = yes ]; then
        printf '%s  %s\n' "$expected" "$target" | timeout 10s sha256sum -c - >/dev/null 2>&1 || current=no
    fi
    if [ "$current" = yes ]; then report current; else report needs_install; fi
    exit 0
fi
work=/tmp/noland-stream-install.$nonce
case ${6:-} in
    upload) mkdir -m 700 -- "$work" || fail temp_failed ;;
    install)
        [ ! -L "$work" ] && [ -d "$work" ] &&
            [ "$(stat -c '%u:%a' "$work")" = 0:700 ] || fail staging_missing
        ;;
    *) exit 2 ;;
esac
trap 'rm -rf -- "$work"' EXIT
trap 'exit 1' HUP INT TERM
artifact=$work/$filename
if [ "$6" = upload ]; then
    # The payload is length-framed and digest-pinned. Do not wait for SSH/proxy
    # EOF (or an extra byte) after the complete frame has arrived. No later
    # command in this phase consumes stdin; installation uses another session.
    if ! timeout --kill-after=3s 300s head -c "$4" > "$artifact"; then
        fail transfer_failed
    fi
fi
[ ! -L "$artifact" ] && [ -f "$artifact" ] &&
    [ "$(stat -c '%u:%a:%h' "$artifact")" = 0:600:1 ] || fail staging_missing
[ "$(wc -c < "$artifact")" -eq "$4" ] || fail invalid_size
printf '%s  %s\n' "$5" "$artifact" | sha256sum -c - >/dev/null 2>&1 || fail invalid_digest
if [ "$6" = upload ]; then
    trap - EXIT
    report uploaded
    exit 0
fi

case $3 in
    runtime-sources)
        mkdir "$work/runtime" || fail temp_failed
        tar --no-same-owner --no-same-permissions -xzf "$artifact" -C "$work/runtime" || fail runtime_install
        # The installer validates its managed paths and keeps detailed private
        # logs. Only a completed live doctor check can acknowledge installation.
        timeout --kill-after=10s 2700s bash "$work/runtime/scripts/runtime/install-container-runtime.sh" \
            "$2" "$5" >/dev/null 2>&1 || fail runtime_install
        ;;
    state-agent)
        install_state_agent "$2" "$artifact" "$5" || fail storage_install
        ;;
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
