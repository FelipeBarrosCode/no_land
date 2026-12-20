#!/bin/sh
# Rename only the unprivileged desktop account. SSH administration remains
# configured independently (normally as root).
set -eu
source_user="$1"
target_user="$2"

fail() {
    printf 'NOLAND_DESKTOP_USER_ERROR %s\n' "$1"
    exit "$2"
}

[ "$source_user" != root ] && [ "$target_user" != root ] || fail privileged_account 41
source_entry=$(getent passwd "$source_user") || fail source_account_missing 42
source_uid=$(printf '%s\n' "$source_entry" | cut -d: -f3)
[ "$source_uid" -gt 0 ] || fail privileged_account 41

if getent passwd "$target_user" >/dev/null 2>&1; then
    target_uid=$(id -u -- "$target_user" 2>/dev/null) || fail target_account_conflict 43
    [ "$target_uid" = "$source_uid" ] || fail target_account_conflict 43
    printf '%s\n' NOLAND_DESKTOP_USER_READY
    exit 0
fi

old_home=$(printf '%s\n' "$source_entry" | cut -d: -f6)
new_home="/home/$target_user"
[ "$old_home" != "$new_home" ] || fail invalid_home 44
[ ! -e "$new_home" ] || fail target_home_conflict 44

# Vast's base image autologs the template desktop user into Plasma/PipeWire.
# Stop its display manager before terminating that session so it cannot race
# usermod by immediately logging the old account back in. SSH administration is
# root and is intentionally unaffected.
if command -v systemctl >/dev/null 2>&1; then
    timeout 20s systemctl stop display-manager.service >/dev/null 2>&1 || true
fi
if command -v loginctl >/dev/null 2>&1; then
    timeout 10s loginctl terminate-user "$source_user" >/dev/null 2>&1 || true
fi

attempt=0
while :; do
    pids=$(pgrep -u "$source_uid") || {
        [ "$?" -eq 1 ] && break
        fail desktop_session_still_active 48
    }
    attempt=$((attempt + 1))
    # GeoClue can outlive Plasma indefinitely. Only signal the sole remaining
    # agent in a closing template session, never the whole UID.
    if [ "$attempt" -ge 5 ] && [ "$pids" = "${pids%%[!0-9]*}" ] &&
        [ "$(loginctl show-user "$source_uid" -p State --value 2>/dev/null)" = closing ] &&
        [ "$(pgrep -u "$source_uid")" = "$pids" ] &&
        [ "$(readlink "/proc/$pids/exe" 2>/dev/null)" = /usr/libexec/geoclue-2.0/demos/agent ]; then
        kill -TERM "$pids" 2>/dev/null || true
    fi
    [ "$attempt" -lt 30 ] || fail desktop_session_still_active 48
    sleep 1
done

usermod --login "$target_user" --home "$new_home" --move-home "$source_user" \
    >/dev/null 2>&1 || fail account_rename_failed 45

old_group=$(id -gn "$target_user") || fail primary_group_lookup_failed 46
if [ "$old_group" = "$source_user" ] && ! getent group "$target_user" >/dev/null 2>&1; then
    groupmod --new-name "$target_user" "$old_group" >/dev/null 2>&1 ||
        fail primary_group_rename_failed 47
fi

printf '%s\n' NOLAND_DESKTOP_USER_READY
