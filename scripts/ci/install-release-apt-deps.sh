#!/usr/bin/env bash
# Release builders use Ubuntu mirrors that can drop a package version between
# refreshing the index and downloading it. Refresh again before retrying.
set -euo pipefail

for attempt in 1 2 3; do
  if sudo apt-get -o Acquire::Retries=2 -o Acquire::http::No-Cache=true \
      -o APT::Update::Error-Mode=any update &&
    sudo apt-get -o Acquire::Retries=2 install -y "$@"; then
    exit 0
  fi
  if (( attempt < 3 )); then
    echo "APT attempt $attempt failed; refreshing package indexes before retry."
    sleep "$((attempt * 10))"
  fi
done
exit 1
