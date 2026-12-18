"""No Land remote step supervisor. Requests arrive over SSH stdin, never argv."""
import json
import os
import pathlib
import platform
import pwd
import re
import selectors
import shutil
import signal
import subprocess
import sys
import time
import uuid

INTERPRETERS = {"bash": "bash", "sh": "sh", "python": "python3"}
LIMIT = 1024 * 1024


def environment(request):
    user = pwd.getpwnam(request["user"])
    if not user.pw_uid:
        raise ValueError("Invalid desktop identity")
    env = {"PATH": "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin",
           "LANG": "C.UTF-8"}
    if request.get("root"):
        if os.getuid() != 0:
            raise PermissionError("Administrator access unavailable")
    else:
        if os.getuid() == 0:
            os.initgroups(user.pw_name, user.pw_gid)
            os.setgid(user.pw_gid)
            os.setuid(user.pw_uid)
        if os.getuid() != user.pw_uid:
            raise PermissionError("Unexpected desktop identity")
        if request["backend"] == "docker":
            env.update(XDG_CONFIG_HOME=user.pw_dir + "/config", XDG_DATA_HOME=user.pw_dir + "/data",
                       XDG_CACHE_HOME=user.pw_dir + "/cache", XDG_RUNTIME_DIR=user.pw_dir + "/run")
    env.update(HOME=pwd.getpwuid(os.getuid()).pw_dir,
               USER=pwd.getpwuid(os.getuid()).pw_name,
               NOLAND_BACKEND=request["backend"],
               NOLAND_INSTANCE_ID=str(request["instance"]),
               NOLAND_DESKTOP_USER=user.pw_name,
               NOLAND_DESKTOP_HOME=user.pw_dir,
               NOLAND_WORKSPACE=user.pw_dir,
               NOLAND_SETUP_STEP_ID=request.get("step", ""),
               NOLAND_SETUP_RUN_ID=request.get("run", ""),
               DEBIAN_FRONTEND="noninteractive", PYTHONUNBUFFERED="1")
    env["LOGNAME"] = env["USER"]
    return env


def supervise(directory, request, env):
    """Keep enforcing the deadline if the client goes offline."""
    result = {"status": "failed", "message": "Supervisor failed"}
    process = None
    try:
        script = directory / "script"
        script.write_text(request["script"], encoding="utf-8")
        name = INTERPRETERS[request["interpreter"]]
        command = [name, str(script)]
        if request["validate"]:
            command = (["python3", "-c", "import sys;compile(open(sys.argv[1],'rb').read(),'script','exec')", str(script)]
                       if name == "python3" else [name, "-n", str(script)])
        deadline = time.monotonic() + request["timeout"]
        with (directory / "output").open("w", encoding="utf8") as output, selectors.DefaultSelector() as sel:
            process = subprocess.Popen(command, cwd=env["HOME"], env=env, start_new_session=True,
                                       stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            for pipe, channel in [(process.stdout, "stdout"), (process.stderr, "stderr")]:
                sel.register(pipe, selectors.EVENT_READ, channel)
            reason = None
            error_line = None
            buffers = {"stdout": b"", "stderr": b""}
            while sel.get_map() or process.poll() is None:
                if (directory / "cancel").exists() or time.monotonic() >= deadline:
                    reason = "cancelled" if (directory / "cancel").exists() else "timedOut"
                    try:
                        os.killpg(process.pid, signal.SIGTERM)
                        time.sleep(1)
                        os.killpg(process.pid, signal.SIGKILL)
                    except (ProcessLookupError, PermissionError):
                        # Some kernels report EPERM for a process group with only
                        # zombies. Never claim cancellation if the child is alive.
                        if process.poll() is None:
                            raise
                    break
                for key, _ in sel.select(.15):
                    chunk = os.read(key.fd, 8192)
                    if not chunk:
                        sel.unregister(key.fileobj)
                    data = buffers[key.data] + chunk
                    lines = data.splitlines(keepends=True)
                    buffers[key.data] = b""
                    if chunk and lines and not lines[-1].endswith((b"\n", b"\r")) and len(lines[-1]) < 16384:
                        buffers[key.data] = lines.pop()
                    if lines and output.tell() < LIMIT:
                        text = b"".join(lines).decode("utf8", "replace")
                        if key.data == "stderr":
                            matches = re.findall(r'(?:script", line |script: (?:line )?)(\d{1,8})', text)
                            if matches:
                                error_line = int(matches[-1])
                        output.write(json.dumps({key.data: text}) + "\n")
                        if output.tell() >= LIMIT:
                            output.write(json.dumps({"stderr": "\n[Output truncated at 1 MiB]\n"}) + "\n")
                        output.flush()
            code = process.wait(timeout=5)
            result = {"status": reason or ("succeeded" if code == 0 else "failed"), "exitCode": code}
            if error_line and code:
                result["line"] = error_line
    except OSError as exc:
        result["message"] = exc.strerror
    finally:
        (directory / "script").unlink(missing_ok=True)
        tmp = directory / "result.tmp"
        tmp.write_text(json.dumps(result))
        tmp.replace(directory / "result")


def main(request):
    os.umask(0o077)
    env = environment(request)
    if request.get("inspect"):
        print(json.dumps(dict(backend=request["backend"], desktopUser=request["user"],
                              home=env["NOLAND_DESKTOP_HOME"], architecture=platform.machine(),
                              os=platform.freedesktop_os_release().get("PRETTY_NAME") if hasattr(platform, "freedesktop_os_release") else platform.system(),
                              systemd=os.path.isdir("/run/systemd/system"),
                              tools={k: shutil.which(k) for k in ("bash", "sh", "python3", "apt-get", "sudo", "nvidia-smi")})))
        return
    base = pathlib.Path("/tmp") / ("noland-custom-setup-" + str(os.getuid()))
    base.mkdir(mode=0o700, exist_ok=True)
    if base.is_symlink() or base.stat().st_uid != os.getuid() or base.stat().st_mode & 0o077:
        raise PermissionError("Unsafe setup directory")
    directory = base / str(uuid.UUID(request["attempt"]))
    if request.get("resume") and not directory.is_dir():
        print(json.dumps({"status": "failed", "message": "Remote receipt missing. Check for partial changes before manually retrying.", "unknown": True}))
        return
    if not request.get("resume"):
        directory.mkdir()
        child = os.fork()
        if not child:
            os.setsid()
            with open(os.devnull, "r+b") as null:
                for fd in range(3):
                    os.dup2(null.fileno(), fd)
            supervise(directory, request, env)
            os._exit(0)
        (directory / "pid").write_text(str(child))
    output = directory / "output"
    result = directory / "result"
    position = request.get("offset", 0)
    while True:
        finished = result.exists()
        if output.exists():
            with output.open("rb") as stream:
                stream.seek(position)
                for line in stream:
                    if not line.endswith(b"\n"):
                        break
                    position += len(line)
                    print(json.dumps(dict(json.loads(line), offset=position)), flush=True)
        if finished:
            print(result.read_text(), flush=True)
            return
        try:
            os.kill(int((directory / "pid").read_text()), 0)
        except (ProcessLookupError, FileNotFoundError):
            if result.exists():
                continue
            print(json.dumps({"status":"failed", "unknown":True, "message":"Supervisor stopped without a final receipt. Check partial changes."}))
            return
        if sys.stdin in select_read():
            if sys.stdin.readline().strip() == "cancel":
                (directory / "cancel").touch()
            else:
                return


def select_read():
    import select
    return select.select([sys.stdin], [], [], .25)[0]


if __name__ == "__main__":
    main(json.loads(sys.stdin.readline()))
