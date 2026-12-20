"""Pinned-SSH stdin bridge to the managed container's local storage agent."""
import json
import os
from pathlib import Path
import pwd
import re
import socket
import stat
import struct
import sys


def trusted_json(path):
    info = path.lstat()
    if not stat.S_ISREG(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022 or info.st_size > 16384:
        raise RuntimeError("Untrusted managed session metadata")
    return json.loads(path.read_text())


def dispatch(call, request, expected):
    allowed = {"GetHealth", "GetRepositoryAdmissionStatus", "RenewStorageSession", "ListApps", "RefreshIndex", "ListRecentOperations",
               "ListDockerUploadApps", "GetUploadPreparation",
               "StartBackup", "ListCloudCatalog", "StartRestore",
               "GetOperationStatus", "CancelOperation", "RetryOperation",
               "PrepareDeletion", "StartDeletion"}
    method = request["method"]
    if method not in allowed:
        raise RuntimeError("Unsupported container storage operation")
    health = call({"id": "health", "method": "GetHealth", "params": {}}).get("result", {})
    if health.get("storage_mode") != "docker-on-demand" or health.get("pre_upload_sync_required") is not True:
        raise RuntimeError("Install the Docker sync-before-upload agent before uploading")
    if method in ("StartRestore", "RetryOperation") and health.get("scoped_restore_supported") is not True:
        raise RuntimeError("Update the Docker storage agent before syncing backup bundles")
    if expected and health.get("instance_id") != expected:
        raise RuntimeError("Storage agent session changed")
    if method == "GetHealth":
        return {"id": request["id"], "result": health}
    if not expected:
        raise RuntimeError("Storage agent identity is required")
    if method in ("PrepareDeletion", "StartDeletion"):
        params = request.get("params", {})
        if params.get("target") != "cloud":
            raise RuntimeError("Only cloud backup deletion is supported by the Docker bridge")
        if method == "StartDeletion" and params.get("confirmed") is not True:
            raise RuntimeError("Cloud backup deletion requires an explicitly confirmed preview")
    if method == "RetryOperation":
        operation_id = request["params"]["operation_id"]
        status = call({"id": "retry-check", "method": "GetOperationStatus",
                       "params": {"operation_id": operation_id, "projection": "progress"}})
        operation = status.get("result", {})
        if operation.get("operation_id") != operation_id or operation.get("kind") != "restore":
            raise RuntimeError("Only a verified restore can be retried through the Docker bridge")
    return call(request)


def main():
    instance = sys.argv[1]
    if not instance.isdecimal() or os.geteuid() != 0:
        raise RuntimeError("Invalid managed storage invocation")
    root = Path("/opt/noland/runtime")
    for path in (Path("/opt"), Path("/opt/noland"), root):
        info = path.lstat()
        if not stat.S_ISDIR(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022:
            raise RuntimeError("Untrusted managed session directory")
    manifest = trusted_json(root / "manifest.json")
    session = trusted_json(root / "runtime-session.json")
    name = manifest.get("user", "noland-stream")
    if not isinstance(name, str) or not re.fullmatch(r"[a-z_][a-z0-9_-]{2,31}", name):
        raise RuntimeError("Managed Docker username is invalid")
    user = pwd.getpwnam(name)
    if (str(manifest.get("instance_id")) != instance or session.get("uid") != user.pw_uid
            or session.get("gid") != user.pw_gid or session.get("home") != user.pw_dir
            or session.get("engine") != "proot" or session.get("display") != manifest.get("display")):
        raise RuntimeError("Managed session identity changed")
    payload = sys.stdin.buffer.read(262145)
    if len(payload) > 262144:
        raise RuntimeError("Storage request too large")
    envelope = json.loads(payload)
    request = envelope["request"]
    binary = Path("/usr/local/bin/noland-state-agent")
    info = binary.lstat()
    if not stat.S_ISREG(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022:
        raise RuntimeError("Untrusted storage agent")
    os.setgroups([])
    os.setgid(user.pw_gid)
    os.setuid(user.pw_uid)

    def call(value):
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as connection:
            connection.settimeout(900 if value["method"] == "PrepareDeletion" else 60)
            connection.connect("/run/noland/state-agent.sock")
            pid, uid, _ = struct.unpack("3i", connection.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
            if uid != user.pw_uid or Path(f"/proc/{pid}/exe").resolve() != binary:
                raise RuntimeError("Unexpected storage service identity")
            connection.sendall((json.dumps(value) + "\n").encode())
            connection.shutdown(socket.SHUT_WR)
            with connection.makefile("rb") as response:
                data = response.readline(8 * 1024 * 1024 + 1)
            if len(data) > 8 * 1024 * 1024:
                raise RuntimeError("Storage response too large")
            result = json.loads(data)
            if result.get("id") != value["id"]:
                raise RuntimeError("Mismatched storage response")
            return result

    print(json.dumps(dispatch(call, request, envelope.get("agentInstanceId"))))


if __name__ == "__main__":
    try:
        main()
    except Exception as error:
        print(json.dumps({"error": str(error)}), file=sys.stderr)
        sys.exit(1)
