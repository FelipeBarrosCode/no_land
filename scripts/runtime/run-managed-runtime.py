"""Fixed managed-session bridge. Invoked through pinned SSH with a rental ID."""
import configparser
import json
import os
from pathlib import Path
import pwd
import re
import shlex
import shutil
import stat
import subprocess
import sys


def trusted_json(path):
    info = path.lstat()
    if (not stat.S_ISREG(info.st_mode) or info.st_uid != 0 or
            info.st_mode & 0o022 or info.st_size > 16384):
        raise RuntimeError('Untrusted managed runtime metadata')
    return json.loads(path.read_text())


def desktop_entry(entry_id, env):
    if not re.fullmatch(r'[A-Za-z0-9_.-]+', entry_id) or entry_id.startswith(('.', '-')):
        return None
    name = entry_id if entry_id.endswith('.desktop') else entry_id + '.desktop'
    for directory in (Path(env['XDG_DATA_HOME']), Path(env['HOME']) / '.local/share',
                      Path('/usr/local/share'), Path('/usr/share')):
        path = directory / 'applications' / name
        try:
            with path.open() as stream:
                text = stream.read(256 * 1024 + 1)
        except FileNotFoundError:
            continue
        if len(text) > 256 * 1024:
            return None
        config = configparser.ConfigParser(interpolation=None, strict=False)
        config.read_string(text)
        entry = config['Desktop Entry']
        if (entry.get('Type') != 'Application' or entry.getboolean('Hidden', False)
                or entry.getboolean('NoDisplay', False) or not Path('/usr/bin/gio').is_file()):
            return None
        command = shlex.split(entry.get('Exec', ''))
        if command and Path(command[0]).name == 'env':
            command.pop(0)
            while command and re.match(r'^[A-Za-z_][A-Za-z0-9_]*=', command[0]):
                if command.pop(0).startswith('PATH='):
                    return None
        if command and all(shutil.which(program, path=env['PATH']) for program in
                           (command[0], entry.get('TryExec') or command[0])):
            return path
        return None
    return None


def steam_installed(app_id, env):
    if not re.fullmatch(r'[1-9][0-9]{0,9}', app_id):
        return False
    home = Path(env['HOME'])
    roots = [home / '.steam/steam', home / '.steam/debian-installation',
             home / '.local/share/Steam', Path(env['XDG_DATA_HOME']) / 'Steam']
    libraries = {root / 'steamapps' for root in roots}
    for library in tuple(libraries):
        try:
            with (library / 'libraryfolders.vdf').open() as stream:
                text = stream.read(256 * 1024)
        except FileNotFoundError:
            continue
        for path in re.findall(r'^\s*"(?:path|\d+)"\s+"(/[^"\r\n]+)"', text, re.M | re.I):
            libraries.add(Path(path) / 'steamapps')
    for library in libraries:
        try:
            with (library / f'appmanifest_{app_id}.acf').open() as stream:
                text = stream.read(256 * 1024)
        except FileNotFoundError:
            continue
        directory = re.search(r'"installdir"\s+"([^"/\\]+)"', text, re.I)
        flags = re.search(r'"StateFlags"\s+"(\d+)"', text, re.I)
        if directory and directory[1] not in ('.', '..') and flags and int(flags[1]) & 4:
            install = library / 'common' / directory[1]
            if install.is_dir() and any(install.iterdir()):
                return True
    return False


def desktop_bus(root):
    # Only use the private desktop worker's bus, after dropping to its UID.
    expected = [b'/usr/bin/python3', os.fsencode(root / 'worker.py'), os.fsencode(root)]
    for process in Path('/proc').iterdir():
        if not process.name.isdecimal():
            continue
        try:
            if process.stat().st_uid != os.getuid():
                continue
            if (process / 'cmdline').read_bytes().rstrip(b'\0').split(b'\0') != expected:
                continue
            for entry in (process / 'environ').read_bytes().split(b'\0'):
                if entry.startswith(b'DBUS_SESSION_BUS_ADDRESS='):
                    return os.fsdecode(entry.partition(b'=')[2])
        except (FileNotFoundError, ProcessLookupError, PermissionError):
            continue
    return None


def library_action(root, binary, args, manifest, env, runtime_available):
    home = Path(env['HOME'])
    env.update(
        PATH=env['PATH'] + ':/usr/games:' + str(home / '.local/bin'),
        SHELL='/bin/bash', DISPLAY=manifest['display'], XAUTHORITY=str(root / 'Xauthority'),
        XDG_CACHE_HOME=str(home / 'cache'), XDG_RUNTIME_DIR=str(home / 'run'),
        XDG_DATA_DIRS='/usr/local/share:/usr/share', XDG_CURRENT_DESKTOP='KDE',
        XDG_SESSION_TYPE='x11', PULSE_SERVER='unix:' + str(home / 'run/pulse/native'),
        QT_QPA_PLATFORM='xcb', LD_LIBRARY_PATH='/opt/nvidia-drivers/lib64',
    )
    checking = args[0] == 'library-check'
    routes = json.loads(args[1]) if checking else [args[1:]]
    runtime_apps = None
    if runtime_available and any(route == 'runtime' for route, _ in routes):
        try:
            status = subprocess.run([binary, 'status', '--json'], env=env,
                                    capture_output=True, timeout=10, check=True)
            info = json.loads(status.stdout)
            if info['installed'] is True:
                runtime_apps = {app['id']: app for app in info['apps']}
        except (OSError, ValueError, KeyError, subprocess.SubprocessError):
            pass

    def resolve(route, target):
        if route == 'runtime':
            if runtime_apps is None:
                raise ValueError('Runtime status unavailable')
            app = runtime_apps.get(target)
            if app and app['profile'] == 'ubuntu24-x86_64' and Path(app['file']).is_file() and (
                Path(app['file']).suffix.lower() == '.appimage' or os.access(app['file'], os.X_OK)
            ):
                return [binary, 'launch', '--app-id', target]
        elif route == 'desktop':
            entry = desktop_entry(target, env)
            if entry:
                return ['/usr/bin/gio', 'launch', entry]
        elif route == 'steam':
            helper = root / 'managed-app-runtime.py'
            if (helper.is_file() and os.access('/usr/games/steam', os.X_OK)
                    and steam_installed(target, env)):
                info = helper.lstat()
                if stat.S_ISREG(info.st_mode) and info.st_uid == 0 and not info.st_mode & 0o022:
                    return ['/usr/bin/python3', '-I', '-B', helper, 'steam', '-applaunch', target]
        return None

    if checking:
        states = []
        for route, target in routes:
            try:
                states.append('verified' if resolve(route, target) else 'missing')
            except (OSError, ValueError, KeyError, configparser.Error):
                states.append('unknown')
        print(json.dumps(states))
        return

    route, target = routes[0]
    command = resolve(route, target)
    if command is None:
        raise RuntimeError('Application is no longer available in the managed desktop')
    if route == 'runtime':
        os.execve(binary, command, env)
    bus = desktop_bus(root)
    if not bus:
        raise RuntimeError('Private desktop session bus is unavailable')
    env['DBUS_SESSION_BUS_ADDRESS'] = bus
    if route == 'steam':
        process = subprocess.Popen(command, env=env, stdin=subprocess.DEVNULL,
                                   stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                                   start_new_session=True)
        try:
            if process.wait(timeout=1) != 0:
                raise RuntimeError('Managed Steam launcher failed')
        except subprocess.TimeoutExpired:
            pass  # Steam continues in the managed desktop.
    else:
        subprocess.run(command, env=env, stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                       stderr=subprocess.DEVNULL, timeout=15, check=True)
    print(json.dumps({'status': 'requested'}))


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
    library = args[0] in ('library-check', 'library-launch')
    descriptor_path = root / 'runtime-session.json'
    descriptor = (trusted_json(descriptor_path)
                  if not library or descriptor_path.is_file() else None)
    user = pwd.getpwnam('noland-stream')
    if (user.pw_uid <= 0 or user.pw_gid <= 0 or user.pw_dir != str(root / 'session')
            or (library and (manifest.get('uid') != user.pw_uid or
                             manifest.get('gid') != user.pw_gid or
                             manifest.get('desktop') != 'plasma-x11' or
                             not re.fullmatch(r':(?:19[0-9]|2[0-8][0-9])', str(manifest.get('display')))))):
        raise RuntimeError('Managed desktop session identity changed')
    if descriptor is not None and (descriptor.get('version') != 1 or
            descriptor.get('engine') != 'proot' or descriptor.get('uid') != user.pw_uid or
            descriptor.get('gid') != user.pw_gid or descriptor.get('user') != user.pw_name or
            descriptor.get('home') != user.pw_dir or user.pw_dir != str(root / 'session') or
            descriptor.get('display') != manifest.get('display')):
        raise RuntimeError('Managed runtime session identity changed')
    runtime_available = descriptor is not None and binary.is_file()
    if runtime_available or not library:
        info = binary.lstat()
        if not stat.S_ISREG(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022:
            raise RuntimeError('Untrusted runtime companion')
    env = {
        'PATH': '/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin',
        'LANG': 'C.UTF-8', 'HOME': user.pw_dir, 'USER': user.pw_name,
        'LOGNAME': user.pw_name,
        'XDG_CONFIG_HOME': descriptor['xdgConfigHome'] if descriptor else str(root / 'session/config'),
        'XDG_DATA_HOME': descriptor['xdgDataHome'] if descriptor else str(root / 'session/data'),
        'XDG_STATE_HOME': descriptor['xdgStateHome'] if descriptor else str(root / 'session/state'),
    }
    os.setgroups([])
    os.setgid(user.pw_gid)
    os.setuid(user.pw_uid)
    os.chdir(user.pw_dir)
    if library:
        library_action(root, binary, args, manifest, env, runtime_available)
        return
    os.execve(str(binary), [str(binary), *args], env)


if __name__ == '__main__':
    try:
        main()
    except Exception as error:
        print(json.dumps({'error': str(error)}), file=sys.stderr)
        sys.exit(1)
