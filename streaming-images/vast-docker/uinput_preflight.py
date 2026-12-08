"""Read-only uinput ABI preflight; not a pipeline or admission result."""

import errno
import json
import os
import signal
import stat
import struct
import sys
import time
import uuid

NODE = "/dev/uinput"
REGISTRATION = "/sys/class/misc/uinput"
DEVICE_LINK = "/sys/dev/char/10:223"
DEVICE_NUMBER = (10, 223)
# Linux x86-64 _IOR('U', 45, unsigned int); pin and sources in README.md.
UI_GET_VERSION = 0x8004552D
MIN_ABI = 5
TIMEOUT_SECONDS = 2.0


def _io_failure(error, step):
    if error.errno in (errno.EACCES, errno.EPERM):
        return "permission_denied", f"{step}_denied", None
    if step == "node" and error.errno == errno.ENOENT:
        return "unsupported", "node_absent", None
    if step == "registration" and error.errno in (errno.ENOENT, errno.ENOTDIR):
        return "not_tested", "registration_not_visible", None
    if step == "write_open" and error.errno in (errno.ENODEV, errno.ENXIO):
        return "unsupported", "write_open_device_unavailable", None
    if step == "write_open" and error.errno == errno.ENOENT:
        return "not_tested", "pinned_device_reference_unavailable", None
    if step == "version_query" and error.errno in (errno.ENOSYS, errno.ENOTTY, errno.EOPNOTSUPP):
        return "unsupported", "version_query_unavailable", None
    return "transient_error", f"{step}_failed", None


def check_uinput():
    if sys.platform != "linux" or os.uname().machine != "x86_64":
        return "not_tested", "abi_out_of_scope", None
    if os.getuid() == 0 or os.geteuid() == 0:
        return "not_tested", "root_caller_out_of_scope", None

    import fcntl

    step = "node"
    try:
        node_fd = os.open(NODE, os.O_PATH | os.O_NOFOLLOW | os.O_CLOEXEC)
        try:
            info = os.fstat(node_fd)
            if stat.S_ISLNK(info.st_mode):
                return "not_tested", "node_is_symlink", None
            if not stat.S_ISCHR(info.st_mode) or (
                os.major(info.st_rdev), os.minor(info.st_rdev)
            ) != DEVICE_NUMBER:
                return "unsupported", "wrong_device_node", None

            # Don't open a stale/static device node that could request kernel
            # module autoload. Missing or masked sysfs is inconclusive.
            step = "registration"
            registered = os.stat(REGISTRATION)
            if not stat.S_ISDIR(registered.st_mode) or not os.path.samestat(
                registered, os.stat(DEVICE_LINK)
            ):
                return "not_tested", "registration_not_verified", None

            # Use the verified inode, not a second path lookup in /dev.
            step = "write_open"
            fd = os.open(f"/proc/self/fd/{node_fd}", os.O_WRONLY | os.O_NONBLOCK | os.O_CLOEXEC)
            try:
                if not os.path.samestat(info, os.fstat(fd)):
                    return "not_tested", "pinned_device_reference_mismatch", None
                step = "version_query"
                reply = bytearray(4)
                if fcntl.ioctl(fd, UI_GET_VERSION, reply, True) != 0:
                    return "transient_error", "unexpected_ioctl_result", None
                (abi,) = struct.unpack("=I", reply)
            finally:
                os.close(fd)
        finally:
            os.close(node_fd)
    except OSError as error:
        return _io_failure(error, step)

    if abi < MIN_ABI:
        return "unsupported", "abi_below_probe_minimum", abi
    return "pass", "write_open_and_version_query_succeeded", abi


class _Deadline(Exception):
    pass


def _on_deadline(_signum, _frame):
    raise _Deadline


def _bounded_check():
    if sys.platform != "linux":
        return "not_tested", "abi_out_of_scope", None
    previous = signal.signal(signal.SIGALRM, _on_deadline)
    try:
        signal.setitimer(signal.ITIMER_REAL, TIMEOUT_SECONDS)
        return check_uinput()
    except _Deadline:
        return "transient_error", "deadline_exceeded", None
    except Exception:
        # Do not serialize exception text, paths, user IDs or environment.
        return "transient_error", "probe_failed", None
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
        signal.signal(signal.SIGALRM, previous)


def main():
    start = time.monotonic_ns()
    if len(sys.argv) != 1:
        status, reason, abi = "not_tested", "unexpected_arguments", None
    else:
        try:
            status, reason, abi = _bounded_check()
        except KeyboardInterrupt:
            return 130
    print(json.dumps({
        "stage": "environment_preflight",
        "checkId": "uinput_open_version",
        "probeVersion": 1,
        "runId": uuid.uuid4().hex,
        "scope": "calling_process_only",
        "status": status,
        "reason": reason,
        "expectedMinimumAbi": MIN_ABI,
        "observedAbi": abi,
        "durationMs": (time.monotonic_ns() - start) // 1_000_000,
        "admissionEvidence": False,
    }, separators=(",", ":")))
    return 0 if status == "pass" else 1


if __name__ == "__main__":
    sys.exit(main())
