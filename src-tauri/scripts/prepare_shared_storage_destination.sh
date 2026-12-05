#!/usr/bin/env bash
# rclone config is supplied through stdin, never as an SSH argument.
set -u
umask 077
mode=$1
backend=$2
base=$3
destination=$4
marker=$5
scratch=$(mktemp -d /tmp/noland-storage-probe.XXXXXXXX) || exit 20
trap 'rm -rf -- "$scratch"' EXIT
trap 'exit 20' HUP INT TERM
cat > "$scratch/rclone.conf" || exit 20
run_rclone() {
  rclone --config "$scratch/rclone.conf" --log-level ERROR "$@" 2> "$scratch/rclone-error"
}

# A restricted key may only be able to list the saved prefix. Consult the
# bucket root only to distinguish a missing prefix from a missing bucket.
run_rclone lsf --max-depth 1 -- "$destination" > /dev/null
status=$?
if [[ $destination != "$base" ]] && (( status == 3 || status == 4 )); then
  run_rclone lsf --max-depth 1 -- "$base" > /dev/null
  status=$?
fi
# Never infer absence from a denied listing.
if (( status != 0 )); then
  if [[ $mode != prepare ]] || (( status != 3 && status != 4 )); then
    exit 21
  fi
  run_rclone mkdir -- "$base" > /dev/null || exit 22
  run_rclone lsf --max-depth 1 -- "$base" > /dev/null || exit 21
fi

# In normal probes, creation of a deleted bucket/container is not permitted
# on backends with an explicit no-create switch. B2 has no equivalent flag.
case "$backend" in
  s3) no_create=(--s3-no-check-bucket) ;;
  'google cloud storage') no_create=(--gcs-no-check-bucket) ;;
  azureblob) no_create=(--azureblob-no-check-container) ;;
  *) no_create=() ;;
esac

# For object providers, this write creates a key under the selected prefix,
# not a separate folder. Delete only the exact probe object.
remote_probe="${destination%/}/.noland-healthcheck/${marker}.txt"
printf '%s' "$marker" > "$scratch/probe.txt" || exit 20
if ! run_rclone copyto ${no_create[@]+"${no_create[@]}"} -- "$scratch/probe.txt" "$remote_probe" > /dev/null; then
  exit 23
fi
if ! run_rclone cat --count "$((${#marker} + 1))" -- "$remote_probe" > "$scratch/read.txt" ||
   ! cmp -s "$scratch/probe.txt" "$scratch/read.txt"; then
  run_rclone deletefile -- "$remote_probe" > /dev/null || true
  exit 24
fi
run_rclone deletefile -- "$remote_probe" > /dev/null || exit 25
printf '%s\n' NOLAND_STORAGE_DESTINATION_VERIFIED
