# Arguments: nonce, byte length, SHA-256. The pinned artifact arrives over SSH stdin.
set -eu
umask 077

report() { printf 'NOLAND_RELAY_SMOKE_V1 %s %s\n' "$1" "$2"; }
nonce=$1
if [ ! -f /.dockerenv ] && [ ! -f /run/.containerenv ]; then
    report "$nonce" not_container
    exit 0
fi
for tool in timeout mktemp head wc sha256sum chmod rm; do
    if ! command -v "$tool" >/dev/null 2>&1; then
        report "$nonce" missing_tool
        exit 0
    fi
done
if ! work=$(mktemp -d /tmp/noland-relay-smoke.XXXXXXXX); then
    report "$nonce" temp_failed
    exit 0
fi
trap 'rm -rf -- "$work"' EXIT
trap 'exit 1' HUP INT TERM
artifact=$work/noland-docker-relay
if ! timeout --kill-after=3s 45s head -c "$(( $2 + 1 ))" > "$artifact" ||
   [ "$(wc -c < "$artifact")" -ne "$2" ]; then
    report "$nonce" size_mismatch
    exit 0
fi
if ! printf '%s  %s\n' "$3" "$artifact" | sha256sum -c - >/dev/null 2>&1; then
    report "$nonce" checksum_mismatch
    exit 0
fi
if ! chmod 700 "$artifact" || ! timeout --kill-after=1s 5s "$artifact" --check-runtime >/dev/null 2>&1; then
    report "$nonce" exec_failed
    exit 0
fi
report "$nonce" pass
