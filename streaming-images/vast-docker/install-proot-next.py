"""Authorized container only: python3 -I -B - INSTANCE_ID < install-proot-next.py.

Installs bytes, not a sandbox policy. Never executes PRoot (including --version).
See proot-next.md for provenance, failure recovery and the caller contract.
"""
import contextlib
import fcntl
import hashlib
import json
import os
from pathlib import Path
import pwd
import re
import secrets
import signal
import ssl
import stat
import sys
import time
import urllib.request
from urllib.parse import urlsplit

VERSION = '0.3.11'
SOURCE_COMMIT = '1a771365622d8596bc74406b793572ee8eeaee88'
ARCH = os.uname().machine
URL = f'https://github.com/selkies-project/proot-next/releases/download/{VERSION}/proot-{ARCH}'
# Official release assets 821523799 (x86-64) and 821523787 (ARM64).
SHA256, SIZE, ELF_MACHINE = {
    'x86_64': ('e3885742b77e3ebe6cf7fa8919d925fc3d33433b3b7d495a4ba4f0ec7ab6e93f', 7387560, b'\x3e\x00'),
    'aarch64': ('dc87e02bbd233bb1739b5698bda0afe02f5f467df368486ae2af2c72a8d8823f', 7551168, b'\xb7\x00'),
}.get(ARCH, ('', 0, b''))
MAX_BINARY = 16 * 1024 * 1024
MAX_MANIFEST = 131072
TOTAL_SECONDS = 120
DESTINATION = '/opt/noland/tools/proot-next/proot'


class Failure(Exception):
    pass


@contextlib.contextmanager
def directory(parent, name, create=False, public=False):
    """Pin each component; never repair ownership/mode of existing directories."""
    created = False
    try:
        fd = os.open(name, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent)
    except FileNotFoundError:
        if not create:
            raise
        os.mkdir(name, 0o700, dir_fd=parent)
        created = True
        fd = os.open(name, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=parent)
    try:
        info = os.fstat(fd)
        if info.st_uid != 0 or info.st_mode & 0o022:
            raise Failure('unsafe_path')
        if created:
            os.fchown(fd, 0, 0)
            os.fchmod(fd, 0o755 if public else 0o700)
            os.fsync(fd)
            os.fsync(parent)
        elif public and not info.st_mode & stat.S_IXOTH:
            raise Failure('unsafe_path')
        yield fd
    finally:
        os.close(fd)


def exists(parent, name):
    try:
        os.stat(name, dir_fd=parent, follow_symlinks=False)
        return True
    except FileNotFoundError:
        return False


@contextlib.contextmanager
def regular(parent, name, limit, writable=False, create=False, mode=None):
    flags = os.O_RDWR if writable else os.O_RDONLY
    if create:
        flags |= os.O_CREAT
    fd = os.open(name, flags | os.O_NOFOLLOW | os.O_NONBLOCK, 0o600, dir_fd=parent)
    try:
        info = os.fstat(fd)
        if (not stat.S_ISREG(info.st_mode) or info.st_uid != 0 or
                info.st_mode & 0o7022 or info.st_nlink != 1 or info.st_size > limit or
                (mode is not None and stat.S_IMODE(info.st_mode) != mode)):
            raise Failure('unsafe_path')
        yield fd
    finally:
        os.close(fd)


def read_bytes(fd, limit):
    os.lseek(fd, 0, os.SEEK_SET)
    result = bytearray()
    while len(result) <= limit:
        chunk = os.read(fd, min(65536, limit + 1 - len(result)))
        if not chunk:
            return bytes(result)
        result.extend(chunk)
    raise Failure('size_limit')


def read_json(parent, name):
    with regular(parent, name, MAX_MANIFEST) as fd:
        try:
            # Duplicate keys are not a valid ownership or installation record.
            def unique(pairs):
                result = {}
                for key, value in pairs:
                    if key in result:
                        raise ValueError()
                    result[key] = value
                return result
            value = json.loads(read_bytes(fd, MAX_MANIFEST), object_pairs_hook=unique)
            if not isinstance(value, dict):
                raise ValueError()
            return value
        except (ValueError, UnicodeError):
            raise Failure('manifest_invalid')


def lock(fd):
    try:
        fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
    except BlockingIOError:
        raise Failure('busy')


def validate_runtime(stack, noland, instance_id):
    # Early provisioning must not create runtime/ or the desktop account. On
    # resume, respect the startup lock and read_private/provision ownership rules.
    if not exists(noland, 'runtime'):
        return
    root = stack.enter_context(directory(noland, 'runtime'))
    if not exists(root, 'startup.lock'):
        raise Failure('managed_runtime_required')
    startup_lock = stack.enter_context(regular(root, 'startup.lock', MAX_MANIFEST, writable=True))
    lock(startup_lock)
    if not exists(root, 'manifest.json'):
        # Configure can fail hardware checks after creating only the lock. Match
        # startup's preprovision state, not an arbitrary unfinished runtime.
        if set(os.listdir(root)) != {'startup.lock'}:
            raise Failure('managed_runtime_required')
        try:
            pwd.getpwnam('noland-stream')
        except KeyError:
            return
        raise Failure('account_changed')
    meta = read_json(root, 'manifest.json')
    try:
        username = meta.get('user', 'noland-stream')
        if not isinstance(username, str) or not re.fullmatch(r'[a-z_][a-z0-9_-]{2,31}', username):
            raise Failure('account_changed')
        user = pwd.getpwnam(username)
    except KeyError:
        raise Failure('account_changed')
    if (user.pw_uid <= 0 or user.pw_gid <= 0 or
            type(meta.get('uid')) is not int or type(meta.get('gid')) is not int or
            user.pw_uid != meta['uid'] or user.pw_gid != meta['gid'] or
            user.pw_dir != '/opt/noland/runtime/session' or
            user.pw_shell not in ('/usr/sbin/nologin', '/sbin/nologin')):
        raise Failure('account_changed')
    # Current Sunshine manifests have no allocation field. Do not fabricate one
    # or rewrite that manifest; respect it if a future schema supplies one.
    if 'instance_id' in meta and str(meta['instance_id']) != instance_id:
        raise Failure('wrong_rental')


def identity(instance_id):
    # This is an ownership record, deliberately NOT a source of trusted hashes.
    # The installed executable is always checked against the code's reviewed pin.
    return {'schema': 1, 'managed_by': 'noland-proot-next', 'instance_id': instance_id}


def validate_identity(parent, instance_id):
    meta = read_json(parent, 'manifest.json')
    if meta.get('instance_id') != instance_id:
        raise Failure('wrong_rental')
    if meta != identity(instance_id) or type(meta.get('schema')) is not int:
        raise Failure('manifest_invalid')


class OfficialRedirect(urllib.request.HTTPRedirectHandler):
    max_redirections = 3
    max_repeats = 1

    def redirect_request(self, request, fp, code, msg, headers, newurl):
        target = urlsplit(newurl)
        if (target.scheme != 'https' or target.username is not None or
                target.password is not None or target.port not in (None, 443) or
                target.fragment or
                not (newurl == URL or target.hostname == 'release-assets.githubusercontent.com')):
            raise Failure('download_failed')
        return super().redirect_request(request, fp, code, msg, headers, newurl)


def download():
    opener = urllib.request.build_opener(
        urllib.request.ProxyHandler({}), OfficialRedirect(),
        urllib.request.HTTPSHandler(context=ssl.create_default_context()))
    deadline = time.monotonic() + 90
    try:
        request = urllib.request.Request(URL, headers={
            'User-Agent': 'noland-proot-next-installer/1', 'Accept-Encoding': 'identity'})
        with opener.open(request, timeout=15) as response:
            if response.status != 200 or response.headers.get('Content-Encoding', 'identity') != 'identity':
                raise Failure('download_failed')
            length = response.headers.get('Content-Length')
            if length is not None and length != str(SIZE):
                raise Failure('artifact_mismatch')
            data = bytearray()
            while len(data) <= SIZE:
                if time.monotonic() >= deadline:
                    raise Failure('total_timeout')
                chunk = response.read1(min(65536, SIZE + 1 - len(data)))
                if not chunk:
                    break
                data.extend(chunk)
        data = bytes(data)
    except Failure:
        raise
    except Exception:
        # Do not expose signed redirect URLs, proxy details or raw network errors.
        raise Failure('download_failed')
    verify(data)
    return data


def verify(data):
    if len(data) != SIZE or hashlib.sha256(data).hexdigest() != SHA256:
        raise Failure('artifact_mismatch')
    if data[:7] != b'\x7fELF\x02\x01\x01' or data[18:20] != ELF_MACHINE:
        raise Failure('artifact_mismatch')


def write_new(parent, name, data, mode):
    fd = os.open(name, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW,
                 0o600, dir_fd=parent)
    try:
        os.fchown(fd, 0, 0)
        view = memoryview(data)
        while view:
            count = os.write(fd, view)
            if count <= 0:
                raise Failure('install_failed')
            view = view[count:]
        os.fchmod(fd, mode)
        os.fsync(fd)
    finally:
        os.close(fd)


def backup(parent, data):
    name = 'proot.backup-' + hashlib.sha256(data).hexdigest()
    if exists(parent, name):
        with regular(parent, name, MAX_BINARY, mode=0o400) as fd:
            if read_bytes(fd, MAX_BINARY) != data:
                raise Failure('backup_conflict')
        return
    temporary = '.backup-' + secrets.token_hex(16)
    try:
        write_new(parent, temporary, data, 0o400)
        # No-clobber publication, unlike replace(). Backups are never executable
        # and never used as an automatic source of trusted installation bytes.
        os.link(temporary, name, src_dir_fd=parent, dst_dir_fd=parent, follow_symlinks=False)
    finally:
        if exists(parent, temporary):
            os.unlink(temporary, dir_fd=parent)
    os.fsync(parent)


def install(tools, instance_id, packaged=None):
    if exists(tools, 'proot-next'):
        with directory(tools, 'proot-next', public=True) as root:
            if not exists(root, 'manifest.json') or not exists(root, 'proot'):
                raise Failure('existing_install_conflict')
            validate_identity(root, instance_id)
            with regular(root, 'proot', MAX_BINARY, mode=0o555) as fd:
                old = read_bytes(fd, MAX_BINARY)
            if len(old) == SIZE and hashlib.sha256(old).hexdigest() == SHA256:
                verify(old)
                return
            data = packaged if packaged is not None else download()
            backup(root, old)
            temporary = '.proot-' + secrets.token_hex(16)
            try:
                write_new(root, temporary, data, 0o555)
                # One executable is the commit point: old stays live until the
                # verified, durable replacement is complete. Manifest is unchanged.
                os.replace(temporary, 'proot', src_dir_fd=root, dst_dir_fd=root)
                os.fsync(root)
            finally:
                if exists(root, temporary):
                    os.unlink(temporary, dir_fd=root)
        return

    data = packaged if packaged is not None else download()
    temporary = '.proot-next-' + secrets.token_hex(16)
    os.mkdir(temporary, 0o700, dir_fd=tools)
    try:
        with directory(tools, temporary) as staged:
            write_new(staged, 'proot', data, 0o555)
            manifest = (json.dumps(identity(instance_id), sort_keys=True) + '\n').encode('utf-8')
            write_new(staged, 'manifest.json', manifest, 0o600)
            os.fchown(staged, 0, 0)
            os.fchmod(staged, 0o755)
            os.fsync(staged)
        if exists(tools, 'proot-next'):
            raise Failure('existing_install_conflict')
        # Publish the complete first installation, including its ownership record.
        os.rename(temporary, 'proot-next', src_dir_fd=tools, dst_dir_fd=tools)
        os.fsync(tools)
    finally:
        if exists(tools, temporary):
            with directory(tools, temporary) as staged:
                for name in ('proot', 'manifest.json'):
                    if exists(staged, name):
                        os.unlink(name, dir_fd=staged)
            os.rmdir(temporary, dir_fd=tools)


def provision(instance_id, from_bundle=False):
    if not sys.flags.isolated or not sys.dont_write_bytecode:
        raise Failure('isolated_python_required')
    if os.getuid() != 0 or os.geteuid() != 0:
        raise Failure('root_required')
    if (not (Path('/.dockerenv').is_file() or Path('/run/.containerenv').is_file()) or
            (os.environ.get('CONTAINER_ID') and os.environ['CONTAINER_ID'] != instance_id)):
        raise Failure('invalid_scope')
    if sys.platform != 'linux' or ARCH not in ('x86_64', 'aarch64'):
        raise Failure('unsupported_arch')
    if not re.fullmatch(r'[0-9a-f]{64}', SHA256) or not 0 < SIZE <= MAX_BINARY:
        raise Failure('artifact_unverified')
    packaged = sys.stdin.buffer.read(SIZE + 1) if from_bundle else None
    if packaged is not None:
        verify(packaged)
    # No inherited credentials, custom CA paths, proxies or loader hooks. Python
    # itself must have been launched through the trusted, pinned SSH connection.
    os.environ.clear()
    os.environ.update({'PATH': '/usr/bin:/bin', 'LANG': 'C', 'LC_ALL': 'C'})
    os.umask(0o077)
    with contextlib.ExitStack() as stack:
        root = stack.enter_context(directory(None, '/', public=True))
        opt = stack.enter_context(directory(root, 'opt', create=True, public=True))
        noland = stack.enter_context(directory(opt, 'noland', create=True, public=True))
        validate_runtime(stack, noland, instance_id)
        tools = stack.enter_context(directory(noland, 'tools', create=True, public=True))
        install_lock = stack.enter_context(regular(
            tools, '.proot-next.lock', MAX_MANIFEST, writable=True, create=True, mode=0o600))
        lock(install_lock)
        install(tools, instance_id, packaged)


def timed_out(signum, frame):
    raise Failure('total_timeout' if signum == signal.SIGALRM else 'interrupted')


def main():
    instance_id = '-'
    result = 'invalid_arguments'
    from_bundle = len(sys.argv) == 3 and sys.argv[2] == 'packaged'
    if ((len(sys.argv) == 2 or from_bundle) and re.fullmatch(r'[1-9][0-9]{0,19}', sys.argv[1]) and
            int(sys.argv[1]) <= 18446744073709551615):
        instance_id = sys.argv[1]
        for signum in (signal.SIGALRM, signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
            signal.signal(signum, timed_out)
        signal.alarm(TOTAL_SECONDS)
        try:
            provision(instance_id, from_bundle)
            result = 'proot_next_ready'
        except Failure as error:
            result = str(error)
        except OSError:
            result = 'install_failed'
        except Exception:
            result = 'installer_error'
        finally:
            signal.alarm(0)
    print(f'NOLAND_DOCKER_SETUP_V1 {instance_id} {result}', flush=True)
    return 0 if result == 'proot_next_ready' else 1


if __name__ == '__main__':
    sys.exit(main())
