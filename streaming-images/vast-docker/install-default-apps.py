"""Managed allocation only: python3 -I -B - NONCE < install-default-apps.py.

Automatic APT Steam setup, with explicit PRoot compatibility.
Bottles helpers are retained for manual use, never automatic provisioning.
This reduces app isolation; it is not a sandbox or streaming-readiness check.
Only fixed, sanitized status records are persisted; child output is never logged.
"""
import base64
import configparser
import contextlib
import fcntl
import hashlib
import json
import os
from pathlib import Path
import pwd
import re
import selectors
import signal
import stat
import subprocess
import sys
import tempfile
import time
import urllib.request

ROOT = Path('/opt/noland/runtime')
HOME = ROOT / 'session'
REPO_URL = 'https://flathub.org/repo/flathub.flatpakrepo'
REMOTE_URL = 'https://dl.flathub.org/repo/'
RUNTIME = str(ROOT / 'managed-app-runtime.py')
ROOT_ENV = {'PATH': '/usr/sbin:/usr/bin:/sbin:/bin', 'HOME': '/root',
            'LANG': 'C.UTF-8', 'LC_ALL': 'C.UTF-8', 'DEBIAN_FRONTEND': 'noninteractive'}
LIMIT = 65536
DEADLINE = time.monotonic() + 1440
ENV = {}
LOG = None
LOCK = None


class Failure(Exception):
    pass


def directory(path, uid, gid=None, private=False, create=False):
    """Walk without following any component; return a pinned directory fd."""
    path = Path(path)
    if not path.is_absolute() or '..' in path.parts:
        raise Failure('unsafe_path')
    fd = os.open('/', os.O_RDONLY | os.O_DIRECTORY)
    walked = Path('/')
    try:
        for part in path.parts[1:]:
            walked = walked / part
            try:
                child = os.open(part, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW,
                                dir_fd=fd)
            except FileNotFoundError:
                if not create:
                    raise
                os.mkdir(part, 0o700, dir_fd=fd)
                child = os.open(part, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW,
                                dir_fd=fd)
            os.close(fd)
            fd = child
            ancestor = os.fstat(fd)
            owner = uid if walked == HOME or HOME in walked.parents else 0
            if ancestor.st_uid != owner or ancestor.st_mode & 0o022:
                raise Failure('unsafe_path')
        info = os.fstat(fd)
        if (info.st_uid != uid or (gid is not None and info.st_gid != gid) or
                info.st_mode & (0o077 if private else 0o022)):
            raise Failure('unsafe_path')
        return fd
    except BaseException:
        os.close(fd)
        raise


def read_at(fd, name, uid, limit=LIMIT):
    source = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=fd)
    with os.fdopen(source, 'rb') as stream:
        info = os.fstat(stream.fileno())
        if (not stat.S_ISREG(info.st_mode) or info.st_uid != uid or
                info.st_mode & 0o7022 or info.st_nlink != 1 or info.st_size > limit):
            raise Failure('unsafe_path')
        data = stream.read(limit + 1)
        if len(data) > limit:
            raise Failure('unsafe_path')
        return data


def record(app, status):
    # Both arguments come exclusively from fixed program constants.
    if LOG is not None:
        LOG.write(f'{app} {status}\n')
        LOG.flush()


def remaining():
    seconds = DEADLINE - time.monotonic()
    if seconds <= 0:
        raise Failure('total_timeout')
    return seconds


def run(args, timeout=30, stdin=subprocess.DEVNULL, env=None):
    """Return (code, stdout, stderr), with one shared capture limit; never log bytes."""
    end = time.monotonic() + min(timeout, remaining())
    process = subprocess.Popen(args, stdin=stdin, stdout=subprocess.PIPE,
                               stderr=subprocess.PIPE, env=ENV if env is None else env, cwd='/',
                               start_new_session=True, close_fds=True)
    output = [bytearray(), bytearray()]
    captured = 0
    try:
        with selectors.DefaultSelector() as selector:
            for index, pipe in enumerate((process.stdout, process.stderr)):
                os.set_blocking(pipe.fileno(), False)
                selector.register(pipe, selectors.EVENT_READ, index)
            while selector.get_map():
                if time.monotonic() >= end:
                    raise Failure('command_timeout')
                for key, _ in selector.select(min(0.2, max(0, end - time.monotonic()))):
                    chunk = os.read(key.fileobj.fileno(), 8192)
                    if not chunk:
                        selector.unregister(key.fileobj)
                    else:
                        captured += len(chunk)
                        if captured > LIMIT:
                            raise Failure('output_limit')
                        output[key.data].extend(chunk)
            process.wait(timeout=max(0.001, end - time.monotonic()))
        return process.returncode, bytes(output[0]), bytes(output[1])
    except subprocess.TimeoutExpired:
        raise Failure('command_timeout')
    finally:
        # Also reap descendants holding pipes open after the direct child exits.
        try:
            os.killpg(process.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        process.wait(timeout=2)
        process.stdout.close()
        process.stderr.close()


def validate_proot_identity(meta):
    # Native APT must not start against a PRoot installation belonging to another
    # allocation. Read the root-only ownership record before permanently dropping uid.
    instance_id = meta.get('instance_id')
    if not isinstance(instance_id, str) or not re.fullmatch(r'[1-9][0-9]{0,19}', instance_id):
        raise Failure('allocation_identity_required')
    if int(instance_id) > 18446744073709551615:
        raise Failure('allocation_identity_invalid')
    if any(os.environ.get(key) and os.environ[key] != instance_id
           for key in ('NOLAND_INSTANCE_ID', 'CONTAINER_ID')):
        raise Failure('wrong_rental')
    fd = directory('/opt/noland/tools/proot-next', 0)
    try:
        identity = json.loads(read_at(fd, 'manifest.json', 0, limit=4096))
        if (identity != {'schema': 1, 'managed_by': 'noland-proot-next', 'instance_id': instance_id} or
                type(identity.get('schema')) is not int):
            raise Failure('wrong_rental')
        info = os.stat('manifest.json', dir_fd=fd, follow_symlinks=False)
        if (not stat.S_ISREG(info.st_mode) or info.st_uid != 0 or info.st_gid != 0 or
                stat.S_IMODE(info.st_mode) != 0o600 or info.st_nlink != 1 or
                meta.get('proot_identity') != {key: getattr(info, key) for key in
                    ('st_dev', 'st_ino', 'st_size', 'st_mtime_ns', 'st_ctime_ns')}):
            raise Failure('proot_identity_changed')
    finally:
        os.close(fd)


def validate():
    global LOG, LOCK, ENV
    if os.geteuid() != 0 or os.getuid() != 0:
        raise Failure('root_required')
    for path in (Path('/'), Path('/opt'), ROOT.parent, ROOT):
        fd = directory(path, 0)
        os.close(fd)
    root = directory(ROOT, 0)
    try:
        meta = json.loads(read_at(root, 'manifest.json', 0))
        # Published by startup's embedded literal, never imported/executed as root.
        read_at(root, 'managed-app-runtime.py', 0)
        read_at(root, 'Xauthority', 0)
        username = meta.get('user', 'noland-stream')
        if not isinstance(username, str) or not re.fullmatch(r'[a-z_][a-z0-9_-]{2,31}', username):
            raise Failure('account_changed')
        user = pwd.getpwnam(username)
        if (user.pw_uid <= 0 or user.pw_gid <= 0 or
                type(meta.get('uid')) is not int or type(meta.get('gid')) is not int or
                user.pw_uid != meta['uid'] or user.pw_gid != meta['gid'] or
                user.pw_dir != str(HOME) or
                user.pw_shell not in ('/usr/sbin/nologin', '/sbin/nologin')):
            raise Failure('account_changed')
        if (meta.get('backend') != 'nvidia-xorg-nvfbc' or
                meta.get('desktop') != 'plasma-x11' or
                not re.fullmatch(r':(?:19[0-9]|2[0-8][0-9])', str(meta.get('display'))) or
                not re.fullmatch(r'[0-9a-f]{64}', str(meta.get('token'))) or
                not re.fullmatch(r'[0-9a-f]{64}', str(meta.get('digest')))):
            raise Failure('managed_runtime_required')
        # Serialize against desktop configure/start; never create its lock.
        LOCK = os.open('startup.lock', os.O_RDWR | os.O_NOFOLLOW | os.O_NONBLOCK,
                       dir_fd=root)
        info = os.fstat(LOCK)
        if (not stat.S_ISREG(info.st_mode) or info.st_uid != 0 or
                info.st_mode & 0o022 or info.st_nlink != 1):
            raise Failure('unsafe_path')
        try:
            fcntl.flock(LOCK, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise Failure('busy')
        validate_proot_identity(json.loads(read_at(root, 'manifest.json', 0)))
        for name in ('', 'config', 'data', 'cache', 'run', 'run/pulse'):
            fd = directory(HOME / name, user.pw_uid, user.pw_gid, private=True)
            os.close(fd)
        try:
            os.mkdir('default-apps', 0o700, dir_fd=root)
        except FileExistsError:
            pass
        logs = directory(ROOT / 'default-apps', 0, private=True)
        try:
            fd = os.open('last-status.log', os.O_WRONLY | os.O_CREAT | os.O_NOFOLLOW |
                         os.O_NONBLOCK, 0o600, dir_fd=logs)
            info = os.fstat(fd)
            if (not stat.S_ISREG(info.st_mode) or info.st_uid != 0 or
                    info.st_nlink != 1 or info.st_mode & 0o077):
                os.close(fd)
                raise Failure('unsafe_path')
            os.ftruncate(fd, 0)
            LOG = os.fdopen(fd, 'w')
        finally:
            os.close(logs)
    finally:
        os.close(root)
    ENV = {'PATH': '/usr/bin:/bin', 'HOME': str(HOME), 'USER': user.pw_name,
           'LOGNAME': user.pw_name, 'LANG': 'C.UTF-8', 'LC_ALL': 'C.UTF-8',
           'XDG_CONFIG_HOME': str(HOME / 'config'), 'XDG_DATA_HOME': str(HOME / 'data'),
           'XDG_CACHE_HOME': str(HOME / 'cache'), 'XDG_RUNTIME_DIR': str(HOME / 'run'),
           'DISPLAY': meta['display'], 'XAUTHORITY': str(ROOT / 'Xauthority'),
           'PULSE_SERVER': 'unix:' + str(HOME / 'run/pulse/native'),
           'DBUS_SYSTEM_BUS_ADDRESS': 'unix:path=' + str(HOME / 'no-system-bus')}
    # No inherited credentials, proxy settings, loader/Python hooks, or session bus.
    os.environ.clear()
    os.environ.update(ENV)
    os.umask(0o077)
    return user


def become_user(user):
    os.setgroups([])
    os.setgid(user.pw_gid)
    os.setuid(user.pw_uid)
    if os.getuid() != user.pw_uid or os.geteuid() != user.pw_uid:
        raise Failure('account_changed')


class OfficialRedirect(urllib.request.HTTPRedirectHandler):
    def redirect_request(self, request, fp, code, msg, headers, newurl):
        # Do not turn a redirect into a new credential/trust boundary.
        if newurl not in (REPO_URL, 'https://dl.flathub.org/repo/flathub.flatpakrepo'):
            raise Failure('remote_download_failed')
        return super().redirect_request(request, fp, code, msg, headers, newurl)


def official_key():
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}), OfficialRedirect())
    try:
        with opener.open(REPO_URL, timeout=min(20, remaining())) as response:
            data = response.read(LIMIT + 1)
        if len(data) > LIMIT:
            raise ValueError()
        config = configparser.ConfigParser(interpolation=None)
        config.read_string(data.decode('utf-8'))
        repo = config['Flatpak Repo']
        if repo['Url'] != REMOTE_URL:
            raise ValueError()
        key = base64.b64decode(repo['GPGKey'], validate=True)
        if not key:
            raise ValueError()
        return key
    except Failure:
        raise
    except Exception:
        raise Failure('remote_download_failed')


def fingerprints(data):
    # OSTree ostree_repo_remote_gpg_import imports/exports/re-imports keys:
    # https://github.com/ostreedev/ostree/blob/main/src/libostree/ostree-repo.c
    # GnuPG documents --show-keys as a show-only import and --with-colons as
    # its machine interface. Compare key identities, not keyring serialization.
    if not os.access('/usr/bin/gpg', os.X_OK):
        raise Failure('gpg_missing')
    with tempfile.TemporaryDirectory(prefix='noland-gpg-', dir='/tmp') as home:
        with tempfile.TemporaryFile(dir=home) as source:
            source.write(data)
            source.seek(0)
            code, output, _ = run([
                '/usr/bin/gpg', '--no-options', '--homedir', home, '--batch',
                '--no-tty', '--no-autostart', '--no-auto-key-retrieve',
                '--with-colons', '--with-fingerprint', '--with-subkey-fingerprint',
                '--show-keys'], timeout=15, stdin=source)
    if code:
        raise Failure('trust_verification_failed')
    identities = set()
    primary = None
    pending = None
    for line in output.decode('utf-8').splitlines():
        fields = line.split(':')
        kind = fields[0]
        if kind in ('sec', 'ssb'):
            raise Failure('trust_verification_failed')
        if kind in ('pub', 'sub'):
            if pending is not None or (kind == 'sub' and primary is None):
                raise Failure('trust_verification_failed')
            pending = kind
        elif kind == 'fpr':
            if (pending is None or len(fields) < 10 or
                    not re.fullmatch(r'(?:[A-F0-9]{40}|[A-F0-9]{64})', fields[9])):
                raise Failure('trust_verification_failed')
            fingerprint = fields[9]
            if pending == 'pub':
                primary = fingerprint
            identity = (primary, pending, fingerprint)
            if identity in identities:
                raise Failure('trust_verification_failed')
            identities.add(identity)
            pending = None
    if not identities or pending is not None:
        raise Failure('trust_verification_failed')
    return identities


def remote_state(key, allow_missing=False):
    flatpak = HOME / 'data/flatpak'
    try:
        fd = directory(flatpak, os.getuid(), create=False)
        os.close(fd)
        fd = directory(flatpak / 'repo', os.getuid())
    except FileNotFoundError:
        if allow_missing:
            return False
        raise Failure('remote_conflict')
    try:
        config = configparser.ConfigParser(interpolation=None)
        config.read_string(read_at(fd, 'config', os.getuid()).decode('utf-8'))
        if config.has_option('core', 'parent'):
            raise Failure('remote_conflict')
        remotes = [s for s in config.sections() if s.startswith('remote ')]
        if not remotes and allow_missing:
            return False
        if remotes != ['remote "flathub"']:
            raise Failure('remote_conflict')
        remote = config[remotes[0]]
        if (remote.get('url') != REMOTE_URL or
                remote.get('gpg-verify') != 'true' or
                remote.get('gpg-verify-summary') != 'true' or
                remote.get('xa.disable', 'false') != 'false' or
                any(name in remote for name in ('metalink', 'contenturl', 'gpgkeypath',
                                                'xa.authenticator-name', 'xa.filter'))):
            raise Failure('remote_conflict')
        # Exact primary/subkey identity sets reject additional trust keys, while
        # tolerating packet ordering and other import serialization changes.
        if fingerprints(read_at(fd, 'flathub.trustedkeys.gpg', os.getuid())) != key:
            raise Failure('remote_conflict')
        return True
    finally:
        os.close(fd)


def verified(app, arch):
    for option, expected in (('--show-ref', f'app/{app}/{arch}/stable'),
                             ('--show-origin', 'flathub')):
        code, output, _ = run(['/usr/bin/flatpak', 'info', '--user', option,
                            f'app/{app}/{arch}/stable'])
        if code or output.strip() != expected.encode():
            return False
    return True


def desktop_directory():
    fd = directory(HOME / 'config', os.getuid())
    try:
        try:
            text = read_at(fd, 'user-dirs.dirs', os.getuid()).decode('utf-8')
        except FileNotFoundError:
            return HOME / 'Desktop'
    finally:
        os.close(fd)
    value = None
    for line in text.splitlines():
        if not re.match(r'^\s*XDG_DESKTOP_DIR\b', line):
            continue
        match = re.fullmatch(r'\s*XDG_DESKTOP_DIR\s*=\s*"([^"\\\r\n]*)"\s*(?:#.*)?', line)
        if value is not None or match is None:
            raise Failure('desktop_config_invalid')
        value = match[1]
    if value is None:
        return HOME / 'Desktop'
    if value == '$HOME' or value.startswith('$HOME/'):
        value = str(HOME) + value[5:]
    # Deliberately support only literal quoted paths and the standard $HOME
    # prefix, not shell evaluation, escapes, external directories or traversal.
    path = Path(value)
    if (not path.is_absolute() or '..' in path.parts or
            any(c in value for c in ('$','`')) or
            any(ord(c) < 32 for c in value) or
            (path != HOME and HOME not in path.parents)):
        raise Failure('desktop_config_invalid')
    if path == HOME:
        return None  # XDG convention: the desktop directory is disabled.
    return path


def refresh_menu():
    tools = ('/usr/bin/dbus-run-session', '/usr/bin/kbuildsycoca5')
    if not all(os.access(tool, os.X_OK) for tool in tools):
        record('menu', 'refresh_unavailable')
        return True  # Optional tool: installed does not promise live menu visibility.
    try:
        code, _, _ = run([tools[0], '--', tools[1], '--noincremental'], timeout=15,
                         env={**ENV, 'QT_QPA_PLATFORM': 'offscreen',
                              'XDG_CURRENT_DESKTOP': 'KDE'})
    except Failure as exc:
        record('menu', str(exc))
        return False
    except (OSError, subprocess.SubprocessError):
        record('menu', 'refresh_failed')
        return False
    record('menu', 'refreshed' if code == 0 else 'refresh_failed')
    return code == 0


def publish_launcher(fd, name, data, previous=None, mode=0o700):
    # Only byte-exact managed predecessors may be replaced; backups are create-only.
    temporary = '.noland-launcher-' + os.urandom(16).hex()
    target = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW,
                     mode, dir_fd=fd)
    try:
        with os.fdopen(target, 'wb') as stream:
            stream.write(data)
            stream.flush()
            os.fsync(stream.fileno())
        try:
            os.link(temporary, name, src_dir_fd=fd, dst_dir_fd=fd, follow_symlinks=False)
        except FileExistsError:
            current = read_at(fd, name, os.getuid())
            if current == data:
                if (mode & stat.S_IXUSR and
                        not os.stat(name, dir_fd=fd, follow_symlinks=False).st_mode & stat.S_IXUSR):
                    raise Failure('launcher_conflict')
                return
            if previous is None or current != previous:
                raise Failure('launcher_conflict')
            source = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=fd)
            with os.fdopen(source, 'rb') as stream:
                before = os.fstat(stream.fileno())
                if (not stat.S_ISREG(before.st_mode) or before.st_uid != os.getuid() or
                        before.st_mode & 0o7022 or before.st_nlink != 1 or
                        before.st_size != len(previous) or stream.read(len(previous) + 1) != previous):
                    raise Failure('launcher_conflict')
                backup = '.noland-native-' + hashlib.sha256(name.encode() + b'\0' + previous).hexdigest() + '.bak'
                publish_launcher(fd, backup, previous, mode=0o600)
                after = os.stat(name, dir_fd=fd, follow_symlinks=False)
                fields = ('st_dev', 'st_ino', 'st_mode', 'st_uid', 'st_gid',
                          'st_nlink', 'st_size', 'st_mtime_ns', 'st_ctime_ns')
                if any(getattr(before, field) != getattr(after, field) for field in fields):
                    raise Failure('launcher_conflict')
                # Atomic replacement preserves the backup, but is not CAS against
                # malicious same-UID edits after this final metadata check.
                os.replace(temporary, name, src_dir_fd=fd, dst_dir_fd=fd)
                temporary = None
        os.fsync(fd)
    finally:
        if temporary is not None:
            os.unlink(temporary, dir_fd=fd)


def migrate_legacy_launcher(fd, title, action, data):
    app = {'steam': 'com.valvesoftware.Steam', 'bottles': 'com.usebottles.bottles'}[action]
    # Exact generation from HEAD's default-app installer, including env order
    # and trailing newline. Neither desktop IDs nor markers alone prove ownership.
    assignments = ' '.join(f'{key}={ENV[key]}' for key in
                           ('HOME', 'XDG_CONFIG_HOME', 'XDG_DATA_HOME',
                            'XDG_CACHE_HOME', 'XDG_RUNTIME_DIR'))
    previous = (f'[Desktop Entry]\nType=Application\nName={title}\n'
                f'Exec=/usr/bin/env {assignments} /usr/bin/flatpak run --user {app}//stable\n'
                f'Icon={app}\nTerminal=false\nCategories=Game;\nX-Flatpak={app}\n').encode('utf-8')
    name = app + '.desktop'
    try:
        current = read_at(fd, name, os.getuid())
    except FileNotFoundError:
        return  # Do not introduce legacy IDs on a fresh installation.
    except (OSError, Failure):
        record(app, 'launcher_preserved')
        return
    if current == data:
        return
    if current != previous:
        record(app, 'launcher_preserved')
        return
    publish_launcher(fd, name, data, previous=previous)
    record(app, 'launcher_migrated')


def launcher(app, title, action):
    # Distinct IDs avoid provider wrappers; recognized old IDs remain usable too.
    # Do not accept an unrelated existing file as proof of a managed launcher.
    text = (f'[Desktop Entry]\nType=Application\nName={title} (PRoot compatibility)\n'
            f'Exec=/usr/bin/python3 -I -B {RUNTIME} {action}\n'
            f'Icon={"steam" if action == "steam" else "com.usebottles.bottles"}\n'
            'Terminal=false\nCategories=Game;\nX-Noland-PRoot=1\n'
            'Comment=Reduced isolation: PRoot compatibility, not a security sandbox\n')
    desktop = desktop_directory()
    if desktop is None:
        record(app, 'desktop_disabled')
    for path in (HOME / 'data/applications', desktop):
        if path is None:
            continue
        fd = directory(path, os.getuid(), create=True)
        try:
            data = text.encode('utf-8')
            publish_launcher(fd, app + '.desktop', data)
            migrate_legacy_launcher(fd, title, action, data)
        finally:
            os.close(fd)


@contextlib.contextmanager
def service_policy():
    # Same no-service-start policy as native preparation. Never replace a
    # provider policy, and serialize with that stage's existing directory lock.
    parent = directory('/usr/sbin', 0)
    lock_created = False
    temporary = None
    installed = None
    try:
        try:
            os.mkdir('.noland-prepare.lock', 0o700, dir_fd=parent)
            lock_created = True
        except FileExistsError:
            raise Failure('busy')
        try:
            read_at(parent, 'policy-rc.d', 0)
        except FileNotFoundError:
            temporary = '.noland-app-policy-' + os.urandom(16).hex()
            fd = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW,
                         0o600, dir_fd=parent)
            with os.fdopen(fd, 'wb') as stream:
                stream.write(b'#!/bin/sh\nexit 101\n')
                stream.flush()
                os.fchmod(stream.fileno(), 0o755)
                installed = os.fstat(stream.fileno())
            os.link(temporary, 'policy-rc.d', src_dir_fd=parent, dst_dir_fd=parent,
                    follow_symlinks=False)
        for service in ('supervisor', 'pulseaudio', 'dbus', 'sddm', 'lightdm', 'gdm3'):
            for action in ('start', 'stop', 'restart', 'try-restart', 'reload', 'force-reload'):
                code, _, _ = run(['/usr/sbin/policy-rc.d', service, action], 2, env=ROOT_ENV)
                if code != 101:
                    raise Failure('service_policy_conflict')
        yield
    finally:
        if installed is not None:
            try:
                info = os.stat('policy-rc.d', dir_fd=parent, follow_symlinks=False)
                if (info.st_dev, info.st_ino) == (installed.st_dev, installed.st_ino):
                    os.unlink('policy-rc.d', dir_fd=parent)
            except FileNotFoundError:
                pass
        if temporary is not None:
            os.unlink(temporary, dir_fd=parent)
        if lock_created:
            os.rmdir('.noland-prepare.lock', dir_fd=parent)
        os.close(parent)


def steam_packages(suite):
    packages = ['steam-installer', 'ca-certificates', 'fontconfig', 'fonts-liberation',
                'zenity', 'xdg-utils']
    if suite == 'jammy':
        packages.append('steam:i386')
    for library in ('libgl1', 'libgl1-mesa-dri', 'libvulkan1', 'mesa-vulkan-drivers',
                    'libegl1', 'libgles2', 'libglx-mesa0', 'libva2', 'libva-drm2',
                    'libva-x11-2', 'libxkbcommon-x11-0', 'libfontconfig1', 'libxss1',
                    'libasound2-plugins'):
        packages.extend((library + ':amd64', library + ':i386'))
    return packages


def steam_is_current(packages, suite):
    code, arches, _ = run(['/usr/bin/dpkg', '--print-foreign-architectures'], env=ROOT_ENV)
    if code or b'i386' not in arches.split():
        return False
    for package in packages:
        code, output, _ = run(['/usr/bin/dpkg-query', '-W', '-f', '${Status}\n', package],
                              env=ROOT_ENV)
        if code or output.strip() != b'install ok installed':
            return False
    for package in ('steam-installer', 'steam:i386') if suite == 'jammy' else ('steam-installer',):
        code, output, errors = run(['/usr/bin/dpkg', '--verify', package], env=ROOT_ENV)
        differences = output.splitlines()
        if (code not in (0, 1) or errors.strip() or
                (code and not differences) or
                any(not line.split() or line.split()[-1] != b'/usr/share/applications/steam.desktop'
                    for line in differences)):
            raise Failure('steam_package_modified')
    try:
        fd = directory('/usr/games', 0)
        try:
            read_at(fd, 'steam', 0, limit=262144)
        finally:
            os.close(fd)
    except FileNotFoundError:
        return False
    return os.access('/usr/games/steam', os.X_OK)


def install_steam_apt():
    if os.uname().machine != 'x86_64':
        raise Failure('unsupported_arch')
    fd = directory('/usr/lib', 0)
    try:
        release = read_at(fd, 'os-release', 0).decode('utf-8')
    finally:
        os.close(fd)
    if not re.search(r'^ID="?ubuntu"?$', release, re.M):
        raise Failure('unsupported_distro')
    match = re.search(r'^VERSION_CODENAME="?(jammy|noble)"?$', release, re.M)
    if not match:
        raise Failure('unsupported_distro')
    suite = match[1]
    fd = directory('/usr/share/keyrings', 0)
    try:
        read_at(fd, 'ubuntu-archive-keyring.gpg', 0)
    finally:
        os.close(fd)
    code, arch, _ = run(['/usr/bin/dpkg', '--print-architecture'], env=ROOT_ENV)
    if code or arch.strip() != b'amd64':
        raise Failure('unsupported_arch')
    packages = steam_packages(suite)
    # Inspect the actual package database, dependencies and executable content.
    # A saved successful job alone is never sufficient to skip APT.
    if steam_is_current(packages, suite):
        return
    # Use isolated signed official indexes, not provider PPAs, stale lists or
    # trusted=yes sources. Existing global source files are never rewritten.
    with service_policy(), tempfile.TemporaryDirectory(prefix='noland-steam-') as work:
        os.chmod(work, 0o755)
        source = Path(work) / 'ubuntu.list'
        source.write_text(''.join(
            f'deb [arch=amd64,i386 signed-by=/usr/share/keyrings/ubuntu-archive-keyring.gpg] '
            f'https://{host}/ubuntu {pocket} main restricted universe multiverse\n'
            for host, pocket in (('archive.ubuntu.com', suite),
                                 ('archive.ubuntu.com', suite + '-updates'),
                                 ('security.ubuntu.com', suite + '-security'))))
        source.chmod(0o644)
        for name in ('lists', 'archives'):
            (Path(work) / name).mkdir(mode=0o755)
            (Path(work) / name).chmod(0o755)
        apt = ['/usr/bin/apt-get', '-qq',
               '-o', 'Dir::Etc::sourcelist=' + str(source), '-o', 'Dir::Etc::sourceparts=-',
               '-o', 'Dir::Etc::preferences=/dev/null', '-o', 'Dir::Etc::preferencesparts=-',
               '-o', 'Dir::State::lists=' + work + '/lists',
               '-o', 'Dir::Cache::archives=' + work + '/archives',
               '-o', 'Dir::Cache::pkgcache=', '-o', 'Dir::Cache::srcpkgcache=',
               '-o', 'APT::Get::AllowUnauthenticated=false',
               '-o', 'Acquire::AllowInsecureRepositories=false',
               '-o', 'Acquire::AllowDowngradeToInsecureRepositories=false',
               '-o', 'APT::Update::Error-Mode=any', '-o', 'Acquire::Retries=0',
               '-o', 'DPkg::Lock::Timeout=20', '-o', 'Dpkg::Use-Pty=0']
        code, _, _ = run(['/usr/bin/dpkg', '--add-architecture', 'i386'], env=ROOT_ENV)
        if code:
            raise Failure('apt_failed')
        code, _, _ = run(apt + ['update'], 120, env=ROOT_ENV)
        if code:
            raise Failure('apt_failed')
        code, _, _ = run(apt + ['install', '-y', '--no-install-recommends', '--no-remove',
                              '--no-upgrade'] + packages, 450, env=ROOT_ENV)
        if code:
            raise Failure('apt_failed')
        if not steam_is_current(packages, suite):
            raise Failure('verification_failed')


def install_bottles():
    if not os.access('/usr/bin/flatpak', os.X_OK):
        raise Failure('flatpak_missing')
    key = fingerprints(official_key())
    if not remote_state(key, allow_missing=True):
        # remote-add does not accept install's --noninteractive on Flatpak 1.14.
        # run() already closes stdin and bounds execution; keep normal GPG checks.
        code, _, _ = run(['/usr/bin/flatpak', 'remote-add', '--user',
                       '--from', 'flathub', REPO_URL], 60)
        if code:
            raise Failure('remote_add_failed')
    remote_state(key)
    app = 'com.usebottles.bottles'
    # Extra-data hooks in dependencies need the same scoped bwrap compatibility
    # as app launches. The helper accepts no caller-selected ref/options here.
    code, output, errors = run(['/usr/bin/python3', '-I', '-B', RUNTIME,
                               'bottles-install'], 580)
    if code:
        lower = output.lower() + b'\n' + errors.lower()
        if any(marker in lower for marker in (b'bwrap: creating new namespace failed',
                b'bwrap: no permissions to create new namespace',
                b'bwrap: setting up uid map: permission denied')):
            raise Failure('namespace_blocked')
        raise Failure('install_failed')
    remote_state(key)
    if not verified(app, 'x86_64'):
        raise Failure('verification_failed')
    # Source support for bwrap is not proof of Flatpak/Bottles compatibility.
    # Exercise the installed runtime, retaining its seccomp policy, as this uid.
    code, _, _ = run(['/usr/bin/python3', '-I', '-B', RUNTIME, 'bottles-probe'], 40)
    if code:
        raise Failure('bottles_compatibility_failed')
    launcher('noland-proot-bottles', 'Bottles', 'bottles')


def install():
    user = validate()
    if os.uname().machine != 'x86_64':
        raise Failure('unsupported_arch')
    # Root is used only for the distro package manager. Never execute the app
    # runtime, desktop-file content, Flatpak or PRoot with this identity.
    steam = 'install_failed'
    try:
        install_steam_apt()
        steam = 'packages_installed'
    except Failure as exc:
        steam = str(exc)
    except (OSError, ValueError, subprocess.SubprocessError):
        steam = 'app_error'
    become_user(user)
    code, _, _ = run(['/usr/bin/python3', '-I', '-B', RUNTIME, 'probe'], 12)
    if code:
        record('steam', steam)
        raise Failure('proot_probe_failed')
    if steam == 'packages_installed':
        try:
            launcher('noland-proot-steam', 'Steam', 'steam')
            steam = 'installed'
        except Failure as exc:
            steam = str(exc)
        except OSError:
            steam = 'launcher_missing'
    record('steam', steam)
    if steam != 'installed':
        return steam
    code, _, _ = run(['/usr/bin/python3', '-I', '-B', RUNTIME, 'refresh'], 15)
    menu_ok = refresh_menu() if code == 0 else False
    return 'started' if menu_ok else 'menu_refresh_failed'


def alarm_handler(signum, frame):
    raise Failure('total_timeout' if signum == signal.SIGALRM else 'interrupted')


def main():
    nonce = sys.argv[1] if len(sys.argv) > 1 else 'invalid'
    result = 'installer_error'
    if not re.fullmatch(r'[A-Za-z0-9_-]{1,128}', nonce):
        nonce, result = 'invalid', 'invalid_nonce'
    elif len(sys.argv) != 2:
        result = 'invalid_arguments'
    else:
        for signum in (signal.SIGALRM, signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
            signal.signal(signum, alarm_handler)
        signal.setitimer(signal.ITIMER_REAL, max(0.001, remaining()))
        try:
            result = install()
        except Failure as exc:
            result = str(exc)
        except Exception:
            # Never expose exception strings: libraries may embed remote data or paths.
            result = 'installer_error'
        finally:
            signal.setitimer(signal.ITIMER_REAL, 0)
    record('result', result)
    print(f'NOLAND_DEFAULT_APPS_V1 {nonce} {result}', flush=True)
    return 0 if result == 'started' else 1


if __name__ == '__main__':
    sys.exit(main())
