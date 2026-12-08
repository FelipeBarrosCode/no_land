# The caller must first verify the allocation and identify a running container.
# Outputs a fixed status only. Never sends package-manager output over SSH.
prepare_native_tools() (
    set --
    command -v python3 >/dev/null 2>&1 || set -- "$@" python3
    command -v timeout >/dev/null 2>&1 || set -- "$@" coreutils
    command -v ip >/dev/null 2>&1 || set -- "$@" iproute2
    command -v xdpyinfo >/dev/null 2>&1 || set -- "$@" x11-utils
    command -v xrandr >/dev/null 2>&1 || set -- "$@" x11-xserver-utils
    command -v aplay >/dev/null 2>&1 || set -- "$@" alsa-utils
    command -v supervisord >/dev/null 2>&1 && command -v supervisorctl >/dev/null 2>&1 || set -- "$@" supervisor
    # Use the real server, not the privilege-changing Xorg wrapper or Xvfb.
    # NVIDIA driver modules/libraries must come from the assigned container GPU;
    # never install a competing distro NVIDIA driver or modify the rental host.
    [ -x /usr/lib/xorg/Xorg ] || set -- "$@" xserver-xorg-core
    command -v xauth >/dev/null 2>&1 || set -- "$@" xauth
    command -v dbus-run-session >/dev/null 2>&1 || set -- "$@" dbus-daemon
    # Plasma 5 X11 only: no display manager, Wayland session, desktop metapackage
    # or replacement audio server. Leave the provider's XFCE packages installed.
    command -v dbus-launch >/dev/null 2>&1 || set -- "$@" dbus-x11
    command -v startplasma-x11 >/dev/null 2>&1 && command -v plasmashell >/dev/null 2>&1 &&
        command -v kwin_x11 >/dev/null 2>&1 && command -v kwriteconfig5 >/dev/null 2>&1 ||
        set -- "$@" plasma-desktop plasma-workspace kwin-x11 libkf5config-bin
    command -v pipewire >/dev/null 2>&1 || set -- "$@" pipewire
    command -v pipewire-pulse >/dev/null 2>&1 || set -- "$@" pipewire-pulse
    command -v wireplumber >/dev/null 2>&1 || set -- "$@" wireplumber
    command -v pactl >/dev/null 2>&1 || set -- "$@" pulseaudio-utils
    command -v useradd >/dev/null 2>&1 || set -- "$@" passwd
    # Default desktop apps use a signed, per-user Flatpak installation. Keep
    # installation separate from desktop startup; never disable its sandbox.
    command -v flatpak >/dev/null 2>&1 || set -- "$@" flatpak ca-certificates
    command -v gpg >/dev/null 2>&1 || set -- "$@" gpg
    command -v rclone >/dev/null 2>&1 || set -- "$@" rclone
    command -v xdg-mime >/dev/null 2>&1 || set -- "$@" xdg-utils
    command -v update-mime-database >/dev/null 2>&1 || set -- "$@" shared-mime-info
    command -v cc >/dev/null 2>&1 && command -v make >/dev/null 2>&1 &&
        command -v ar >/dev/null 2>&1 || set -- "$@" build-essential
    command -v curl >/dev/null 2>&1 || set -- "$@" curl
    command -v xz >/dev/null 2>&1 || set -- "$@" xz-utils
    python3 -c 'import gi; gi.require_version("Gtk", "3.0"); from gi.repository import Gtk' \
        >/dev/null 2>&1 || set -- "$@" python3-gi gir1.2-gtk-3.0
    if [ "$#" -eq 0 ]; then
        printf '%s\n' pass
        return
    fi

    # Do not start apt without an independent deadline or elevate privileges.
    if ! command -v timeout >/dev/null 2>&1 || ! command -v apt-get >/dev/null 2>&1 ||
        [ "$(id -u)" != 0 ]; then
        printf '%s\n' not_detected
        return
    fi

    # Serialize our bootstraps so one cannot remove the other's temporary policy
    # while apt is still running. The subshell keeps traps out of the caller.
    policy=/usr/sbin/policy-rc.d
    policy_lock=/usr/sbin/.noland-prepare.lock
    policy_tmp=
    if ! (umask 077; mkdir "$policy_lock") 2>/dev/null; then
        printf '%s\n' not_detected
        return
    fi
    cleanup_policy() {
        if [ -n "$policy_tmp" ]; then
            # Preserve a policy replaced by another administrator, even on failure.
            if [ ! -L "$policy" ] && [ "$policy" -ef "$policy_tmp/policy" ]; then
                rm -f -- "$policy"
            fi
            rm -f -- "$policy_tmp/policy"
            rmdir -- "$policy_tmp"
        fi
        rmdir -- "$policy_lock"
    }
    trap 'cleanup_policy' 0
    trap 'exit 1' HUP INT TERM
    if [ ! -e "$policy" ] && [ ! -L "$policy" ]; then
        if ! policy_tmp=$(mktemp -d /usr/sbin/.noland-policy.XXXXXX); then
            printf '%s\n' not_detected
            return
        fi
        # Publish an already-complete executable using a no-clobber hard link.
        # -T also refuses an existing symlink to a directory.
        if ! (umask 077; printf '#!/bin/sh\nexit 101\n' > "$policy_tmp/policy") ||
            ! chmod 755 "$policy_tmp/policy" ||
            ! ln -T -- "$policy_tmp/policy" "$policy" 2>/dev/null; then
            printf '%s\n' not_detected
            return
        fi
    fi
    # Existing policies are never overwritten; permissive ones fail closed.
    for service in supervisor pulseaudio dbus sddm lightdm gdm3; do
        for action in start stop restart try-restart reload force-reload; do
            policy_status=0
            timeout --kill-after=1s 2s "$policy" "$service" "$action" >/dev/null 2>&1 || policy_status=$?
            if [ "$policy_status" -ne 101 ]; then
                printf '%s\n' not_detected
                return
            fi
        done
    done

    if DEBIAN_FRONTEND=noninteractive timeout --kill-after=5s 60s \
        apt-get -o Acquire::Retries=0 -o APT::Update::Error-Mode=any update >/dev/null 2>&1 &&
        DEBIAN_FRONTEND=noninteractive timeout --kill-after=5s 105s \
        apt-get -o DPkg::Lock::Timeout=20 -o Acquire::Retries=0 install -y \
        --no-install-recommends --no-remove --no-upgrade "$@" >/dev/null 2>&1 &&
        command -v python3 >/dev/null 2>&1 && command -v timeout >/dev/null 2>&1 &&
        command -v ip >/dev/null 2>&1 && command -v xdpyinfo >/dev/null 2>&1 &&
        command -v xrandr >/dev/null 2>&1 && command -v aplay >/dev/null 2>&1 &&
        command -v supervisord >/dev/null 2>&1 && command -v supervisorctl >/dev/null 2>&1 &&
        [ -x /usr/lib/xorg/Xorg ] && command -v xauth >/dev/null 2>&1 &&
        command -v dbus-run-session >/dev/null 2>&1 && command -v dbus-launch >/dev/null 2>&1 &&
        command -v startplasma-x11 >/dev/null 2>&1 && command -v kwin_x11 >/dev/null 2>&1 &&
        command -v plasmashell >/dev/null 2>&1 && command -v kwriteconfig5 >/dev/null 2>&1 &&
        command -v pipewire >/dev/null 2>&1 &&
        command -v pipewire-pulse >/dev/null 2>&1 &&
        command -v wireplumber >/dev/null 2>&1 &&
        command -v pactl >/dev/null 2>&1 && command -v useradd >/dev/null 2>&1 &&
         command -v flatpak >/dev/null 2>&1 && command -v gpg >/dev/null 2>&1 &&
         command -v rclone >/dev/null 2>&1 &&
         command -v xdg-mime >/dev/null 2>&1 && command -v update-mime-database >/dev/null 2>&1 &&
        command -v cc >/dev/null 2>&1 && command -v make >/dev/null 2>&1 &&
        command -v ar >/dev/null 2>&1 && command -v curl >/dev/null 2>&1 &&
        command -v xz >/dev/null 2>&1 &&
        python3 -c 'import gi; gi.require_version("Gtk", "3.0"); from gi.repository import Gtk' >/dev/null 2>&1; then
        printf '%s\n' pass
    else
        printf '%s\n' not_detected
    fi
)
