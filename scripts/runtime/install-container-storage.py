"""Install a verified development state-agent build into a managed Docker session.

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
import uuid


def trusted_file(path):
    info = path.lstat()
    if not stat.S_ISREG(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022:
        raise RuntimeError(f"Untrusted managed file: {path}")
    return path


def install(instance, source, digest):
    if os.geteuid() != 0 or not instance.isdecimal():
        raise RuntimeError("Managed storage installation requires root and a rental ID")
    root = Path("/opt/noland/runtime")
    manifest = json.loads(trusted_file(root / "manifest.json").read_text())
    session = json.loads(trusted_file(root / "runtime-session.json").read_text())
    user = pwd.getpwnam("noland-stream")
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
    previous = trusted_file(conf).read_text() if conf.exists() else None
    if previous:
        if ("command=/usr/local/bin/noland-state-agent\n" not in previous
                or "user=noland-stream\n" not in previous):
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
user=noland-stream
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
    subprocess.run(["supervisorctl", "reread"], check=True)
    subprocess.run(["supervisorctl", "update", "noland-state-agent"], check=True)
    # update restarts when config changed; identical config needs a binary restart.
    if previous == text:
        subprocess.run(["supervisorctl", "restart", "noland-state-agent"], check=True)
    subprocess.run(["supervisorctl", "status", "noland-state-agent"], check=True)
    print(json.dumps({"rentalId": instance, "agentInstanceId": identity,
                      "storageMode": "docker-on-demand", "binarySha256": digest}))


if __name__ == "__main__":
    install(*sys.argv[1:])
