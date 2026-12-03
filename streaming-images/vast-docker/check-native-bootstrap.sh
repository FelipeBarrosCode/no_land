#!/bin/sh
# Run each check under the identity and policy of the service that uses it.
set -eu

case ${1:-} in
    input)
        exec timeout --kill-after=1s 4s python3 -I -B "$(dirname "$0")/uinput_preflight.py"
        ;;
    kernel-wireguard|tun)
        mode=$1
        for tool in python3 ip; do
            if ! command -v "$tool" >/dev/null 2>&1; then
                printf 'Missing image dependency: %s\n' "$tool" >&2
                exit 1
            fi
        done
        if [ "$mode" = kernel-wireguard ] && ! command -v wg >/dev/null 2>&1; then
            printf '%s\n' 'Missing image dependency: wg' >&2
            exit 1
        fi
        exec timeout --kill-after=1s 4s python3 -I -B - "$mode" <<'PY'
import os
import stat
import sys


def fail(message):
    print(message, file=sys.stderr)
    raise SystemExit(1)


try:
    with open('/proc/self/status', encoding='ascii') as status:
        mask = next(int(line.split()[1], 16) for line in status if line.startswith('CapEff:'))
except (OSError, ValueError, StopIteration):
    fail('Cannot verify the network process capability set.')

if not mask & (1 << 12):  # Linux CAP_NET_ADMIN
    fail('The network process lacks effective CAP_NET_ADMIN; check the container launch policy.')

if sys.argv[1] == 'tun':
    path = '/dev/net/tun'

    def is_tun(info):
        return (stat.S_ISCHR(info.st_mode)
                and os.major(info.st_rdev) == 10 and os.minor(info.st_rdev) == 200)

    try:
        if not is_tun(os.lstat(path)):
            fail('/dev/net/tun is not the expected character device (10:200).')
        fd = os.open(path, os.O_RDWR | os.O_NOFOLLOW | os.O_CLOEXEC)
        try:
            if not is_tun(os.fstat(fd)):
                fail('The opened file is not the TUN device.')
        finally:
            os.close(fd)
    except FileNotFoundError:
        fail('/dev/net/tun is not exposed; request it at container launch.')
    except OSError:
        fail('The network process cannot open /dev/net/tun; check device policy and permissions.')
    print('TUN opens and CAP_NET_ADMIN is effective; no interface or tunnel was tested.')
else:
    print('Kernel WireGuard tools found and CAP_NET_ADMIN is effective; no interface or tunnel was tested.')
PY
        ;;
    *)
        printf 'Usage: %s input|kernel-wireguard|tun\n' "$0" >&2
        exit 2
        ;;
esac
