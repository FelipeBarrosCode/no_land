"""Install a verified state-agent build into a managed Docker session.

Usage: python3 install-container-storage.py RENTAL_ID BINARY SHA256
The binary must already be built and tested for this container. This installer
updates only the separate noland-state-agent Supervisor service.
"""
import hashlib
import json
import os
from pathlib import Path
import pwd
import re
import shutil
import stat
import subprocess
import sys
import time
import uuid


def trusted_file(path):
    info = path.lstat()
    if not stat.S_ISREG(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022:
        raise RuntimeError(f"Untrusted managed file: {path}")
    return path


HEALTH_PROBE = r'''
import json, os, socket, struct, sys
from pathlib import Path
uid, gid, binary = int(sys.argv[1]), int(sys.argv[2]), Path(sys.argv[3])
os.setgroups([])
os.setgid(gid)
os.setuid(uid)
with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as connection:
    connection.settimeout(3)
    connection.connect("/run/noland/state-agent.sock")
    pid, peer_uid, _ = struct.unpack("3i", connection.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
    if peer_uid != uid or Path(f"/proc/{pid}/exe").resolve() != binary:
        raise RuntimeError("Unexpected storage service identity")
    connection.sendall(b'{"id":"install-health","method":"GetHealth","params":{}}\n')
    connection.shutdown(socket.SHUT_WR)
    with connection.makefile("rb") as stream:
        data = stream.readline(65537)
    if len(data) > 65536:
        raise RuntimeError("Storage health response is oversized")
    response = json.loads(data)
    if response.get("id") != "install-health" or not isinstance(response.get("result"), dict):
        raise RuntimeError("Invalid storage health response")
    print(json.dumps(response["result"]))
'''


def health(user, binary):
    # Container root need not have CAP_SYS_PTRACE over a different uid. Verify
    # the peer's executable as its actual uid, just like the normal RPC bridge.
    result = subprocess.run([sys.executable, "-I", "-c", HEALTH_PROBE,
                             str(user.pw_uid), str(user.pw_gid), str(binary)],
                            capture_output=True, text=True, timeout=5)
    if result.returncode:
        raise OSError("Storage health probe failed")
    return json.loads(result.stdout)


def ready(value, identity):
    return (value.get("instance_id") == identity
            and value.get("agent_api_version") == 23
            and value.get("storage_mode") == "docker-on-demand"
            and value.get("pre_upload_sync_required") is True
            and value.get("scoped_restore_supported") is True)


def deployment_needed(current, identity, same_binary, same_config):
    if same_binary and same_config and current is not None and ready(current, identity):
        return False
    if current is not None and current.get("active_operations") != 0:
        raise RuntimeError("Wait for active Shared Storage operations before updating the agent")
    return True


def ensure_games_directory(user):
    # Provision one standard directory as its owner, beneath an existing home.
    # Restore itself must never recreate a missing user/core parent.
    script = r'''
import os, stat, sys
uid, gid, home = int(sys.argv[1]), int(sys.argv[2]), sys.argv[3]
os.setgroups([])
os.setgid(gid)
os.setuid(uid)
home_fd = os.open(home, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
try:
    info = os.fstat(home_fd)
    if info.st_uid != uid or info.st_mode & 0o022:
        raise RuntimeError("Managed home ownership changed")
    try:
        os.mkdir("Games", 0o700, dir_fd=home_fd)
    except FileExistsError:
        pass
    games_fd = os.open("Games", os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=home_fd)
    try:
        info = os.fstat(games_fd)
        if info.st_uid != uid or info.st_mode & 0o022:
            raise RuntimeError("Managed Games directory ownership changed")
    finally:
        os.close(games_fd)
finally:
    os.close(home_fd)
'''
    subprocess.run([sys.executable, "-I", "-c", script,
                    str(user.pw_uid), str(user.pw_gid), user.pw_dir], check=True, timeout=5)


def install(instance, source, digest):
    if os.geteuid() != 0 or not instance.isdecimal():
        raise RuntimeError("Managed storage installation requires root and a rental ID")
    root = Path("/opt/noland/runtime")
    manifest = json.loads(trusted_file(root / "manifest.json").read_text())
    session = json.loads(trusted_file(root / "runtime-session.json").read_text())
    name = manifest.get("user", "noland-stream")
    if not isinstance(name, str) or not re.fullmatch(r"[a-z_][a-z0-9_-]{2,31}", name):
        raise RuntimeError("Managed Docker username is invalid")
    user = pwd.getpwnam(name)
    if (str(manifest["instance_id"]) != instance or session["version"] != 1
            or session["engine"] != "proot" or session["uid"] != user.pw_uid
            or session["gid"] != user.pw_gid or session["home"] != user.pw_dir
            or user.pw_dir != str(root / "session")):
        raise RuntimeError("Managed Docker session identity changed")
    source = trusted_file(Path(source))
    with source.open("rb") as stream:
        actual = hashlib.file_digest(stream, "sha256").hexdigest()
    if not re.fullmatch(r"[0-9a-f]{64}", digest) or actual != digest:
        raise RuntimeError("State-agent artifact digest mismatch")
    if not shutil.which("rclone"):
        raise RuntimeError("Install rclone before the Shared Storage agent")
    ensure_games_directory(user)
    for directory in (Path("/var/lib/noland"), Path("/var/lib/noland/state"), Path("/run/noland")):
        directory.mkdir(mode=0o750, exist_ok=True)
        info = directory.lstat()
        if not stat.S_ISDIR(info.st_mode) or info.st_uid not in (0, user.pw_uid) or info.st_mode & 0o022:
            raise RuntimeError(f"Untrusted storage directory: {directory}")
        parent = directory == Path("/var/lib/noland")
        os.chown(directory, 0 if parent else user.pw_uid, user.pw_gid)
        directory.chmod(0o750 if parent else 0o700)
    conf = Path("/etc/supervisor/conf.d/noland-state-agent.conf")
    binary = Path("/usr/local/bin/noland-state-agent")
    # Supervisor opens its logfile before applying the program's umask. Create
    # it privately so subsequent desktop recovery accepts the control directory.
    control = root / "control"
    for directory in (root.parent.parent, root.parent, root, control):
        info = directory.lstat()
        if not stat.S_ISDIR(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022:
            raise RuntimeError("Untrusted managed control directory")
    fd = os.open(control / "state-agent.log",
                 os.O_WRONLY | os.O_CREAT | os.O_APPEND | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600)
    try:
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or info.st_uid != 0 or info.st_nlink != 1 or info.st_mode & 0o022:
            raise RuntimeError("Untrusted storage log")
        os.fchmod(fd, 0o600)
    finally:
        os.close(fd)
    previous = trusted_file(conf).read_text() if conf.exists() else None
    if previous:
        if ("command=/usr/local/bin/noland-state-agent\n" not in previous
                or f"user={user.pw_name}\n" not in previous):
            raise RuntimeError("Existing storage service requires manual review")
        match = re.search(r'NOLAND_INSTANCE_ID="([^"]+)"', previous)
        identity = str(uuid.UUID(match[1])) if match else str(uuid.uuid4())
    else:
        identity = str(uuid.uuid4())
    environment = {
        "HOME": user.pw_dir, "USER": user.pw_name, "LOGNAME": user.pw_name,
        "PATH": "/usr/local/bin:/usr/bin:/bin", "LANG": "C.UTF-8",
        "NOLAND_HOME": user.pw_dir, "NOLAND_STATE_ROOT": "/var/lib/noland/state",
        "NOLAND_RUN_ROOT": "/run/noland", "NOLAND_INSTANCE_ID": identity,
        "NOLAND_STORAGE_MODE": "docker-on-demand",
        "XDG_CONFIG_HOME": session["xdgConfigHome"], "XDG_DATA_HOME": session["xdgDataHome"],
        "XDG_STATE_HOME": session["xdgStateHome"], "XDG_CACHE_HOME": user.pw_dir + "/cache",
        "XDG_DATA_DIRS": session["xdgDataHome"] + ":/usr/local/share:/usr/share",
    }
    if any(any(c in value for c in ('"', "%", "\n", "\r")) for value in environment.values()):
        raise RuntimeError("Invalid storage environment")
    text = """[program:noland-state-agent]
command=/usr/local/bin/noland-state-agent
user=""" + user.pw_name + """
directory=/opt/noland/runtime/session
autostart=true
autorestart=unexpected
startsecs=2
startretries=3
stopasgroup=true
killasgroup=true
umask=0077
redirect_stderr=true
stdout_logfile=/opt/noland/runtime/control/state-agent.log
stdout_logfile_maxbytes=5000000
stdout_logfile_backups=2
environment=""" + ",".join(f'{key}="{value}"' for key, value in environment.items()) + "\n"
    current = None
    same_binary = False
    if binary.exists():
        trusted_file(binary)
        with binary.open("rb") as stream:
            same_binary = hashlib.file_digest(stream, "sha256").hexdigest() == digest
        try:
            current = health(user, binary)
        except (OSError, ValueError):
            status = subprocess.run(["supervisorctl", "status", "noland-state-agent"],
                                    capture_output=True, text=True, timeout=10)
            if any(word in status.stdout.split() for word in ("RUNNING", "STARTING", "STOPPING")):
                raise RuntimeError("Running storage agent health is unavailable; retry before updating")
    if not deployment_needed(current, identity, same_binary, previous == text):
        print(json.dumps({"rentalId": instance, "agentInstanceId": identity,
                          "storageMode": "docker-on-demand", "binarySha256": digest, "reused": True}))
        return
    # Retain the previous installation for a manual rollback without touching data.
    generation = uuid.uuid4().hex
    if binary.exists():
        trusted_file(binary)
        shutil.copy2(binary, root / "control" / f"state-agent-{generation}.previous")
    if previous:
        backup = root / "control" / f"state-agent-{generation}.conf.previous"
        backup.write_text(previous)
        backup.chmod(0o600)
    pending = binary.with_name(f".noland-state-agent-{generation}")
    shutil.copyfile(source, pending)
    pending.chmod(0o755)
    os.replace(pending, binary)
    pending_conf = conf.with_name(f".noland-state-agent-{generation}.pending")
    with pending_conf.open("x") as stream:
        os.fchmod(stream.fileno(), 0o600)
        stream.write(text)
    os.replace(pending_conf, conf)
    subprocess.run(["supervisorctl", "reread"], check=True, timeout=20)
    subprocess.run(["supervisorctl", "update", "noland-state-agent"], check=True, timeout=30)
    # update restarts when config changed; identical config needs a binary restart.
    if previous == text:
        subprocess.run(["supervisorctl", "restart", "noland-state-agent"], check=True, timeout=30)
    subprocess.run(["supervisorctl", "status", "noland-state-agent"], check=True, timeout=10)
    deadline = time.monotonic() + 30
    while True:
        try:
            if ready(health(user, binary), identity):
                break
        except (OSError, ValueError):
            pass
        if time.monotonic() >= deadline:
            raise RuntimeError("Shared Storage agent did not become ready within 30 seconds")
        time.sleep(0.5)
    print(json.dumps({"rentalId": instance, "agentInstanceId": identity,
                      "storageMode": "docker-on-demand", "binarySha256": digest}))


if __name__ == "__main__":
    import fcntl
    root = Path("/opt/noland/runtime/control")
    for path in (Path("/opt"), root.parent.parent, root.parent, root):
        info = path.lstat()
        if not stat.S_ISDIR(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022:
            raise RuntimeError("Untrusted managed storage installation directory")
    fd = os.open(root / "storage-install.lock", os.O_WRONLY | os.O_CREAT | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, "w") as lock:
        info = os.fstat(lock.fileno())
        if not stat.S_ISREG(info.st_mode) or info.st_uid != 0 or info.st_nlink != 1 or info.st_mode & 0o077:
            raise RuntimeError("Untrusted storage installation lock")
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        install(*sys.argv[1:])
