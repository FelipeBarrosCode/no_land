#!/bin/sh
# Rename only the unprivileged desktop account. SSH administration remains
# configured independently (normally as root).
set -eu
source_user="$1"
target_user="$2"

[ "$source_user" != root ] && [ "$target_user" != root ] || exit 41
source_entry=$(getent passwd "$source_user") || exit 42
source_uid=$(printf '%s\n' "$source_entry" | cut -d: -f3)
[ "$source_uid" -gt 0 ] || exit 41

if getent passwd "$target_user" >/dev/null 2>&1; then
    target_uid=$(id -u -- "$target_user" 2>/dev/null) || exit 43
    [ "$target_uid" = "$source_uid" ] || exit 43
    printf '%s\n' NOLAND_DESKTOP_USER_READY
    exit 0
fi

old_home=$(printf '%s\n' "$source_entry" | cut -d: -f6)
new_home="/home/$target_user"
[ "$old_home" != "$new_home" ] || exit 44
usermod --login "$target_user" --home "$new_home" --move-home "$source_user" || exit 45

old_group=$(id -gn "$target_user") || exit 46
if [ "$old_group" = "$source_user" ] && ! getent group "$target_user" >/dev/null 2>&1; then
    groupmod --new-name "$target_user" "$old_group" || exit 47
fi

printf '%s\n' NOLAND_DESKTOP_USER_READY
