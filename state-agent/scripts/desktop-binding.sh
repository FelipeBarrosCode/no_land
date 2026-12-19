# Shared by bootstrap and the desktop's SSH deployment probe (bash).
resolve_desktop_binding() {
  local account uid gid home
  [[ "$TARGET_USER" =~ ^[a-z_][a-z0-9_-]{2,31}$ ]] || return 1
  IFS=: read -r account _ uid gid _ home _ < <(getent passwd "$TARGET_USER") || return 1
  [[ "$account" == "$TARGET_USER" && "$uid" =~ ^[1-9][0-9]*$ && "$gid" =~ ^[1-9][0-9]*$ ]] || return 1
  # These values enter a systemd unit and a sed replacement. Do not interpret
  # specifiers, escapes, traversal or a home redirected through symlinks.
  [[ "$home" =~ ^/[a-zA-Z0-9._/-]+$ && -d "$home" && "$(realpath -e -- "$home")" == "$home" ]] || return 1
  [[ "$(stat -c %u -- "$home")" == "$uid" ]] || return 1
  TARGET_HOME="$home"
  TARGET_UID="$uid"
  TARGET_GROUP="$(id -gn "$TARGET_USER")" || return 1
  [[ "$TARGET_GROUP" =~ ^[a-zA-Z_][a-zA-Z0-9_-]*$ ]]
}

desktop_binding_matches() {
  local unit=noland-state-agent.service pid
  pid="$(systemctl show -p MainPID --value "$unit")" || return 1
  [[ "$pid" =~ ^[1-9][0-9]*$ ]] || return 1
  [[ "$(systemctl show -p User --value "$unit")" == "$TARGET_USER" ]] || return 1
  [[ "$(systemctl show -p Group --value "$unit")" == "$TARGET_GROUP" ]] || return 1
  [[ "$(awk '/^Uid:/ {print $3}' "/proc/$pid/status")" == "$TARGET_UID" ]] || return 1
  [[ "$(stat -c %u "$NOLAND_STATE_ROOT")" == "$TARGET_UID" ]] || return 1
  [[ -S "$NOLAND_RUN_ROOT/state-agent.sock" && "$(stat -c %u "$NOLAND_RUN_ROOT/state-agent.sock")" == "$TARGET_UID" ]] || return 1
  grep -zFxq -- "NOLAND_HOME=$TARGET_HOME" "/proc/$pid/environ"
}
