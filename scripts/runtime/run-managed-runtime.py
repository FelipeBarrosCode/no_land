"""Fixed managed-session bridge. Invoked through pinned SSH with a rental ID."""
import json
import os
from pathlib import Path
import pwd
import stat
import sys


def trusted_json(path):
    info = path.lstat()
    if (not stat.S_ISREG(info.st_mode) or info.st_uid != 0 or
            info.st_mode & 0o022 or info.st_size > 16384):
        raise RuntimeError('Untrusted managed runtime metadata')
    return json.loads(path.read_text())


def main():
    instance, *args = sys.argv[1:]
    if not instance.isdecimal() or not args or os.geteuid() != 0:
        raise RuntimeError('Invalid managed runtime invocation')
    root = Path('/opt/noland/runtime')
    for path in (Path('/opt'), Path('/opt/noland'), root):
        info = path.lstat()
        if not stat.S_ISDIR(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022:
            raise RuntimeError('Untrusted managed runtime directory')
    manifest = trusted_json(root / 'manifest.json')
    if str(manifest.get('instance_id')) != instance:
        raise RuntimeError('Managed rental identity changed')
    binary = Path('/usr/local/bin/noland-runtime')
    if args == ['installed']:
        print(json.dumps({'installed': binary.is_file() and (root / 'runtime-session.json').is_file()}))
        return
    descriptor = trusted_json(root / 'runtime-session.json')
    user = pwd.getpwnam('noland-stream')
    if (str(manifest.get('instance_id')) != instance or descriptor.get('version') != 1 or
            descriptor.get('engine') != 'proot' or descriptor.get('uid') != user.pw_uid or
            descriptor.get('gid') != user.pw_gid or descriptor.get('user') != user.pw_name or
            descriptor.get('home') != user.pw_dir or user.pw_dir != str(root / 'session') or
            descriptor.get('display') != manifest.get('display')):
        raise RuntimeError('Managed runtime session identity changed')
    info = binary.lstat()
    if not stat.S_ISREG(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022:
        raise RuntimeError('Untrusted runtime companion')
    env = {
        'PATH': '/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin',
        'LANG': 'C.UTF-8', 'HOME': user.pw_dir, 'USER': user.pw_name,
        'LOGNAME': user.pw_name,
        'XDG_CONFIG_HOME': descriptor['xdgConfigHome'],
        'XDG_DATA_HOME': descriptor['xdgDataHome'],
        'XDG_STATE_HOME': descriptor['xdgStateHome'],
    }
    os.setgroups([])
    os.setgid(user.pw_gid)
    os.setuid(user.pw_uid)
    os.chdir(user.pw_dir)
    os.execve(str(binary), [str(binary), *args], env)


if __name__ == '__main__':
    try:
        main()
    except Exception as error:
        print(json.dumps({'error': str(error)}), file=sys.stderr)
        sys.exit(1)
