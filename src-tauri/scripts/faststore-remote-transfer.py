"""Run a disposable FastStore transfer as the cloud PC's desktop user."""

import hashlib
import http.client
import json
import os
import pwd
import re
import secrets
import signal
import stat
import sys
import time
from contextlib import closing, contextmanager
from urllib.parse import urlsplit

MAX_BYTES = 64 * 1024 * 1024
CONTENT_TYPE = "application/octet-stream"
HASH_HEADER = "x-amz-meta-sha256"
DIRECTORY_FLAGS = os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW


class TransferError(Exception):
    pass


@contextmanager
def downloads(home_path, create=False):
    home = os.open(home_path, DIRECTORY_FLAGS)
    try:
        if create:
            try:
                os.mkdir("Downloads", 0o700, dir_fd=home)
            except FileExistsError:
                pass
        directory = os.open("Downloads", DIRECTORY_FLAGS, dir_fd=home)
        try:
            yield directory
        finally:
            os.close(directory)
    finally:
        os.close(home)


def snapshot(directory, name):
    try:
        if not stat.S_ISREG(os.stat(name, dir_fd=directory, follow_symlinks=False).st_mode):
            raise TransferError("bad_file")
        descriptor = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=directory)
        with os.fdopen(descriptor, "rb") as source:
            before = os.fstat(source.fileno())
            if not stat.S_ISREG(before.st_mode) or not 1 <= before.st_size <= MAX_BYTES:
                raise TransferError("bad_file")
            data = source.read(before.st_size + 1)
            after = os.fstat(source.fileno())
            if (len(data), after.st_size, after.st_mtime_ns, after.st_ctime_ns) != (
                before.st_size, before.st_size, before.st_mtime_ns, before.st_ctime_ns
            ):
                raise TransferError("bad_file")
    except OSError:
        raise TransferError("bad_file") from None
    return data, hashlib.sha256(data).hexdigest()


def report(size, started, digest):
    return {
        "sizeBytes": size,
        "elapsedMs": max(1, int((time.monotonic() - started) * 1000)),
        "sha256": digest,
    }


@contextmanager
def request(url, method, headers, body=None):
    # The native app validates the exact signed bucket, account slot, expiry and
    # headers. Use the original request target, with TLS and no redirects/proxy.
    target = urlsplit(url)
    if (target.scheme != "https"
            or not re.fullmatch(r"[0-9a-f]{32}\.r2\.cloudflarestorage\.com", target.netloc)
            or not re.fullmatch(r"/faststore-staging-transfers/faststore-transfer-test/[0-9a-f]{64}/latest", target.path)
            or not target.query or target.fragment):
        raise TransferError("unavailable")
    with closing(http.client.HTTPSConnection(target.hostname, timeout=30)) as connection:
        connection.request(method, target.path + "?" + target.query, body=body, headers=headers)
        with connection.getresponse() as response:
            yield response


def upload(args, data, digest):
    if len(data) != args["sizeBytes"] or digest != args["sha256"]:
        raise TransferError("source_changed")
    started = time.monotonic()
    try:
        with request(args["url"], "PUT", {
            "Content-Length": str(len(data)),
            "Content-Type": CONTENT_TYPE,
            "x-amz-content-sha256": digest,
            HASH_HEADER: digest,
        }, data) as response:
            if response.status != 200:
                raise TransferError("upload_unconfirmed")
    except (OSError, http.client.HTTPException):
        raise TransferError("upload_unconfirmed") from None
    return report(len(data), started, digest)


def download(directory, name, url):
    try:
        os.stat(name, dir_fd=directory, follow_symlinks=False)
    except FileNotFoundError:
        pass
    else:
        raise TransferError("destination_exists")

    temp = ".faststore-" + secrets.token_hex(16)
    descriptor = os.open(temp, os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600, dir_fd=directory)
    try:
        with os.fdopen(descriptor, "wb") as output:
            started = time.monotonic()
            try:
                with request(url, "GET", {"Accept-Encoding": "identity"}) as response:
                    if response.status == 404:
                        raise TransferError("no_file")
                    if response.status != 200:
                        raise TransferError("download_failed")
                    size = response.getheader("Content-Length", "")
                    expected = response.getheader(HASH_HEADER, "")
                    if (response.getheader("Content-Range") is not None
                            or response.getheader("Content-Encoding", "identity") != "identity"
                            or response.getheader("Content-Type") != CONTENT_TYPE
                            or not re.fullmatch(r"[0-9]{1,8}", size)
                            or not 1 <= int(size) <= MAX_BYTES
                            or not re.fullmatch(r"[0-9a-f]{64}", expected)):
                        raise TransferError("integrity")
                    size = int(size)
                    remaining = size
                    digest = hashlib.sha256()
                    while remaining:
                        chunk = response.read(min(remaining, 128 * 1024))
                        if not chunk:
                            raise TransferError("integrity")
                        remaining -= len(chunk)
                        digest.update(chunk)
                        try:
                            output.write(chunk)
                        except OSError:
                            raise TransferError("save_failed") from None
                    if response.read(1) or digest.hexdigest() != expected:
                        raise TransferError("integrity")
            except (OSError, http.client.HTTPException):
                raise TransferError("download_failed") from None
            result = report(size, started, expected)
            output.flush()
            os.fsync(output.fileno())
        try:
            os.link(temp, name, src_dir_fd=directory, dst_dir_fd=directory, follow_symlinks=False)
        except FileExistsError:
            raise TransferError("destination_exists") from None
        return result
    finally:
        os.unlink(temp, dir_fd=directory)


def dispatch(home_path, args):
    action, name = args["action"], args["name"]
    if (not name or name.startswith(".") or len(os.fsencode(name)) > 255
            or any(c in "/\\" or ord(c) < 32 or 127 <= ord(c) <= 159 for c in name)):
        raise TransferError("bad_file")
    try:
        with downloads(home_path, create=action == "download") as directory:
            if action == "download":
                return download(directory, name, args["url"])
            if action not in ("inspect", "upload"):
                raise TransferError("unavailable")
            data, digest = snapshot(directory, name)
            if action == "inspect":
                return {"sizeBytes": len(data), "sha256": digest}
            return upload(args, data, digest)
    except OSError:
        raise TransferError("save_failed" if action == "download" else "bad_file") from None


def deadline(_signal, _frame):
    raise TimeoutError()


if __name__ == "__main__":
    # Bound the whole request even if a peer keeps the socket barely active.
    signal.signal(signal.SIGALRM, deadline)
    signal.alarm(225)
    try:
        if os.geteuid() == 0:
            raise TransferError("remote_unavailable")
        home = pwd.getpwuid(os.getuid()).pw_dir
        reply = {"ok": dispatch(home, json.loads(sys.stdin.buffer.read(8192)))}
    except TransferError as error:
        reply = {"error": str(error)}
    except Exception:
        # HTTP exceptions and malformed input can carry the signed URL.
        reply = {"error": "remote_unavailable"}
    print(json.dumps(reply))
