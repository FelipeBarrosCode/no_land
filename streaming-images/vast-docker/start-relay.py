"""Pinned-SSH foreground relay supervisor; one bounded JSON line, then lease bytes.

No credentials in argv/output. EOF, stale lease, signal, or child exit tears down
only this session. This file is embedded by the desktop, not installed remotely.
"""
import base64
import json
import os
import select
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

BINARY = "/opt/noland/docker-relay/noland-docker-relay"
MAX_HEADER = 192 * 1024
LIFETIME = 28800
LEASE = 12
FILES = ("certificate", "private-key", "peer-issuer", "peer-leaf")


def read_header(fd):
    # Avoid buffered read-ahead swallowing the first lease byte.
    data = bytearray()
    deadline = time.monotonic() + 20
    while len(data) < MAX_HEADER:
        remaining = deadline - time.monotonic()
        if remaining <= 0 or not select.select([fd], [], [], remaining)[0]:
            raise ValueError("header timeout")
        byte = os.read(fd, 1)
        if not byte:
            raise ValueError("header EOF")
        if byte == b"\n":
            return json.loads(data)
        data.extend(byte)
    raise ValueError("header too large")


def decode_header(header):
    if set(header) != {"instance_id", "files"}:
        raise ValueError("invalid header")
    instance = header["instance_id"]
    if type(instance) is not int or not 0 < instance < 2**64:
        raise ValueError("invalid instance")
    if os.environ.get("CONTAINER_ID", str(instance)) != str(instance):
        raise ValueError("wrong instance")
    if set(header["files"]) != set(FILES):
        raise ValueError("invalid files")
    decoded = {}
    for name in FILES:
        value = base64.b64decode(header["files"][name], validate=True)
        if not 0 < len(value) <= 32768:
            raise ValueError("invalid DER size")
        decoded[name] = value
    return decoded


def supervise(files, fd, output, binary=BINARY, lease=LEASE, lifetime=LIFETIME):
    os.umask(0o077)
    child = None
    with tempfile.TemporaryDirectory(prefix="noland-relay-") as work:
        try:
            args = [binary]
            for name in FILES:
                path = Path(work, name)
                with path.open("xb") as handle:
                    handle.write(files[name])
                args.extend(["--" + name, str(path)])
            args.extend(["--lifetime-seconds", str(LIFETIME), "container", "--listen", "0.0.0.0:6240"])
            child = subprocess.Popen(args, stdin=subprocess.DEVNULL,
                                     stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                     start_new_session=True)
            output.write(b"READY1\n")
            output.flush()
            end = time.monotonic() + lifetime
            last = time.monotonic()
            while child.poll() is None:
                now = time.monotonic()
                if now >= end or now - last >= lease:
                    break
                if select.select([fd], [], [], min(0.2, lease, end - now))[0]:
                    data = os.read(fd, 64)
                    if not data or any(byte != 1 for byte in data):
                        break
                    last = time.monotonic()
        finally:
            if child is not None:
                # Kill the process group even if the immediate child already exited.
                try:
                    os.killpg(child.pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
                child.wait(timeout=3)


def main():
    def terminate(_signum, _frame):
        raise InterruptedError("session terminated")
    for sig in (signal.SIGHUP, signal.SIGTERM, signal.SIGINT):
        signal.signal(sig, terminate)
    try:
        if not (Path("/.dockerenv").exists() or Path("/run/.containerenv").exists()):
            return 1
        files = decode_header(read_header(sys.stdin.fileno()))
        supervise(files, sys.stdin.fileno(), sys.stdout.buffer)
        return 0
    except Exception:
        # Neither exception strings nor child output cross the SSH boundary.
        return 1


if __name__ == "__main__":
    sys.exit(main())
