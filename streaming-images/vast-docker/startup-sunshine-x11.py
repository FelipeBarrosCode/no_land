"""Container-only persistent private desktop.

Invoke: python3 - NONCE [BASE64_UTF8_SUNSHINE_CONFIG [PHASE [EDID_BASE64 [GPU_BUS_ID]]]] < this-file
PHASE: configure, start (default), replace-configure, replace-start,
       migrate-plasma-configure, migrate-plasma-start.
Plasma migration accepts only the exact managed NVIDIA-XFCE runtime; an empty
config argument reuses its saved configuration (including non-default settings).
EDID_BASE64: required on first provisioning/replacement; empty reuses saved EDID.
GPU_BUS_ID: optional PCI:bus:device:function or nvidia-smi PCI hex notation;
when omitted, exactly one assigned GPU must be visible. Replacement only accepts
known managed Xvfb artifacts, preserves session credentials and backs up config.
The caller must already have authorized this allocation/container. No host repair.
Both phases use the protocol success token 'started'. Configure only provisions;
start (the default) additionally verifies service health, not NVENC/streaming.
State is retained across calls; changed configuration requires explicit operator action.

Control-only invocation: python3 -I -B - control-v1 NONCE ACTION INSTANCE_ID MODE_BASE64
ACTION is status/apply/restart/recover; MODE_BASE64 is JSON null or a DisplayModeSpec.
This path only accepts an existing authenticated runtime and existing startup lock.
Restart/recover can start the validated private supervisor and stopped workers.
Recover leaves healthy services running. Neither operation provisions or replaces EDID.
Selections survive control restarts and explicit managed starts; independent Xorg
crash recovery is not a selection replay hook (the hashed worker stays unchanged).
"""
import base64
import binascii
import fcntl
import hashlib
import ipaddress
import json
import os
from pathlib import Path
import pwd
import re
import secrets
import signal
import shutil
import stat
import subprocess
import sys
import time
from urllib.parse import urlsplit

SUNSHINE = '/opt/noland/sunshine-x11/bin/sunshine'
ROOT = Path('/opt/noland/runtime')
USER = 'noland-stream'
TOOLS = ('supervisord', 'supervisorctl', 'nvidia-smi', 'xauth', 'xdpyinfo',
         'dbus-run-session', 'dbus-launch', 'startplasma-x11', 'kwin_x11', 'plasmashell', 'kwriteconfig5',
         'pipewire', 'pipewire-pulse', 'wireplumber', 'pactl', 'useradd')
# Do not accept arbitrary Sunshine directives: prep commands, includes, paths and
# listener overrides would cross the session's security boundary.
ALLOWED = {
    'sunshine_name': r'[A-Za-z0-9 _.-]{1,64}',
    'encoder': r'(?:nvenc|software)',
    'fps': r'\[\s*\d{1,3}(?:\s*,\s*\d{1,3})*\s*\]',
    'resolutions': r'\[\s*\d{3,4}x\d{3,4}(?:\s*,\s*\d{3,4}x\d{3,4})*\s*\]',
    'hevc_mode': r'[0123]', 'av1_mode': r'[0123]',
    'port': r'[0-9]{1,5}',
    'origin_web_ui_allowed': r'(?:pc|lan|all)',
    'csrf_allowed_origins': r'[A-Za-z0-9:/.,\[\]-]{0,2048}',
    'system_tray': r'(?:enabled|disabled)',
    'upnp': r'(?:on|off|enabled|disabled)',
    'minimum_fps_target': r'[0-9]{1,3}',
    'capture': r'(?:x11|kms|nvfbc|wlr|portal|kwin)?',
    'nvenc_latency_over_power': r'(?:enabled|disabled)',
    'nvenc_preset': r'[1-7]',
    'fec_percentage': r'[0-9]{1,3}',
    'output_name': r'[A-Za-z0-9_.:-]{0,128}',
    'ping_timeout': r'[0-9]{1,6}',
    'bind_address': r'[A-Fa-f0-9:.]{1,45}',
}
RANGES = {'port': (1024, 65514), 'minimum_fps_target': (0, 240),
          'fec_percentage': (0, 100), 'ping_timeout': (1000, 300000)}
# Apply before serialization, never rely on duplicate-key parsing order.
SESSION_OVERRIDES = {
    'port': '47989', 'bind_address': '127.0.0.1', 'capture': 'nvfbc',
    'output_name': '0', 'upnp': 'off', 'origin_web_ui_allowed': 'pc',
    'csrf_allowed_origins': 'https://localhost:47990,https://127.0.0.1:47990',
    'system_tray': 'disabled',
}
EDITABLE_SUNSHINE = {'nvenc_preset': (1, 7), 'fec_percentage': (0, 100)}
SUNSHINE_BASE_TAG = '# noland-sunshine-base-v1 '


def sunshine_settings_patch(values):
    if not isinstance(values, dict) or not values.keys() <= EDITABLE_SUNSHINE.keys():
        raise Failure('invalid_sunshine_settings')
    result = {}
    for key, value in values.items():
        if type(value) is int:
            value = str(value)
        low, high = EDITABLE_SUNSHINE[key]
        if not isinstance(value, str) or not re.fullmatch(r'[0-9]{1,3}', value) or not low <= int(value) <= high:
            raise Failure('invalid_sunshine_settings')
        result[key] = str(int(value))
    return result


def sunshine_fields(config):
    return dict(line.split(' = ', 1) for line in config.splitlines())


def render_sunshine_settings(base, overrides):
    fields = sunshine_fields(base)
    overrides = {key: value for key, value in overrides.items() if fields.get(key) != value}
    if not overrides:
        return base
    originals = {key: fields.get(key) for key in overrides}
    fields.update(overrides)
    comment = SUNSHINE_BASE_TAG + json.dumps(originals, sort_keys=True, separators=(',', ':')) + '\n'
    return comment + ''.join(f'{key} = {value}\n' for key, value in sorted(fields.items()))


def split_sunshine_settings(config):
    """Verify the original provisioning config separately from the editable values."""
    if not config.startswith(SUNSHINE_BASE_TAG):
        return config, {}
    comment, _, effective = config.partition('\n')
    try:
        originals = json.loads(comment[len(SUNSHINE_BASE_TAG):])
        if not isinstance(originals, dict) or not originals.keys() <= EDITABLE_SUNSHINE.keys():
            raise ValueError()
        fields = sunshine_fields(effective)
        overrides = sunshine_settings_patch({key: fields[key] for key in originals})
        for key, value in originals.items():
            if value is None:
                del fields[key]
            else:
                fields[key] = value
        base = ''.join(f'{key} = {value}\n' for key, value in sorted(fields.items()))
        if render_sunshine_settings(base, overrides) != config:
            raise ValueError()
        return base, overrides
    except (KeyError, ValueError, Failure):
        raise Failure('configuration_changed') from None

# Kept as a literal because the entry point is delivered via stdin, not a file.
LEGACY_WORKER = r'''import http.client
import json
import os
from pathlib import Path
import signal
import socket
import subprocess
import sys
import time

root = Path(sys.argv[1])
meta = json.loads((root / 'manifest.json').read_text())
state = root / 'session'
children = []

def run(args, **kwargs):
    return subprocess.run(args, check=True, timeout=5, stdin=subprocess.DEVNULL,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE, **kwargs)

def spawn(args):
    child = subprocess.Popen(args, stdin=subprocess.DEVNULL)
    children.append(child)
    return child

def alive():
    if any(child.poll() is not None for child in children):
        raise RuntimeError('session component exited')

def wait_for(check):
    deadline = time.monotonic() + 25
    while time.monotonic() < deadline:
        alive()
        try:
            if check():
                return
        except (OSError, subprocess.SubprocessError, http.client.HTTPException):
            pass
        time.sleep(.25)
    raise RuntimeError('session readiness timeout')

def owned_listener(pid):
    # Runs as the same uid as Sunshine; never reads another desktop's environment.
    inodes = set()
    for fd in Path('/proc', str(pid), 'fd').iterdir():
        try:
            target = os.readlink(fd)
            if target.startswith('socket:['):
                inodes.add(target[8:-1])
        except FileNotFoundError:
            pass
    rows = Path('/proc/net/tcp').read_text().splitlines()[1:]
    return any(row.split()[1] == '0100007F:BB75' and
               row.split()[3] == '0A' and row.split()[9] in inodes for row in rows)

def server_ready(child):
    alive()
    if not owned_listener(child.pid):
        return False
    conn = http.client.HTTPConnection('127.0.0.1', 47989, timeout=1)
    try:
        conn.request('GET', '/serverinfo')
        response = conn.getresponse()
        ok = response.status == 200 and b'<hostname>' in response.read(16384)
        alive()
        return ok and owned_listener(child.pid)
    finally:
        conn.close()

def check_ports():
    reservations = []
    try:
        for kind, ports in ((socket.SOCK_STREAM, (47984, 47989, 47990, 48010)),
                            (socket.SOCK_DGRAM, (47998, 47999, 48000))):
            for port in ports:
                sock = socket.socket(socket.AF_INET, kind)
                reservations.append(sock)
                # TCP TIME_WAIT must not block restart; active listeners still fail.
                # No UDP reuse, SO_REUSEPORT, process killing, or alternate ports.
                if kind == socket.SOCK_STREAM:
                    sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
                sock.bind(('127.0.0.1', port))
    finally:
        for sock in reservations:
            sock.close()

def stop(_sig, _frame):
    raise SystemExit(0)

for sig in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
    signal.signal(sig, stop)
os.umask(0o077)
health = state / 'health.json'
try:
    health.unlink(missing_ok=True)
    # Never remove X locks/sockets: even a stale collision is not ours to repair.
    display = meta['display']
    number = display[1:]
    if Path('/tmp/.X' + number + '-lock').exists() or Path('/tmp/.X11-unix/X' + number).exists():
        raise RuntimeError('owned display unavailable')
    check_ports()
    spawn(['Xvfb', display, '-screen', '0', '1920x1080x24', '-nolisten', 'tcp',
           '-auth', str(root / 'Xauthority'), '-noreset', '+extension', 'XTEST'])
    wait_for(lambda: b'XTEST' in run(['xdpyinfo']).stdout)
    # Authentication must actually be enforced, not merely configured.
    bad_env = dict(os.environ, XAUTHORITY=str(state / 'no-authority'))
    denied = subprocess.run(['xdpyinfo'], env=bad_env, stdin=subprocess.DEVNULL,
                            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=5)
    if denied.returncode == 0:
        raise RuntimeError('X server accepts unauthenticated clients')
    spawn(['pulseaudio', '--daemonize=no', '--exit-idle-time=-1', '--use-pid-file=no',
           '--disallow-exit=yes', '--disable-shm=yes', '-n', '-F', str(root / 'pulse.pa')])
    wait_for(lambda: run(['pactl', 'info']).returncode == 0)
    spawn(['xfce4-session'])
    sunshine = spawn(['/opt/noland/sunshine-x11/bin/sunshine', str(root / 'sunshine.conf')])
    wait_for(lambda: server_ready(sunshine))
    while True:
        alive()
        if not server_ready(sunshine):
            raise RuntimeError('owned Sunshine listener lost')
        run(['xdpyinfo'])
        run(['pactl', 'info'])
        temporary = state / 'health.tmp'
        temporary.write_text(json.dumps({'token': meta['token'], 'pid': sunshine.pid,
                                         'time': time.time()}))
        temporary.replace(health)
        time.sleep(1)
finally:
    health.unlink(missing_ok=True)
    # Only our own children. Supervisor's stopasgroup/killasgroup also reaps
    # desktop descendants when the worker exits or is forcibly stopped.
    for child in reversed(children):
        if child.poll() is None:
            child.terminate()
    deadline = time.monotonic() + 5
    for child in reversed(children):
        try:
            child.wait(timeout=max(.01, deadline - time.monotonic()))
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait()
    # Reap XFCE helpers too, without signalling any pre-existing desktop.
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    os.killpg(os.getpgrp(), signal.SIGTERM)
'''


# Retain exact legacy bytes for conservative migration recognition, not execution.
NVIDIA_XFCE_WORKER = LEGACY_WORKER.replace('''    # Never remove X locks/sockets: even a stale collision is not ours to repair.
    display = meta['display']
    number = display[1:]
    if Path('/tmp/.X' + number + '-lock').exists() or Path('/tmp/.X11-unix/X' + number).exists():
        raise RuntimeError('owned display unavailable')
    check_ports()
    spawn(['Xvfb', display, '-screen', '0', '1920x1080x24', '-nolisten', 'tcp',
           '-auth', str(root / 'Xauthority'), '-noreset', '+extension', 'XTEST'])
    wait_for(lambda: b'XTEST' in run(['xdpyinfo']).stdout)
''', '''    import ctypes
    # Fail closed if the NVIDIA capture API is not available to the desktop uid.
    nvfbc = ctypes.CDLL('libnvidia-fbc.so.1')
    nvfbc.NvFBCCreateInstance
    check_ports()
    wait_for(lambda: all(extension in run(['xdpyinfo']).stdout
                         for extension in (b'XTEST', b'NV-CONTROL', b'NV-GLX')))
''')

# Keep both previous worker generations byte-exact for authenticated migration.
# Plasma 5 must stay inside the private dbus-run-session/process group rather
# than handing its services to a shared systemd user manager.
WORKER = NVIDIA_XFCE_WORKER.replace("    spawn(['xfce4-session'])", '''    os.environ.update(XDG_SESSION_TYPE='x11', XDG_CURRENT_DESKTOP='KDE',
                      XDG_SESSION_DESKTOP='KDE', DESKTOP_SESSION='plasma',
                      QT_QPA_PLATFORM='xcb')
    run(['kwriteconfig5', '--file', 'startkderc', '--group', 'General',
         '--key', 'systemdBoot', 'false'])
    spawn(['startplasma-x11'])''').replace('# Reap XFCE helpers too,', '# Reap Plasma helpers too,')

# Retain the exact managed PulseAudio generation for explicit, authenticated
# migration. Neither provider audio processes nor provider configuration is used.
PULSE_WORKER = WORKER
WORKER = PULSE_WORKER.replace(
    """    spawn(['pulseaudio', '--daemonize=no', '--exit-idle-time=-1', '--use-pid-file=no',
           '--disallow-exit=yes', '--disable-shm=yes', '-n', '-F', str(root / 'pulse.pa')])
    wait_for(lambda: run(['pactl', 'info']).returncode == 0)""",
    """    audio_env = dict(os.environ, PIPEWIRE_CONFIG_DIR=str(root),
                     PIPEWIRE_CONFIG_PREFIX='', WIREPLUMBER_CONFIG_DIR=str(root))
    def audio_spawn(args):
        child = subprocess.Popen(args, stdin=subprocess.DEVNULL, env=audio_env)
        children.append(child)
        return child
    audio_spawn(['/usr/bin/pipewire', '-c', 'pipewire.conf'])
    wait_for(lambda: (state / 'run/pipewire-0').is_socket())
    audio_spawn(['/usr/bin/wireplumber', '-c', 'wireplumber.conf',
                 '--profile=noland'])
    audio_spawn(['/usr/bin/pipewire-pulse', '-c', 'pipewire-pulse.conf'])
    wait_for(audio_ready)
    run(['pactl', 'set-default-sink', 'noland'])
    run(['pactl', 'set-default-source', 'noland.monitor'])"""
).replace("        run(['pactl', 'info'])", "        audio_health()").replace(
    'def check_ports():',
    '''def audio_health():
    info = json.loads(run(['pactl', '--format=json', 'info']).stdout)
    if 'PipeWire' not in info.get('server_name', ''):
        raise RuntimeError('managed PipeWire server is required')
    sinks = json.loads(run(['pactl', '--format=json', 'list', 'sinks']).stdout)
    if not any(sink.get('name') == 'noland' for sink in sinks):
        raise RuntimeError('managed audio sink is missing')
    if info.get('default_sink_name') not in {sink.get('name') for sink in sinks}:
        raise RuntimeError('managed default audio output is unavailable')

def audio_ready():
    try:
        audio_health()
        return True
    except (OSError, ValueError, RuntimeError, subprocess.SubprocessError):
        return False

def check_ports():''')


def pipewire_files():
    # Docker has no guaranteed RT scheduling. Keep graph and capture buffering
    # aligned at 512 frames (10.67 ms); 256 still produced live capture xruns.
    # Explicit private configs bypass provider /etc and user drop-ins.
    core = '''context.properties = {
    core.daemon = true
    core.name = pipewire-0
    default.clock.rate = 48000
    default.clock.allowed-rates = [ 48000 ]
    default.clock.quantum = 512
    default.clock.min-quantum = 512
    default.clock.max-quantum = 1024
    default.clock.quantum-limit = 8192
}
context.spa-libs = {
    audio.convert.* = audioconvert/libspa-audioconvert
    support.* = support/libspa-support
}
context.modules = [
    { name = libpipewire-module-rt flags = [ ifexists nofail ]
      args = { nice.level = -11 rt.prio = 88 } }
    { name = libpipewire-module-protocol-native }
    { name = libpipewire-module-profiler }
    { name = libpipewire-module-metadata }
    { name = libpipewire-module-spa-device-factory }
    { name = libpipewire-module-spa-node-factory }
    { name = libpipewire-module-client-node }
    { name = libpipewire-module-client-device }
    { name = libpipewire-module-access }
    { name = libpipewire-module-adapter }
    { name = libpipewire-module-link-factory }
    { name = libpipewire-module-session-manager }
]
context.objects = [
    { factory = spa-node-factory args = {
        factory.name = support.node.driver node.name = Dummy-Driver
        node.group = pipewire.dummy priority.driver = 20000
    } }
]
'''
    pulse = '''context.properties = { }
context.spa-libs = {
    audio.convert.* = audioconvert/libspa-audioconvert
    support.* = support/libspa-support
}
context.modules = [
    { name = libpipewire-module-rt flags = [ ifexists nofail ] }
    { name = libpipewire-module-protocol-native }
    { name = libpipewire-module-client-node }
    { name = libpipewire-module-adapter }
    { name = libpipewire-module-metadata }
    { name = libpipewire-module-protocol-pulse }
]
pulse.properties = {
    server.address = [ "unix:SOCKET" ]
    pulse.min.req = 512/48000
    pulse.default.req = 512/48000
    pulse.min.frag = 512/48000
    pulse.default.frag = 512/48000
    pulse.default.tlength = 512/48000
    pulse.min.quantum = 512/48000
    pulse.default.format = F32
    pulse.default.position = [ FL FR ]
}
stream.properties = { node.latency = 512/48000 }
pulse.cmd = [
    { cmd = "load-module" args = "module-null-sink sink_name=noland rate=48000 channels=2" }
]
'''.replace('SOCKET', str(ROOT / 'session/run/pulse/native'))
    # Load distribution WirePlumber policy code, not provider configuration.
    # Our private profile disables all physical/Bluetooth/camera discovery.
    vendor = read_private(Path('/usr/share/wireplumber/wireplumber.conf'))
    if 'wireplumber.profiles' not in vendor:
        raise Failure('pipewire_policy_unsupported')
    policy = vendor + '''
wireplumber.profiles = {
    noland = {
        check.no-media-session = required
        metadata.sm-settings = required
        support.settings = required
        support.log-settings = required
        metadata.sm-objects = required
        policy.standard = required
        hardware.audio = disabled
        hardware.bluetooth = disabled
        hardware.video-capture = disabled
        monitor.alsa = disabled
        monitor.alsa-midi = disabled
        monitor.bluez = disabled
        monitor.bluez-midi = disabled
        monitor.v4l2 = disabled
        monitor.libcamera = disabled
        support.dbus = disabled
        support.portal-permissionstore = disabled
    }
}
wireplumber.settings = {
    linking.allow-moving-streams = true
    linking.follow-default-target = true
    node.stream.restore-target = false
}
'''
    return {'pipewire.conf': core, 'pipewire-pulse.conf': pulse, 'wireplumber.conf': policy}


def ensure_pipewire_files(user):
    files = pipewire_files()
    changes = []
    # Validate the entire set before accepting recognized timing upgrades.
    # Unknown edits still fail closed, without partially changing other files.
    for name, content in files.items():
        path = ROOT / name
        if path.exists() or path.is_symlink():
            current = read_private(path)
            if current == content:
                continue
            if name == 'pipewire.conf':
                old = content.replace('default.clock.quantum = 512\n',
                                      'default.clock.quantum = 256\n', 1)
                old = old.replace('default.clock.min-quantum = 512\n',
                                  'default.clock.min-quantum = 256\n', 1)
                candidates = [(old, 'pipewire.conf.quantum256.bak'),
                              (old.replace('default.clock.min-quantum = 256\n',
                                           'default.clock.min-quantum = 128\n', 1),
                               'pipewire.conf.quantum128.bak')]
            elif name == 'pipewire-pulse.conf':
                old = content.replace('512/48000', '256/48000')
                candidates = [(old, 'pipewire-pulse.conf.minimum256.bak')]
                for key in ('pulse.min.req', 'pulse.min.frag', 'pulse.min.quantum'):
                    old = old.replace(f'{key} = 256/48000\n', f'{key} = 128/48000\n', 1)
                candidates.append((old, 'pipewire-pulse.conf.minimum128.bak'))
            else:
                raise Failure('audio_configuration_changed')
            match = next(((legacy, backup) for legacy, backup in candidates if current == legacy), None)
            if match is None:
                raise Failure('audio_configuration_changed')
            legacy, backup = match
            backup = ROOT / backup
            if backup.exists() or backup.is_symlink():
                if read_private(backup) != legacy:
                    raise Failure('audio_configuration_changed')
            changes.append((path, content, legacy, backup))
        else:
            changes.append((path, content, None, None))
    for path, content, legacy, backup in changes:
        if legacy is not None:
            if not backup.exists():
                write_private(backup, legacy, user.pw_gid)
            replace_private(path, content, user.pw_gid)
        else:
            write_private(path, content, user.pw_gid)


def validate_pipewire_files():
    for name, content in pipewire_files().items():
        if read_private(ROOT / name) != content:
            raise Failure('audio_configuration_changed')

XORG_WORKER = r'''import json
import os
from pathlib import Path
import sys
root = Path(sys.argv[1])
meta = json.loads((root / 'manifest.json').read_text())
number = meta['display'][1:]
# Never unlink even stale locks belonging to another X server.
if any(p.exists() or p.is_symlink() for p in
       (Path('/tmp/.X' + number + '-lock'), Path('/tmp/.X11-unix/X' + number))):
    raise RuntimeError('owned display unavailable')
os.execv('/usr/lib/xorg/Xorg', ['/usr/lib/xorg/Xorg', meta['display'],
    '-config', str(root / 'xorg.conf'), '-configdir', str(root / 'xorg-config.d'),
    '-modulepath', str(root / 'modules') + ',/usr/lib/xorg/modules',
    '-logfile', str(root / 'control/Xorg.log'), '-auth', str(root / 'Xauthority'),
    '-nolisten', 'tcp', '-novtswitch', '-sharevts', '-noreset',
    '-isolateDevice', meta['gpu_bus_id']])
'''


class Failure(Exception):
    pass


def shared_config(encoded):
    if len(encoded) > 32768:
        raise Failure('invalid_config')
    try:
        text = base64.b64decode(encoded, validate=True).decode('utf-8')
    except (ValueError, UnicodeError, binascii.Error):
        raise Failure('invalid_config')
    values = {'encoder': 'nvenc', 'sunshine_name': 'No Land'}
    seen = set()
    for line in text.splitlines():
        line = line.strip()
        if not line or line.startswith('#'):
            continue
        key, separator, value = line.partition('=')
        key, value = key.strip(), value.strip()
        if not separator or key not in ALLOWED or key in seen or not re.fullmatch(ALLOWED[key], value):
            raise Failure('unsupported_config')
        if key in RANGES and not RANGES[key][0] <= int(value) <= RANGES[key][1]:
            raise Failure('unsupported_config')
        if key == 'bind_address':
            try:
                ipaddress.ip_address(value)
            except ValueError:
                raise Failure('unsupported_config')
        if key == 'csrf_allowed_origins' and value:
            for origin in value.split(','):
                try:
                    parsed = urlsplit(origin)
                    if (parsed.scheme not in ('http', 'https') or not parsed.hostname or
                            parsed.username or parsed.password or parsed.path or
                            parsed.query or parsed.fragment or
                            (parsed.port is not None and not 1 <= parsed.port <= 65535)):
                        raise ValueError()
                except ValueError:
                    raise Failure('unsupported_config')
        seen.add(key)
        values[key] = value
    values.update(SESSION_OVERRIDES)
    return ''.join(f'{key} = {value}\n' for key, value in sorted(values.items()))


def command(args, **kwargs):
    return subprocess.run(args, check=True, timeout=15, stdin=subprocess.DEVNULL,
                          stdout=subprocess.PIPE, stderr=subprocess.PIPE, **kwargs)


def secure_root():
    # Refuse symlinks or writable ancestors before creating privileged files.
    for path in (ROOT.parent.parent, ROOT.parent, ROOT):
        created = False
        if not path.exists():
            path.mkdir(mode=0o700)
            created = True
        info = path.lstat()
        if not stat.S_ISDIR(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022:
            raise Failure('unsafe_runtime_path')
        if created:
            # mkdir's mode is filtered by the SSH umask. Only normalize paths
            # created here, never loosen an unrelated existing parent directory.
            fd = os.open(path, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
            try:
                os.fchmod(fd, 0o700 if path == ROOT else 0o755)
            finally:
                os.close(fd)
        elif path != ROOT and not info.st_mode & stat.S_IXOTH:
            # The dedicated account has no supplementary groups. Require public
            # traversal on shared ancestors rather than changing their policy.
            raise Failure('unsafe_runtime_path')


def write_private(path, content, gid):
    fd = os.open(path, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o640)
    with os.fdopen(fd, 'w') as stream:
        os.fchown(stream.fileno(), 0, gid)
        stream.write(content)
        stream.flush()
        os.fchmod(stream.fileno(), 0o640)


def legacy_supervisor_config(root):
    return f'''[unix_http_server]
file={root}/session/supervisor.sock
chmod=0600
[supervisord]
logfile={root}/session/supervisord.log
logfile_maxbytes=2MB
logfile_backups=2
pidfile={root}/session/supervisord.pid
childlogdir={root}/session
umask=0077
[rpcinterface:supervisor]
supervisor.rpcinterface_factory=supervisor.rpcinterface:make_main_rpcinterface
[supervisorctl]
serverurl=unix://{root}/session/supervisor.sock
[program:desktop]
command=/usr/bin/dbus-run-session -- /usr/bin/python3 {root}/worker.py {root}
directory={root}/session
autostart=true
autorestart=true
startsecs=2
startretries=3
stopasgroup=true
killasgroup=true
stopwaitsecs=10
stdout_logfile={root}/session/desktop.log
stdout_logfile_maxbytes=5MB
stdout_logfile_backups=2
redirect_stderr=true
'''


def supervisor_config(root):
    # All root supervisor files live outside the desktop-writable session tree.
    config = legacy_supervisor_config(root).replace(f'{root}/session/supervisor',
                                                   f'{root}/control/supervisor')
    config = config.replace(f'childlogdir={root}/session', f'childlogdir={root}/control')
    config = config.replace('[supervisord]\n', '[supervisord]\nuser=root\n')
    config = config.replace('[program:desktop]\n',
                            f'[program:desktop]\nuser={USER}\npriority=20\n'
                            f'environment=HOME="{root}/session",USER="{USER}",LOGNAME="{USER}"\n')
    config = config.replace(f'stdout_logfile={root}/session/desktop.log',
                            f'stdout_logfile={root}/control/desktop.log')
    return config + f'''[program:xorg]
command=/usr/bin/python3 {root}/xorg-worker.py {root}
directory={root}
user=root
priority=10
autostart=true
autorestart=true
startsecs=2
startretries=3
stopasgroup=true
killasgroup=true
stopwaitsecs=10
stdout_logfile={root}/control/xorg.log
stdout_logfile_maxbytes=5MB
stdout_logfile_backups=2
redirect_stderr=true
'''


def read_private(path, binary=False):
    fd = os.open(path, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    options = {} if binary else {'encoding': 'utf-8', 'newline': ''}
    with os.fdopen(fd, 'rb' if binary else 'r', **options) as stream:
        info = os.fstat(stream.fileno())
        if not stat.S_ISREG(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022:
            raise Failure('unsafe_runtime_path')
        if info.st_size > 131072:
            raise Failure('unsafe_runtime_path')
        content = stream.read(131073)
        if len(content) > 131072:
            raise Failure('unsafe_runtime_path')
        return content


def replace_private(path, content, gid):
    temporary = path.with_name(path.name + '.' + secrets.token_hex(16) + '.tmp')
    write_private(temporary, content, gid)
    try:
        os.replace(temporary, path)
    finally:
        temporary.unlink(missing_ok=True)


def fixed_config(legacy_audio=False, blank_audio=False):
    state = ROOT / 'session'
    return (f'address_family = ipv4\n'
            # Match KVM's automatic monitor selection: Sunshine switches to its
            # own sink during streaming and must record that same sink's monitor.
            + ('audio_sink = noland\nvirtual_sink = noland\n' if legacy_audio else
               'audio_sink = \nvirtual_sink = \n' if blank_audio else '') +
            f'file_apps = {ROOT}/apps.json\n'
            f'file_state = {state}/sunshine-state.json\n'
            f'credentials_file = {state}/sunshine-state.json\n'
            f'pkey = {state}/credentials/cakey.pem\ncert = {state}/credentials/cacert.pem\n')


def migrate_runtime(config, user, meta):
    current = ("                # TCP TIME_WAIT must not block restart; active listeners still fail.\n"
               "                # No UDP reuse, SO_REUSEPORT, process killing, or alternate ports.\n"
               "                if kind == socket.SOCK_STREAM:\n"
               "                    sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)\n")
    old_worker = LEGACY_WORKER.replace(current,
        "                # No reuse options, process killing, or alternate port selection.\n", 1)
    legacy = config.replace("\ncapture = nvfbc\n", "\ncapture = x11\n")
    variants = (legacy, legacy.replace("\noutput_name = 0\n", "\noutput_name = \n"))
    previous = read_private(ROOT / "sunshine.conf")
    worker = read_private(ROOT / "worker.py")
    supervisor = read_private(ROOT / "supervisord.conf")
    if (worker not in (LEGACY_WORKER, old_worker) or
            supervisor != legacy_supervisor_config(ROOT) or
            not any(previous == variant + fixed_config() and meta["digest"] ==
                    hashlib.sha256((variant + worker + supervisor).encode()).hexdigest()
                    for variant in variants)):
        raise Failure("configuration_changed")
    read_private(ROOT / 'Xauthority', binary=True)
    for name in ('control', 'xorg-config.d', 'modules', 'monitor.edid', 'edid.base64',
                 'xorg.conf', 'xorg-worker.py', 'Xauthority.xvfb.bak'):
        path = ROOT / name
        if path.exists() or path.is_symlink():
            raise Failure('incomplete_replacement')
    names = ("sunshine.conf", "worker.py", "supervisord.conf", "manifest.json")
    if any((ROOT / (name + ".xvfb.bak")).exists() or
           (ROOT / (name + ".xvfb.bak")).is_symlink() for name in names):
        raise Failure("incomplete_replacement")
    # Contact only the exact known private user supervisor, never the system one.
    options = dict(user=user.pw_uid, group=user.pw_gid, extra_groups=[],
                   env=session_env(user, meta), cwd=ROOT / "session")
    ctl = ["supervisorctl", "-c", str(ROOT / "supervisord.conf")]
    sock = ROOT / "session/supervisor.sock"
    try:
        command(ctl + ["pid"], **options)
    except subprocess.CalledProcessError:
        if sock.exists() or sock.is_symlink():
            raise Failure("supervisor_unreachable")
    else:
        command(ctl + ["shutdown"], **options)
        deadline = time.monotonic() + 15
        while sock.exists() and time.monotonic() < deadline:
            time.sleep(.25)
        if sock.exists():
            raise Failure("supervisor_shutdown_timeout")
    for name in names:
        os.link(ROOT / name, ROOT / (name + ".xvfb.bak"), follow_symlinks=False)


def validate_edid(data):
    if (not data or len(data) % 128 or len(data) > 32768 or
            data[:8] != b'\x00\xff\xff\xff\xff\xff\xff\x00' or
            len(data) != 128 * (1 + data[126]) or
            any(sum(data[n:n + 128]) % 256 for n in range(0, len(data), 128))):
        raise Failure('invalid_edid')
    return data


def gpu_bus_id(value):
    match = re.fullmatch(r'PCI:(\d+)(?:@(\d+))?:(\d+):(\d+)', value)
    if match:
        bus, domain, device, function = (int(v or '0') for v in match.groups())
    else:
        match = re.fullmatch(r'([0-9a-fA-F]{4,8}):([0-9a-fA-F]{2}):([0-9a-fA-F]{2})\.([0-7])', value)
        if not match:
            raise Failure('invalid_gpu_bus_id')
        domain, bus, device, function = (int(v, 16) for v in match.groups())
    if domain > 65535 or bus > 255 or device > 31 or function > 7:
        raise Failure('invalid_gpu_bus_id')
    return f'PCI:{bus}' + (f'@{domain}' if domain else '') + f':{device}:{function}'


def hardware(encoded_edid, requested_gpu):
    if encoded_edid:
        if len(encoded_edid) > 44000:
            raise Failure('invalid_edid')
        try:
            edid = base64.b64decode(encoded_edid, validate=True)
        except (ValueError, binascii.Error):
            raise Failure('invalid_edid')
    elif (ROOT / 'edid.base64').exists():
        edid = base64.b64decode(read_private(ROOT / 'edid.base64'), validate=True)
    else:
        raise Failure('edid_required')
    validate_edid(edid)
    rows = command(['nvidia-smi', '--query-gpu=pci.bus_id,driver_version',
                    '--format=csv,noheader,nounits']).stdout.decode().splitlines()
    assigned = {}
    for row in rows:
        bus, version = (part.strip() for part in row.split(','))
        if not re.fullmatch(r'\d+(?:\.\d+){1,3}', version):
            raise Failure('invalid_driver_version')
        assigned[gpu_bus_id(bus)] = version
    if requested_gpu:
        bus = gpu_bus_id(requested_gpu)
        if bus not in assigned:
            raise Failure('gpu_not_assigned')
    elif len(assigned) == 1:
        bus = next(iter(assigned))
    else:
        raise Failure('gpu_selection_required')
    driver = Path('/opt/nvidia-drivers/lib64')
    modules = {'drivers/nvidia_drv.so': str(driver / 'nvidia_drv.so'),
               'extensions/libglxserver_nvidia.so': str(driver / ('libglxserver_nvidia.so.' + assigned[bus]))}
    if not os.access('/usr/lib/xorg/Xorg', os.X_OK) or any(not Path(p).is_file() for p in modules.values()):
        raise Failure('missing_nvidia_xorg')
    return {'gpu_bus_id': bus, 'driver_version': assigned[bus],
            'edid': base64.b64encode(edid).decode(), 'modules': modules}


def xorg_config(hw, output='DFP-0'):
    if not re.fullmatch(r'DFP-[0-9]{1,2}', output):
        raise Failure('invalid_display_output')
    return f'''Section "ServerFlags"
    Option "AutoAddDevices" "False"
    Option "AutoAddGPU" "False"
EndSection
Section "ServerLayout"
    Identifier "NoLand"
    Screen 0 "Screen0"
EndSection
Section "Device"
    Identifier "AssignedGPU"
    Driver "nvidia"
    BusID "{hw['gpu_bus_id']}"
    Option "ProbeAllGpus" "False"
    Option "AllowEmptyInitialConfiguration" "True"
    Option "ConnectedMonitor" "{output}"
    Option "UseDisplayDevice" "{output}"
    Option "CustomEDID" "{output}:{ROOT}/monitor.edid"
EndSection
Section "Screen"
    Identifier "Screen0"
    Device "AssignedGPU"
    DefaultDepth 24
    SubSection "Display"
        Depth 24
        Modes "nvidia-auto-select"
    EndSubSection
EndSection
'''


def configured_xorg_output(hw):
    config = read_private(ROOT / 'xorg.conf')
    match = re.search(r'^    Option "ConnectedMonitor" "(DFP-[0-9]{1,2})"$', config, re.M)
    if not match or config != xorg_config(hw, match[1]):
        raise Failure('configuration_changed')
    return match[1]


def higher_clock_output(log, current, required_mhz):
    limits = {}
    pattern = re.compile(
        r'NVIDIA\(GPU-0\): (?:[^\r\n]* \()?(DFP-[0-9]{1,2})(?:\))?: '
        r'(\d+(?:\.\d+)?) MHz maximum pixel clock$')
    for line in log.splitlines():
        match = pattern.search(line)
        if match:
            limits[match[1]] = float(match[2])
    if current not in limits or limits[current] >= required_mhz:
        return None
    candidates = sorted(limits, key=lambda output: (-limits[output], int(output[4:])))
    return candidates[0] if limits[candidates[0]] >= required_mhz else None


def preferred_edid_timing(hw):
    timing = base64.b64decode(hw['edid'])[54:72]
    clock = int.from_bytes(timing[:2], 'little') * 10000
    if not clock:
        return None
    width = timing[2] + ((timing[4] & 0xf0) << 4)
    height = timing[5] + ((timing[7] & 0xf0) << 4)
    htotal = width + timing[3] + ((timing[4] & 0x0f) << 8)
    vtotal = height + timing[6] + ((timing[7] & 0x0f) << 8)
    if not htotal or not vtotal or timing[17] & 0x80:
        return None
    return (dict(width=width, height=height, refreshMillihz=round(clock * 1000 / (htotal * vtotal))),
            clock / 1000000)


def install_xorg(hw, gid):
    for name in ('control', 'xorg-config.d', 'modules', 'modules/drivers', 'modules/extensions'):
        path = ROOT / name
        path.mkdir(mode=0o750)
        os.chown(path, 0, gid)
        path.chmod(0o700 if name == 'control' else 0o750)
    for name, target in hw['modules'].items():
        (ROOT / 'modules' / name).symlink_to(target)
    write_private(ROOT / 'edid.base64', hw['edid'], gid)
    fd = os.open(ROOT / 'monitor.edid', os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW, 0o640)
    with os.fdopen(fd, 'wb') as stream:
        os.fchown(stream.fileno(), 0, gid)
        os.fchmod(stream.fileno(), 0o640)
        stream.write(base64.b64decode(hw['edid']))
    write_private(ROOT / 'xorg.conf', xorg_config(hw), gid)
    write_private(ROOT / 'xorg-worker.py', XORG_WORKER, gid)


def runtime_digest(config, hw, worker):
    return hashlib.sha256((config + worker + supervisor_config(ROOT) + XORG_WORKER +
                           xorg_config(hw) + json.dumps(hw, sort_keys=True)).encode()).hexdigest()


def migrate_plasma(config, hw, user, meta):
    # Authenticate all immutable NVIDIA inputs before contacting a supervisor.
    validate_privileged_paths()
    if (meta.get('desktop') is not None or
            meta['digest'] != runtime_digest(config, hw, NVIDIA_XFCE_WORKER) or
            read_private(ROOT / 'worker.py') != NVIDIA_XFCE_WORKER or
            meta.get('gpu_bus_id') != hw['gpu_bus_id']):
        raise Failure('configuration_changed')
    names = ('worker.py', 'manifest.json')
    for name in names:
        path = ROOT / (name + '.xfce.bak')
        if path.exists() or path.is_symlink():
            raise Failure('incomplete_replacement')
    options = dict(env=dict(session_env(user, meta), HOME=str(ROOT), USER='root',
                           LOGNAME='root', PYTHONNOUSERSITE='1'), cwd=ROOT)
    ctl = ['supervisorctl', '-c', str(ROOT / 'supervisord.conf')]
    try:
        command(ctl + ['pid'], **options)
    except subprocess.CalledProcessError:
        sock = ROOT / 'control/supervisor.sock'
        if sock.exists() or sock.is_symlink():
            raise Failure('supervisor_unreachable')
    else:
        status = subprocess.run(ctl + ['status', 'desktop'], stdin=subprocess.DEVNULL,
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                timeout=5, **options).stdout.decode()
        if not re.match(r'^desktop\s+(?:RUNNING|STARTING|STOPPING|BACKOFF|STOPPED|EXITED|FATAL)\b', status):
            raise Failure('supervisor_unreachable')
        if not re.match(r'^desktop\s+(?:STOPPED|EXITED|FATAL)\b', status):
            command(ctl + ['stop', 'desktop'], **options)
    # Only the desktop group is stopped; Xorg and its authority stay live.
    # Atomic replacement leaves hard-linked backups intact. Never touch session
    # state/certificates or old .xvfb.bak files. Commit the manifest last.
    for name in names:
        os.link(ROOT / name, ROOT / (name + '.xfce.bak'), follow_symlinks=False)
    replace_private(ROOT / 'worker.py', WORKER, user.pw_gid)
    meta.update(desktop='plasma-x11', audio_backend='pipewire', digest=runtime_digest(config, hw, WORKER),
                token=secrets.token_hex(32))
    replace_private(ROOT / 'manifest.json', json.dumps(meta), user.pw_gid)


def migrate_pipewire(config, hw, user, meta):
    # Caller holds startup.lock. Only recognize our exact previous Plasma/audio
    # generation; never rewrite provider/user desktop services or unknown edits.
    validate_privileged_paths()
    if (meta.get('backend') != 'nvidia-xorg-nvfbc' or meta.get('desktop') != 'plasma-x11' or
            meta.get('digest') != runtime_digest(config, hw, PULSE_WORKER) or
            meta.get('gpu_bus_id') != hw['gpu_bus_id'] or
            read_private(ROOT / 'supervisord.conf') != supervisor_config(ROOT) or
            read_private(ROOT / 'xorg-worker.py') != XORG_WORKER or
            read_private(ROOT / 'xorg.conf') != xorg_config(hw) or
            read_private(ROOT / 'monitor.edid', binary=True) != base64.b64decode(hw['edid']) or
            any(not (ROOT / 'modules' / name).is_symlink() or
                os.readlink(ROOT / 'modules' / name) != target
                for name, target in hw['modules'].items())):
        raise Failure('audio_migration_conflict')
    previous = {
        'worker.py': PULSE_WORKER,
        'sunshine.conf': config + fixed_config(legacy_audio=True),
        'manifest.json': read_private(ROOT / 'manifest.json'),
    }
    new = {'worker.py': WORKER, 'sunshine.conf': config + fixed_config()}
    for name, old in previous.items():
        current = read_private(ROOT / name)
        if current not in (old, new.get(name, old)):
            raise Failure('audio_migration_conflict')
        backup = ROOT / (name + '.pulse.bak')
        if backup.exists() or backup.is_symlink():
            if read_private(backup) != old:
                raise Failure('audio_migration_conflict')
        elif current != old:
            raise Failure('audio_migration_conflict')
    ensure_pipewire_files(user)
    # Preserve byte-exact originals before interrupting any managed processes.
    for name, content in previous.items():
        backup = ROOT / (name + '.pulse.bak')
        if not backup.exists():
            write_private(backup, content, user.pw_gid)
    options = dict(env=dict(session_env(user, meta), HOME=str(ROOT), USER='root',
                           LOGNAME='root', PYTHONNOUSERSITE='1'), cwd=ROOT)
    ctl = ['supervisorctl', '-c', str(ROOT / 'supervisord.conf')]
    sock = ROOT / 'control/supervisor.sock'
    if sock.exists() or sock.is_symlink():
        status = subprocess.run(ctl + ['status', 'desktop'], stdin=subprocess.DEVNULL,
                                stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                timeout=5, **options).stdout.decode()
        if not re.match(r'^desktop\s+(?:RUNNING|STARTING|STOPPING|BACKOFF|STOPPED|EXITED|FATAL)\b', status):
            raise Failure('supervisor_unreachable')
        if not re.match(r'^desktop\s+(?:STOPPED|EXITED|FATAL)\b', status):
            command(ctl + ['stop', 'desktop'], **options)
    for name, content in new.items():
        replace_private(ROOT / name, content, user.pw_gid)
    meta.update(audio_backend='pipewire', digest=runtime_digest(config, hw, WORKER),
                token=secrets.token_hex(32))
    replace_private(ROOT / 'manifest.json', json.dumps(meta), user.pw_gid)


def provision(config, hw, replacement=False, plasma_migration=False):
    digest = runtime_digest(config, hw, WORKER)
    manifest = ROOT / 'manifest.json'
    if manifest.exists():
        meta = json.loads(read_private(manifest))
        user = pwd.getpwnam(USER)
        if (meta.get('user', 'noland-stream') != USER or user.pw_uid == 0 or
                user.pw_uid != meta['uid'] or user.pw_gid != meta['gid'] or
                user.pw_dir != str(ROOT / 'session')):
            raise Failure('account_changed')
        installed = read_private(ROOT / 'sunshine.conf')
        if installed.endswith(fixed_config()):
            base, overrides = split_sunshine_settings(installed[:-len(fixed_config())])
        else:
            base, overrides = None, {}
        expected = render_sunshine_settings(config, overrides) if base == config else config
        if (meta.get('backend') == 'nvidia-xorg-nvfbc' and
                meta.get('desktop') == 'plasma-x11' and meta.get('audio_backend') != 'pipewire'):
            migrate_pipewire(config, hw, user, meta)
        if meta.get('backend') != 'nvidia-xorg-nvfbc':
            if not replacement or plasma_migration:
                raise Failure('replacement_required')
            # Validate prerequisites before stopping the old managed session.
            display = free_display()
            migrate_runtime(config, user, meta)
            install_xorg(hw, user.pw_gid)
            meta.update(display=display, gpu_bus_id=hw['gpu_bus_id'],
                        backend='nvidia-xorg-nvfbc', desktop='plasma-x11', audio_backend='pipewire',
                        digest=digest, token=secrets.token_hex(32))
            set_authority(display, user.pw_gid, replace=True)
            for name, content in (('worker.py', WORKER), ('sunshine.conf', config + fixed_config()),
                                  ('supervisord.conf', supervisor_config(ROOT))):
                replace_private(ROOT / name, content, user.pw_gid)
            replace_private(manifest, json.dumps(meta), user.pw_gid)
        elif (read_private(ROOT / 'sunshine.conf') not in
              (expected + fixed_config(), config + fixed_config(blank_audio=True)) or
              read_private(ROOT / 'supervisord.conf') != supervisor_config(ROOT) or
              read_private(ROOT / 'xorg-worker.py') != XORG_WORKER or
              not configured_xorg_output(hw) or
              read_private(ROOT / 'monitor.edid', binary=True) != base64.b64decode(hw['edid']) or
              any(not (ROOT / 'modules' / name).is_symlink() or
                  os.readlink(ROOT / 'modules' / name) != target
                  for name, target in hw['modules'].items())):
            raise Failure('configuration_changed')
        elif meta['digest'] != digest or read_private(ROOT / 'worker.py') != WORKER:
            if not plasma_migration:
                raise Failure('plasma_migration_required')
            migrate_plasma(config, hw, user, meta)
        elif meta.get('desktop') != 'plasma-x11':
            raise Failure('configuration_changed')
        ensure_pipewire_files(user)
        # Sunshine's parser retains whitespace on empty assignments. Omit the
        # directives altogether so its built-in automatic sink selection runs.
        if read_private(ROOT / 'sunshine.conf') == config + fixed_config(blank_audio=True):
            replace_private(ROOT / 'sunshine.conf', config + fixed_config(), user.pw_gid)
        return user, meta
    if plasma_migration:
        raise Failure('managed_runtime_required')
    if any(path.name != 'startup.lock' for path in ROOT.iterdir()):
        raise Failure('incomplete_runtime')
    try:
        pwd.getpwnam(USER)
    except KeyError:
        pass
    else:
        raise Failure('account_exists')
    command(['useradd', '--system', '--user-group', '--no-create-home', '--home-dir',
             str(ROOT / 'session'), '--shell', '/usr/sbin/nologin', USER])
    user = pwd.getpwnam(USER)
    if user.pw_uid == 0:
        raise Failure('invalid_account')
    os.chown(ROOT, 0, user.pw_gid)
    ROOT.chmod(0o750)
    state = ROOT / 'session'
    state.mkdir(mode=0o700)
    os.chown(state, user.pw_uid, user.pw_gid)
    state.chmod(0o700)
    for name in ('run', 'run/pulse', 'config', 'data', 'cache', 'credentials'):
        path = state / name
        path.mkdir(mode=0o700)
        os.chown(path, user.pw_uid, user.pw_gid)
        path.chmod(0o700)
    display = free_display()
    set_authority(display, user.pw_gid)
    install_xorg(hw, user.pw_gid)
    meta = {'user': USER, 'uid': user.pw_uid, 'gid': user.pw_gid, 'display': display,
            'token': secrets.token_hex(32), 'digest': digest,
            'backend': 'nvidia-xorg-nvfbc', 'desktop': 'plasma-x11',
            'audio_backend': 'pipewire', 'gpu_bus_id': hw['gpu_bus_id']}
    files = {'worker.py': WORKER, 'sunshine.conf': config + fixed_config(),
             'apps.json': json.dumps({'env': {}, 'apps': [{'name': 'Desktop', 'image-path': ''}]}),
              'supervisord.conf': supervisor_config(ROOT)}
    for name, content in files.items():
        write_private(ROOT / name, content, user.pw_gid)
    ensure_pipewire_files(user)
    # Commit last; partial installation is never mistaken for a reusable session.
    write_private(manifest, json.dumps(meta), user.pw_gid)
    return user, meta


def free_display():
    for n in range(190, 290):
        if not any(p.exists() or p.is_symlink() for p in
                   (Path(f'/tmp/.X{n}-lock'), Path(f'/tmp/.X11-unix/X{n}'))):
            return f':{n}'
    raise Failure('no_free_display')


def set_authority(display, gid, replace=False):
    authority = ROOT / 'Xauthority'
    if replace:
        read_private(authority, binary=True)
        os.link(authority, ROOT / 'Xauthority.xvfb.bak', follow_symlinks=False)
        replace_private(authority, '', gid)
    else:
        write_private(authority, '', gid)
    command(['xauth', '-f', str(authority), 'add', display, 'MIT-MAGIC-COOKIE-1', secrets.token_hex(16)])
    os.chown(authority, 0, gid)
    authority.chmod(0o640)


def session_env(user, meta):
    state = ROOT / 'session'
    return {'PATH': '/usr/local/bin:/usr/bin:/bin', 'HOME': str(state),
            'USER': user.pw_name, 'LOGNAME': user.pw_name, 'LANG': 'C.UTF-8',
            'LD_LIBRARY_PATH': '/opt/nvidia-drivers/lib64',
            'DISPLAY': meta['display'], 'XAUTHORITY': str(ROOT / 'Xauthority'),
            'XDG_RUNTIME_DIR': str(state / 'run'), 'XDG_CONFIG_HOME': str(state / 'config'),
            'XDG_DATA_HOME': str(state / 'data'), 'XDG_CACHE_HOME': str(state / 'cache'),
            'PULSE_SERVER': 'unix:' + str(state / 'run/pulse/native'),
            'DBUS_SYSTEM_BUS_ADDRESS': 'unix:path=' + str(state / 'no-system-bus')}


def ensure_runtime_session_descriptor(user, meta):
    """Non-secret companion descriptor; does not restart the managed desktop."""
    path = ROOT / 'runtime-session.json'
    state = ROOT / 'session'
    value = {
        'version': 1, 'engine': 'proot', 'user': user.pw_name,
        'uid': user.pw_uid, 'gid': user.pw_gid, 'home': str(state),
        'xdgConfigHome': str(state / 'config'), 'xdgDataHome': str(state / 'data'),
        'xdgStateHome': str(state / '.local/state'), 'display': meta['display'],
        'xSocket': '/tmp/.X11-unix/X' + meta['display'][1:],
        'authoritySource': str(ROOT / 'Xauthority'),
        'pulseSocket': str(state / 'run/pulse/native'),
    }
    if path.exists() or path.is_symlink():
        previous = json.loads(read_private(path))
        generation = previous.pop('generation', None)
        if previous != value or not isinstance(generation, str) or not re.fullmatch(r'[a-f0-9]{32}', generation):
            raise Failure('runtime_session_conflict')
        return
    value['generation'] = secrets.token_hex(16)
    write_private(path, json.dumps(value, sort_keys=True), user.pw_gid)


# Embedded, not imported from a sibling: the existing include_str!/stdin delivery
# carries this helper too. No privileged service/hashed worker is wrapped.
MANAGED_APP_RUNTIME = r'''"""Managed apps only. PRoot compatibility is NOT a security sandbox."""
import contextlib
import fcntl
import hashlib
import itertools
import json
import os
from pathlib import Path
import pwd
import re
import signal
import socket
import stat
import subprocess
import sys
import time

ROOT = Path('/opt/noland/runtime')
HOME = ROOT / 'session'
SELF = str(ROOT / 'managed-app-runtime.py')
PROOT = '/opt/noland/tools/proot-next/proot'
BWRAP = str(ROOT / 'app-compat/bwrap')
ARCH = os.uname().machine
PROOT_ARTIFACTS = {
    'x86_64': (7387560, 'e3885742b77e3ebe6cf7fa8919d925fc3d33433b3b7d495a4ba4f0ec7ab6e93f', b'\x3e\x00'),
    'aarch64': (7551168, 'dc87e02bbd233bb1739b5698bda0afe02f5f467df368486ae2af2c72a8d8823f', b'\xb7\x00'),
}
PREFIX = '/usr/bin/python3 -I -B ' + SELF
MARKER = 'X-Noland-PRoot=1'
FILE_LAUNCHER = 'noland-proot-open-file.desktop'
FILE_MIME_TYPE = 'application/x-noland-linux-app'


@contextlib.contextmanager
def directory(path, create=False):
    path = Path(path)
    if not path.is_absolute() or '..' in path.parts:
        raise ValueError('unsafe_path')
    fd = os.open('/', os.O_RDONLY | os.O_DIRECTORY)
    walked = Path('/')
    try:
        for part in path.parts[1:]:
            walked = walked / part
            try:
                child = os.open(part, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=fd)
            except FileNotFoundError:
                if not create:
                    raise
                os.mkdir(part, 0o700, dir_fd=fd)
                child = os.open(part, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=fd)
            os.close(fd)
            fd = child
            info = os.fstat(fd)
            owner = os.getuid() if walked == HOME or HOME in walked.parents else 0
            if info.st_uid != owner or info.st_mode & 0o022:
                raise ValueError('unsafe_path')
        yield fd
    finally:
        os.close(fd)


def read(fd, name, owner, limit=262144):
    source = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=fd)
    with os.fdopen(source, 'rb') as stream:
        info = os.fstat(stream.fileno())
        if (not stat.S_ISREG(info.st_mode) or info.st_uid != owner or
                info.st_mode & 0o7022 or info.st_nlink != 1 or info.st_size > limit):
            raise ValueError('unsafe_path')
        data = stream.read(limit + 1)
        if len(data) > limit:
            raise ValueError('size_limit')
        return data


def publish(fd, name, data, previous=None):
    # Create-only except for byte-exact HEAD native overrides supplied by the
    # migration recognizer. Never truncate an existing inode or follow symlinks.
    temporary = '.noland-' + os.urandom(16).hex()
    out = os.open(temporary, os.O_WRONLY | os.O_CREAT | os.O_EXCL | os.O_NOFOLLOW,
                  0o700, dir_fd=fd)
    try:
        with os.fdopen(out, 'wb') as stream:
            stream.write(data)
            stream.flush()
            os.fsync(stream.fileno())
        try:
            os.link(temporary, name, src_dir_fd=fd, dst_dir_fd=fd, follow_symlinks=False)
            return True
        except FileExistsError:
            current = read(fd, name, os.getuid())
            if current == data:
                return False
            if previous is None or current != previous:
                raise ValueError('launcher_conflict')
            source = os.open(name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=fd)
            with os.fdopen(source, 'rb') as stream:
                before = os.fstat(stream.fileno())
                if (not stat.S_ISREG(before.st_mode) or before.st_uid != os.getuid() or
                        before.st_mode & 0o7022 or before.st_nlink != 1 or
                        before.st_size != len(previous) or stream.read(len(previous) + 1) != previous):
                    raise ValueError('launcher_conflict')
                backup = '.noland-native-' + hashlib.sha256(name.encode() + b'\0' + previous).hexdigest() + '.bak'
                publish(fd, backup, previous)
                after = os.stat(name, dir_fd=fd, follow_symlinks=False)
                fields = ('st_dev', 'st_ino', 'st_mode', 'st_uid', 'st_gid',
                          'st_nlink', 'st_size', 'st_mtime_ns', 'st_ctime_ns')
                if any(getattr(before, field) != getattr(after, field) for field in fields):
                    raise ValueError('launcher_conflict')
                # Like HEAD's Konsole repair: atomic replacement, not CAS against
                # malicious same-UID edits after this final inode/metadata check.
                os.replace(temporary, name, src_dir_fd=fd, dst_dir_fd=fd)
                temporary = None
                os.fsync(fd)
                return True
    finally:
        if temporary is not None:
            os.unlink(temporary, dir_fd=fd)


def previous_native_override(name, original):
    # Exact byte transforms from HEAD's DESKTOP_LAUNCHER_REPAIR. A changed system
    # source or a user-edited override is not recognized by similarity/markers.
    unwrapped = re.sub(rb'^(Exec[ \t]*=[ \t]*)vglrun[ \t]+(?=[A-Za-z0-9_/.])',
                       rb'\1', original, flags=re.M)
    patched = unwrapped
    if name == 'org.kde.konsole.desktop':
        patched = re.sub(rb'^(Exec[ \t]*=[ \t]*)konsole(?=[ \t\r\n]|$)',
                         rb'\1/usr/bin/env SHELL=/bin/bash konsole',
                         unwrapped, flags=re.M)
    return patched if patched != original else None


def environment():
    # This helper runs in a separate interpreter. Use the root-owned account
    # record, never the caller's USER environment variable.
    with directory(ROOT) as fd:
        meta = json.loads(read(fd, 'manifest.json', 0))
        read(fd, 'Xauthority', 0)
    username = meta.get('user', 'noland-stream')
    if not isinstance(username, str) or not re.fullmatch(r'[a-z_][a-z0-9_-]{2,31}', username):
        raise ValueError('account_changed')
    user = pwd.getpwnam(username)
    if (user.pw_uid <= 0 or user.pw_gid <= 0 or os.getuid() != user.pw_uid or
            os.geteuid() != user.pw_uid or os.getgid() != user.pw_gid or
            os.getegid() != user.pw_gid or any(g != user.pw_gid for g in os.getgroups()) or
            user.pw_dir != str(HOME) or user.pw_shell not in ('/usr/sbin/nologin', '/sbin/nologin')):
        raise ValueError('account_changed')
    if (type(meta.get('uid')) is not int or type(meta.get('gid')) is not int or
            meta['uid'] != user.pw_uid or meta['gid'] != user.pw_gid or
            meta.get('backend') != 'nvidia-xorg-nvfbc' or meta.get('desktop') != 'plasma-x11' or
            not re.fullmatch(r':(?:19[0-9]|2[0-8][0-9])', str(meta.get('display'))) or
            any(not re.fullmatch(r'[0-9a-f]{64}', str(meta.get(k))) for k in ('token', 'digest'))):
        raise ValueError('managed_runtime_required')
    for name in ('', 'config', 'data', 'cache', 'run', 'run/pulse'):
        with directory(HOME / name) as fd:
            info = os.fstat(fd)
            if info.st_uid != user.pw_uid or info.st_gid != user.pw_gid or info.st_mode & 0o077:
                raise ValueError('unsafe_path')
    with directory(Path(PROOT).parent) as fd:
        owner = os.stat('manifest.json', dir_fd=fd, follow_symlinks=False)
        instance_id = meta.get('instance_id')
        if (not isinstance(instance_id, str) or not re.fullmatch(r'[1-9][0-9]{0,19}', instance_id) or
                int(instance_id) > 18446744073709551615 or
                not stat.S_ISREG(owner.st_mode) or owner.st_uid != 0 or owner.st_gid != 0 or
                stat.S_IMODE(owner.st_mode) != 0o600 or owner.st_nlink != 1 or
                meta.get('proot_identity') != {key: getattr(owner, key) for key in
                    ('st_dev', 'st_ino', 'st_size', 'st_mtime_ns', 'st_ctime_ns')}):
            raise ValueError('proot_identity_changed')
        size, pin, _ = PROOT_ARTIFACTS[ARCH]
        data = read(fd, 'proot', 0, size)
        info = os.stat('proot', dir_fd=fd, follow_symlinks=False)
        if (len(data) != size or hashlib.sha256(data).hexdigest() != pin or
                stat.S_IMODE(info.st_mode) != 0o555 or info.st_gid != 0):
            raise ValueError('proot_unverified')
    with directory(ROOT / 'app-compat') as fd:
        info = os.stat('bwrap', dir_fd=fd, follow_symlinks=False)
        if not stat.S_ISLNK(info.st_mode) or info.st_uid != 0 or os.readlink('bwrap', dir_fd=fd) != PROOT:
            raise ValueError('proot_unverified')
    env = {'PATH': '/usr/local/bin:/usr/bin:/bin:/usr/games:' + str(HOME / '.local/bin'),
           'HOME': str(HOME), 'USER': user.pw_name, 'LOGNAME': user.pw_name,
           'LANG': 'C.UTF-8', 'LC_ALL': 'C.UTF-8', 'SHELL': '/bin/bash',
           'DISPLAY': meta['display'], 'XAUTHORITY': str(ROOT / 'Xauthority'),
           'XDG_CONFIG_HOME': str(HOME / 'config'), 'XDG_DATA_HOME': str(HOME / 'data'),
           'XDG_CACHE_HOME': str(HOME / 'cache'), 'XDG_RUNTIME_DIR': str(HOME / 'run'),
           'XDG_DATA_DIRS': '/usr/local/share:/usr/share',
           'XDG_SESSION_TYPE': 'x11', 'XDG_CURRENT_DESKTOP': 'KDE',
           'QT_QPA_PLATFORM': 'xcb', 'LD_LIBRARY_PATH': '/opt/nvidia-drivers/lib64',
           'PULSE_SERVER': 'unix:' + str(HOME / 'run/pulse/native'),
           'DBUS_SYSTEM_BUS_ADDRESS': 'unix:path=' + str(HOME / 'no-system-bus'),
           'PROOT_NEST': '1', 'BWRAP': BWRAP, 'FLATPAK_BWRAP': BWRAP}
    # Accept only the invoking session's Unix bus, after checking the server uid.
    # Never copy a provider environment or discover a bus via another process.
    bus = os.environ.get('DBUS_SESSION_BUS_ADDRESS', '')
    match = re.fullmatch(r'unix:(path|abstract)=([/A-Za-z0-9_.-]+)(?:,guid=[0-9a-f]{32})?', bus)
    if match:
        address = ('\0' if match[1] == 'abstract' else '') + match[2]
        try:
            import struct
            with socket.socket(socket.AF_UNIX) as sock:
                sock.settimeout(1)
                sock.connect(address)
                _, uid, _ = struct.unpack('3i', sock.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12))
            if uid == user.pw_uid:
                env['DBUS_SESSION_BUS_ADDRESS'] = bus
        except OSError:
            pass
    return env


def bounded(args, env, seconds):
    proc = subprocess.Popen(args, env=env, stdin=subprocess.DEVNULL,
                            stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
                            start_new_session=True)
    try:
        return proc.wait(timeout=seconds) == 0
    except subprocess.TimeoutExpired:
        return False
    finally:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        proc.wait(timeout=2)


def excluded(args):
    # Only executable slots are policy inputs, never document names/URLs. The
    # sole supported wrapper (bare vglrun) is removed by overlay before this
    # check; other recognized wrappers/interpreters are themselves excluded.
    if not args:
        return True
    executable = args[0]
    name = Path(executable).name.lower()
    return (name.startswith(('noland', 'proot', 'start-relay', 'startup-sunshine')) or
            name in ('bwrap', 'sunshine', 'vglrun', 'env', 'sh', 'bash', 'dash',
                     'zsh', 'fish', 'sudo', 'su', 'pkexec', 'flatpak', 'konsole',
                     'dbus-run-session', 'supervisord', 'supervisorctl',
                     'pulseaudio', 'startplasma-x11', 'plasmashell', 'kwin_x11') or
            name.startswith(('python', 'perl', 'ruby', 'node')) or 'agent' in name or
            (executable.startswith('/opt/noland/') and
             not executable.startswith(str(HOME) + '/')))


def exec_tokens(value):
    # Conservative Desktop Entry Exec grammar, NOT shlex/shell syntax. Preserve
    # accepted text verbatim so the desktop expands field codes exactly once.
    # General string escapes/quoted escapes are intentionally unsupported.
    if not value.isascii() or '\\' in value or any(ord(c) < 32 for c in value):
        raise ValueError('unsupported_exec')
    tokens = re.findall(r'"[^"\n]*"|[^ ]+', value)
    if ' '.join(tokens) != value:
        raise ValueError('unsupported_exec')
    result = []
    file_codes = 0
    for token in tokens:
        quoted = token.startswith('"') and token.endswith('"')
        plain = token[1:-1] if quoted else token
        if quoted:
            if any(c in plain for c in '"`$\\%'):
                raise ValueError('unsupported_exec')
        elif any(c in plain for c in '\t\n"\'\\><~|&;$*?#()`'):
            raise ValueError('unsupported_exec')
        if '%' in plain:
            if plain not in ('%f', '%F', '%u', '%U', '%i', '%c', '%k', '%%'):
                raise ValueError('unsupported_field_code')
            file_codes += plain in ('%f', '%F', '%u', '%U')
        result.append(plain)
    if (not result or not result[0] or result[0].startswith('-') or
            '=' in result[0] or '%' in result[0] or file_codes > 1):
        raise ValueError('unsupported_exec')
    return result


def overlay(data):
    text = data.decode('utf-8')
    if MARKER in text:
        raise ValueError('already_managed')
    lines = text.splitlines()
    section = None
    seen = set()
    entries = {}
    for index, line in enumerate(lines):
        if line.startswith('[') and line.endswith(']'):
            section = line[1:-1]
            if section in entries:
                raise ValueError('unsupported_entry')
            entries[section] = {}
        elif line and not line.startswith('#'):
            if section is None or '=' not in line:
                raise ValueError('unsupported_entry')
            key, value = line.split('=', 1)
            if (section, key) in seen:
                raise ValueError('unsupported_entry')
            seen.add((section, key))
            entries[section][key] = (index, value)
    main = entries.get('Desktop Entry', {})
    if main.get('Type', (0, ''))[1] != 'Application' or 'Exec' not in main:
        raise ValueError('unsupported_entry')
    if (main.get('DBusActivatable', (0, 'false'))[1] != 'false' or
            main.get('Terminal', (0, 'false'))[1] != 'false' or
            main.get('Hidden', (0, 'false'))[1] != 'false' or
            main.get('X-KDE-SubstituteUID', (0, 'false'))[1] != 'false' or
            main.get('X-KDE-DBUS-StartupType', (0, 'none'))[1] != 'none'):
        raise ValueError('unsupported_activation')
    for group, keys in entries.items():
        if 'Exec' not in keys:
            continue
        if group != 'Desktop Entry' and not group.startswith('Desktop Action '):
            raise ValueError('unsupported_entry')
        index, value = keys['Exec']
        args = exec_tokens(value)
        if args[0] in ('vglrun', '/usr/bin/vglrun', '/usr/local/bin/vglrun'):
            if len(args) < 2 or args[1].startswith('-'):
                raise ValueError('unsupported_wrapper')
            value = value.split(' ', 1)[1]
            args = exec_tokens(value)
        if excluded(args):
            raise ValueError('excluded_utility')
        lines[index] = 'Exec=' + PREFIX + ' exec -- ' + value
    # Visible distinction even for same-ID system overrides; this is not the
    # original app's namespace sandbox. Localized names receive the notice too.
    for key, (index, value) in main.items():
        if key == 'Name' or key.startswith('Name['):
            lines[index] = key + '=' + value + ' (PRoot compatibility)'
    lines.insert(lines.index('[Desktop Entry]') + 1, MARKER)
    return ('\n'.join(lines) + '\n').encode('utf-8')


def refresh(lock_timeout=0):
    counts = {'created': 0, 'current': 0, 'unsupported': 0, 'conflict': 0}
    destination = HOME / 'data/applications'
    with directory(destination, create=True) as output:
        lock = os.open('.noland-refresh.lock', os.O_RDWR | os.O_CREAT | os.O_NOFOLLOW | os.O_NONBLOCK,
                       0o600, dir_fd=output)
        try:
            info = os.fstat(lock)
            if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or info.st_nlink != 1:
                raise ValueError('unsafe_path')
            deadline = time.monotonic() + lock_timeout
            while True:
                try:
                    fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
                    break
                except BlockingIOError:
                    remaining = deadline - time.monotonic()
                    if remaining <= 0:
                        return None
                    time.sleep(min(0.1, remaining))
            # Lock waiting must not consume the scan's time budget.
            signal.alarm(10)
            # Migrate recognized native overrides at their existing IDs before
            # scanning personal entries, preserving favorites/default desktop IDs.
            for source, personal in ((Path('/usr/local/share/applications'), False),
                                     (Path('/usr/share/applications'), False),
                                     (HOME / 'data/applications', True),
                                     (HOME / '.local/share/applications', True)):
                try:
                    with directory(source) as input_fd:
                        with os.scandir(input_fd) as scan:
                            names = [e.name for e in itertools.islice(scan, 4097)]
                        if len(names) > 4096:
                            raise ValueError('launcher_limit')
                        for name in sorted(names):
                            if not re.fullmatch(r'[A-Za-z0-9_.-]+\.desktop', name) or name.startswith('noland-proot-'):
                                continue
                            try:
                                data = read(input_fd, name, os.getuid() if personal else 0)
                                if MARKER.encode() in data:
                                    continue
                                patched = overlay(data)
                                target = ('noland-proot-' + hashlib.sha256((str(source) + '/' + name).encode()).hexdigest()[:24] + '.desktop'
                                          if personal else name)
                                previous = (previous_native_override(name, data)
                                            if source == Path('/usr/share/applications') else None)
                                created = publish(output, target, patched, previous=previous)
                                counts['created' if created else 'current'] += 1
                            except (OSError, ValueError) as exc:
                                counts['conflict' if str(exc) == 'launcher_conflict' else 'unsupported'] += 1
                except FileNotFoundError:
                    continue
                except (OSError, ValueError):
                    # Optional system sources are not trusted when directory
                    # validation fails. Skip them; never relax permissions.
                    if personal:
                        raise
                    counts['unsupported'] += 1
            # Preserve a usable terminal for the nologin account without wrapping
            # the terminal, its shell or any storage/service commands in PRoot.
            if os.access('/usr/bin/konsole', os.X_OK):
                publish(output, 'noland-terminal.desktop', (
                    '[Desktop Entry]\nType=Application\nName=Terminal (managed)\n'
                    'Exec=/usr/bin/env SHELL=/bin/bash /usr/bin/konsole\n'
                    'Icon=utilities-terminal\nTerminal=false\nCategories=System;TerminalEmulator;\n'
                    + MARKER + '\n').encode())
            # This is a direct utility invocation, never a PRoot app launcher.
            with directory(HOME / 'config/autostart', create=True) as auto:
                publish(auto, 'noland-app-overlays.desktop', (
                    '[Desktop Entry]\nType=Application\nName=Noland managed app overlays\n'
                    'Exec=' + PREFIX + ' watch\nNoDisplay=true\n' + MARKER + '\n').encode())
        finally:
            os.close(lock)
    return counts


def configure_file_launch(env):
    # Use a MIME type that does not inherit x-executable. KDE otherwise handles
    # binaries directly before consulting the configured default application.
    definition = (
        '<?xml version="1.0" encoding="UTF-8"?>\n'
        '<mime-info xmlns="http://www.freedesktop.org/standards/shared-mime-info">\n'
        f' <mime-type type="{FILE_MIME_TYPE}">\n'
        '  <comment>Linux application</comment>\n'
        '  <glob weight="90" pattern="*.AppImage"/>\n'
        '  <magic priority="95">\n'
        '   <match type="string" value="\\x7fELF\\x02\\x01\\x01" offset="0">\n'
        '    <match type="little16" value="2" offset="16"/>\n'
        '    <match type="little16" value="3" offset="16"/>\n'
        '   </match>\n'
        '  </magic>\n'
        ' </mime-type>\n'
        '</mime-info>\n'
    )
    with directory(HOME / 'data/mime/packages', create=True) as fd:
        publish(fd, 'noland-linux-app.xml', definition.encode())
    with directory(HOME / 'data/applications', create=True) as fd:
        publish(fd, FILE_LAUNCHER, (
            '[Desktop Entry]\nType=Application\nName=Open Linux Application\n'
            f'Exec={PREFIX} open-file %f\nMimeType={FILE_MIME_TYPE};\n'
            'Icon=application-x-executable\nTerminal=false\nNoDisplay=true\n' + MARKER + '\n'
        ).encode())
    if not bounded(['/usr/bin/update-mime-database', str(HOME / 'data/mime')], env, 8):
        raise ValueError('mime_cache_failed')
    if not bounded(['/usr/bin/xdg-mime', 'default', FILE_LAUNCHER, FILE_MIME_TYPE], env, 8):
        raise ValueError('mime_default_failed')


def file_launch_dialog(env, title, detail, ask=False):
    os.environ.clear()
    os.environ.update(env)
    import gi
    gi.require_version('Gtk', '3.0')
    from gi.repository import Gtk
    dialog = Gtk.MessageDialog(
        modal=True, text=title,
        message_type=Gtk.MessageType.QUESTION if ask else Gtk.MessageType.ERROR,
        buttons=Gtk.ButtonsType.OK_CANCEL if ask else Gtk.ButtonsType.CLOSE,
    )
    dialog.format_secondary_text(detail)
    response = dialog.run()
    dialog.destroy()
    return response == Gtk.ResponseType.OK


def open_linux_file(filename, env):
    path = Path(filename)
    if not path.is_absolute() or '..' in path.parts or HOME not in path.parents:
        raise ValueError('Choose a local Linux application in your cloud PC home folder.')
    with directory(path.parent) as parent:
        fd = os.open(path.name, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=parent)
        with os.fdopen(fd, 'rb') as stream:
            info = os.fstat(stream.fileno())
            header = stream.read(64) if stat.S_ISREG(info.st_mode) else b''
            if (info.st_uid != os.getuid() or info.st_mode & 0o7022 or info.st_nlink != 1
                    or len(header) != 64 or header[:7] != b'\x7fELF\x02\x01\x01'
                    or header[16:18] not in (b'\x02\x00', b'\x03\x00')
                    or header[18:20] != PROOT_ARTIFACTS[ARCH][2]
                    or not any(header[24:32])):
                raise ValueError('Choose a trusted Linux executable built for this cloud PC.')
            appimage = header[8:11] == b'AI\x02'
            if path.suffix.lower() == '.appimage' and not appimage:
                raise ValueError('This file is not a supported type-2 AppImage.')
            needs_permission = not info.st_mode & stat.S_IXUSR
            if needs_permission:
                if not file_launch_dialog(env, 'Run this Linux application?',
                                          f'{path.name}\n\nOnly run software you trust.', ask=True):
                    return 0
            current = os.stat(path.name, dir_fd=parent, follow_symlinks=False)
            if any(getattr(info, key) != getattr(current, key)
                   for key in ('st_dev', 'st_ino', 'st_size', 'st_mtime_ns', 'st_ctime_ns')):
                raise ValueError('The application changed before launch. Open it again.')
            if needs_permission:
                os.fchmod(stream.fileno(), stat.S_IMODE(info.st_mode) | stat.S_IXUSR)
    if appimage:
        env['APPIMAGE_EXTRACT_AND_RUN'] = '1'
    os.execve(PROOT, [PROOT, '-r', '/', '-w', str(path.parent), str(path)], env)


def interrupted(signum, frame):
    raise RuntimeError('interrupted')


def main():
    for signum in (signal.SIGTERM, signal.SIGINT, signal.SIGHUP):
        signal.signal(signum, interrupted)
    os.umask(0o077)
    env = environment()
    action, *args = sys.argv[1:]
    if action == 'open-file' and len(args) == 1:
        try:
            return open_linux_file(args[0], env)
        except (OSError, ValueError) as exc:
            file_launch_dialog(env, 'Could not open the application',
                               str(exc) if isinstance(exc, ValueError) else 'Check that the local file is readable and try again.')
            return 1
    if action == 'configure' and not args:
        configure_file_launch(env)
        action = 'refresh'
    if action == 'probe' and not args:
        return 0 if bounded([PROOT, '-r', '/', '-w', str(HOME), '/usr/bin/true'], env, 8) else 1
    if action == 'bottles-probe' and not args:
        command = [PROOT, '-r', '/', '-w', str(HOME), '/usr/bin/flatpak', 'run', '--user',
                   '--command=true', 'com.usebottles.bottles//stable']
        if 'DBUS_SESSION_BUS_ADDRESS' not in env:
            command = ['/usr/bin/dbus-run-session', '--'] + command
        return 0 if bounded(command, env, 35) else 1
    if action in ('refresh', 'watch') and not args:
        previous = None
        while True:
            # Each scan has its own bound; this is not a recursive filesystem watcher.
            signal.signal(signal.SIGALRM, interrupted)
            lock_timeout = 3 if action == 'refresh' else 0
            signal.alarm(10 + lock_timeout)
            try:
                counts = refresh(lock_timeout=lock_timeout)
            finally:
                signal.alarm(0)
            if counts is None:
                if action == 'refresh':
                    print('NOLAND_APP_OVERLAYS_V1 busy', file=sys.stderr, flush=True)
                    return 1
                time.sleep(30)
                continue
            if counts != previous:
                print('NOLAND_APP_OVERLAYS_V1 ' + json.dumps(counts, sort_keys=True), flush=True)
                previous = counts
            if action == 'refresh':
                return 0
            if counts['created'] and os.access('/usr/bin/kbuildsycoca5', os.X_OK):
                utility_env = {k: v for k, v in env.items() if k not in ('BWRAP', 'FLATPAK_BWRAP', 'PROOT_NEST')}
                bounded(['/usr/bin/kbuildsycoca5', '--noincremental'], utility_env, 8)
            time.sleep(30)
    if action == 'bottles-install' and not args:
        # Fixed operation only: no arbitrary package, remote, architecture,
        # --system, filesystem or sandbox options supplied by the caller.
        command = ['/usr/bin/flatpak', 'install', '--user', '--noninteractive',
                   '--assumeyes', 'flathub', 'app/com.usebottles.bottles/x86_64/stable']
    elif action == 'steam':
        with directory('/usr/games') as fd:
            read(fd, 'steam', 0)
        command = ['/usr/games/steam'] + args
    elif action == 'bottles':
        command = ['/usr/bin/flatpak', 'run', '--user', 'com.usebottles.bottles//stable'] + args
    elif action == 'exec' and len(args) > 1 and args[0] == '--' and not excluded(args[1:]):
        command = args[1:]
    else:
        raise ValueError('unsupported_command')
    # Never allow a command name to be reinterpreted as a PRoot option.
    if not command[0] or command[0].startswith('-'):
        raise ValueError('unsupported_command')
    # No inherited DISPLAY, VGL_*, LD_PRELOAD, proxy, Python or sandbox overrides.
    # PRoot sees the container filesystem as this uid; it does NOT isolate it.
    cwd = str(HOME) if action == 'bottles-install' else os.getcwd()
    os.execve(PROOT, [PROOT, '-r', '/', '-w', cwd] + command, env)


if __name__ == '__main__':
    try:
        sys.exit(main())
    except Exception:
        print('NOLAND_APP_RUNTIME_V1 failed', file=sys.stderr)
        sys.exit(1)
'''

# Only byte-exact known generations may be upgraded; unknown edits fail closed.
PREVIOUS_MANAGED_APP_RUNTIME_SHA256 = {
    '5183cbfae83b490b8de7b4bf38614b71bf59247cb84d6efb9b7f6e1b244a47eb',  # undefined USER
    '9105e9105e016d9179b2b5a7c7aa038328617a40c742314adbc6cb06becb5ace',  # fixed username
    'b6fede4b9cc222433e17cb26cece5bd12a4e13759b6f2ef095bc748ddf32b9b0',
    'ea7375f5d0bb5416da0b11d4aa8fbac5dab2d453224ae880a27da6a01a3d4458',
}


def proot_installation_identity():
    # The tool manifest is root-only. Authenticate it here, before provisioning,
    # rather than widening its permissions or executing the app helper as root.
    expected = [os.environ[key] for key in ('NOLAND_INSTANCE_ID', 'CONTAINER_ID')
                if os.environ.get(key)]
    if (ROOT / 'manifest.json').exists() or (ROOT / 'manifest.json').is_symlink():
        saved = json.loads(read_private(ROOT / 'manifest.json'))
        if 'instance_id' in saved:
            expected.append(saved['instance_id'])
    if not expected:
        raise Failure('allocation_identity_required')
    if any(not isinstance(value, str) or not re.fullmatch(r'[1-9][0-9]{0,19}', value) or
           int(value) > 18446744073709551615 for value in expected):
        raise Failure('allocation_identity_invalid')
    if len(set(expected)) != 1:
        raise Failure('wrong_rental')
    instance_id = expected[0]
    fd = os.open('/', os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW)
    try:
        for name in ('opt', 'noland', 'tools', 'proot-next'):
            child = os.open(name, os.O_RDONLY | os.O_DIRECTORY | os.O_NOFOLLOW, dir_fd=fd)
            os.close(fd)
            fd = child
            info = os.fstat(fd)
            if info.st_uid != 0 or info.st_mode & 0o022:
                raise Failure('unsafe_runtime_path')
        source = os.open('manifest.json', os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK, dir_fd=fd)
        with os.fdopen(source, 'rb') as stream:
            info = os.fstat(stream.fileno())
            if (not stat.S_ISREG(info.st_mode) or info.st_uid != 0 or info.st_gid != 0 or
                    stat.S_IMODE(info.st_mode) != 0o600 or info.st_nlink != 1 or info.st_size > 4096):
                raise Failure('unsafe_runtime_path')
            identity = json.loads(stream.read(4097))
        if (identity != {'schema': 1, 'managed_by': 'noland-proot-next', 'instance_id': instance_id} or
                type(identity.get('schema')) is not int):
            raise Failure('wrong_rental')
        # Unprivileged launches can stat, but cannot read, the 0600 ownership
        # record. Bind this root-validated snapshot to its inode/change metadata.
        snapshot = {key: getattr(info, key) for key in
                    ('st_dev', 'st_ino', 'st_size', 'st_mtime_ns', 'st_ctime_ns')}
        return instance_id, snapshot
    finally:
        os.close(fd)


def install_chrome_launcher(user, meta):
    # Keep the caller/hashed workers unchanged; only app launchers use PRoot.
    path = ROOT / 'managed-app-runtime.py'
    if path.exists() or path.is_symlink():
        installed = read_private(path)
        if hashlib.sha256(installed.encode()).hexdigest() in PREVIOUS_MANAGED_APP_RUNTIME_SHA256:
            replace_private(path, MANAGED_APP_RUNTIME, user.pw_gid)
        elif installed != MANAGED_APP_RUNTIME:
            raise Failure('app_runtime_conflict')
    else:
        write_private(path, MANAGED_APP_RUNTIME, user.pw_gid)
    compat = ROOT / 'app-compat'
    if not compat.exists():
        compat.mkdir(mode=0o750)
        os.chown(compat, 0, user.pw_gid)
        compat.chmod(0o750)
    info = compat.lstat()
    if not stat.S_ISDIR(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022:
        raise Failure('unsafe_runtime_path')
    bwrap = compat / 'bwrap'
    target = '/opt/noland/tools/proot-next/proot'
    if bwrap.exists() or bwrap.is_symlink():
        if not bwrap.is_symlink() or os.readlink(bwrap) != target or bwrap.lstat().st_uid != 0:
            raise Failure('app_runtime_conflict')
    else:
        bwrap.symlink_to(target)
    options = dict(env=session_env(user, meta), cwd='/', user=user.pw_uid,
                   group=user.pw_gid, extra_groups=[], umask=0o077)
    # Independent process group so a timed-out probe cannot leave tracees alive.
    probe = subprocess.Popen(['/usr/bin/python3', '-I', '-B', str(path), 'probe'],
                             stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                             stderr=subprocess.DEVNULL, start_new_session=True, **options)
    try:
        if probe.wait(timeout=12) != 0:
            raise Failure('proot_probe_failed')
    except subprocess.TimeoutExpired:
        raise Failure('proot_probe_failed')
    finally:
        try:
            os.killpg(probe.pid, signal.SIGKILL)
        except ProcessLookupError:
            pass
        probe.wait(timeout=2)
    try:
        command(['/usr/bin/python3', '-I', '-B', str(path), 'configure'], **options)
    except (subprocess.CalledProcessError, subprocess.TimeoutExpired):
        raise Failure('app_launcher_refresh_failed')


def validate_privileged_paths():
    # Check reused directories too; never follow a desktop-planted log/config link.
    for name in ('control', 'xorg-config.d', 'modules', 'modules/drivers', 'modules/extensions'):
        path = ROOT / name
        info = path.lstat()
        if (not stat.S_ISDIR(info.st_mode) or info.st_uid != 0 or
                info.st_mode & (0o077 if name == 'control' else 0o022)):
            raise Failure('unsafe_runtime_path')
    if any((ROOT / 'xorg-config.d').iterdir()):
        raise Failure('configuration_changed')
    for path in (ROOT / 'control').iterdir():
        info = path.lstat()
        expected_type = stat.S_ISSOCK if path.name == 'supervisor.sock' else stat.S_ISREG
        if (not expected_type(info.st_mode) or info.st_uid != 0 or
                info.st_mode & 0o022 or (stat.S_ISREG(info.st_mode) and info.st_nlink != 1)):
            raise Failure('unsafe_runtime_path')
        if path.name == 'supervisor.sock' and info.st_mode & 0o077:
            raise Failure('unsafe_runtime_path')
    for name in ('supervisord.conf', 'manifest.json', 'xorg-worker.py', 'xorg.conf', 'Xauthority'):
        read_private(ROOT / name, binary=True)


def healthy(meta, now=None):
    try:
        health = json.loads((ROOT / 'session/health.json').read_text())
        age = (time.time() if now is None else now) - health['time']
        return health['token'] == meta['token'] and 0 <= age < 4 and health['pid'] > 1
    except (OSError, ValueError, KeyError, TypeError):
        return False


def start(config, phase='start', encoded_edid='', requested_gpu=''):
    if phase not in ('configure', 'start', 'replace-configure', 'replace-start',
                     'migrate-plasma-configure', 'migrate-plasma-start'):
        raise Failure('invalid_arguments')
    if os.geteuid() != 0 or not (Path('/.dockerenv').is_file() or Path('/run/.containerenv').is_file()):
        return 'invalid_scope'
    if not os.access(SUNSHINE, os.X_OK):
        return 'missing_sunshine'
    if any(shutil.which(tool) is None for tool in TOOLS):
        return 'missing_tools'
    secure_root()
    fd = os.open(ROOT / 'startup.lock', os.O_CREAT | os.O_RDWR | os.O_NOFOLLOW, 0o600)
    with os.fdopen(fd, 'w'):
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            return 'startup_busy'
        plasma_migration = phase.startswith('migrate-plasma-')
        if plasma_migration:
            saved = json.loads(read_private(ROOT / 'manifest.json'))
            if not requested_gpu:
                requested_gpu = saved['gpu_bus_id']
            if config is None:
                previous = read_private(ROOT / 'sunshine.conf')
                suffix = fixed_config()
                if not previous.endswith(suffix):
                    raise Failure('configuration_changed')
                base, _ = split_sunshine_settings(previous[:-len(suffix)])
                config = shared_config(base64.b64encode(base.encode()).decode())
        instance_id, proot_identity = proot_installation_identity()
        hw = hardware(encoded_edid, requested_gpu)
        user, meta = provision(config, hw, replacement=phase.startswith('replace-'),
                               plasma_migration=plasma_migration)
        if meta.get('instance_id') != instance_id or meta.get('proot_identity') != proot_identity:
            meta.update(instance_id=instance_id, proot_identity=proot_identity)
            replace_private(ROOT / 'manifest.json', json.dumps(meta), user.pw_gid)
        validate_privileged_paths()
        install_chrome_launcher(user, meta)
        ensure_runtime_session_descriptor(user, meta)
        if phase in ('configure', 'replace-configure', 'migrate-plasma-configure'):
            # Protocol compatibility: this token means this phase succeeded,
            # not that configure launched or checked any services.
            return 'started'
        # Supervisor runs as root: never import Python user-site code from the
        # desktop home. The desktop program explicitly restores its own identity.
        root_env = dict(session_env(user, meta), HOME=str(ROOT), USER='root', LOGNAME='root',
                        PYTHONNOUSERSITE='1')
        options = dict(env=root_env, cwd=ROOT)
        ctl = ['supervisorctl', '-c', str(ROOT / 'supervisord.conf')]
        try:
            command(ctl + ['pid'], **options)
        except subprocess.CalledProcessError:
            # Never unlink a socket or pidfile to force a second instance.
            if (ROOT / 'control/supervisor.sock').exists():
                return 'supervisor_unreachable'
            # Supervisor opens its main log before applying its configured umask.
            command(['supervisord', '-c', str(ROOT / 'supervisord.conf')],
                    start_new_session=True, umask=0o077, **options)
        for program in ('xorg', 'desktop'):
            status = subprocess.run(ctl + ['status', program], stdin=subprocess.DEVNULL,
                                    stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                                    timeout=5, **options).stdout.decode()
            if re.match(r'^' + program + r'\s+(?:FATAL|EXITED|STOPPED)\b', status):
                try:
                    command(ctl + ['start', program], **options)
                except subprocess.CalledProcessError:
                    # Autostart can win this race. The bounded, live readiness
                    # checks below decide success, not this racy command status.
                    pass
        deadline = time.monotonic() + 55
        while time.monotonic() < deadline:
            try:
                status = command(ctl + ['status'], **options).stdout.decode()
            except subprocess.CalledProcessError:
                pass
            else:
                if (all(re.search(r'^' + name + r'\s+RUNNING\s', status, re.M)
                        for name in ('xorg', 'desktop')) and healthy(meta)):
                    if phase == 'replace-start':
                        prefer_high_clock_output(user, meta, hw)
                    control_restore_selection(user, meta)
                    return 'started'
            time.sleep(.5)
        return 'session_not_ready'


# Control-v1 deliberately shares the immutable runtime definitions above, not
# provision()/start(): even status must never install, migrate, or repair state.
def control_command(args, **kwargs):
    import selectors
    deadline = time.monotonic() + 15
    kwargs.setdefault('env', {'PATH': '/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin',
                              'LANG': 'C.UTF-8', 'PYTHONNOUSERSITE': '1',
                              'PYTHONDONTWRITEBYTECODE': '1',
                              'LD_LIBRARY_PATH': '/opt/nvidia-drivers/lib64'})
    with subprocess.Popen(args, stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                          stderr=subprocess.PIPE, **kwargs) as child:
        try:
            buffers = {child.stdout: bytearray(), child.stderr: bytearray()}
            with selectors.DefaultSelector() as selector:
                for pipe in buffers:
                    selector.register(pipe, selectors.EVENT_READ)
                while selector.get_map():
                    remaining = deadline - time.monotonic()
                    if remaining <= 0:
                        raise Failure('control_timeout')
                    for key, _ in selector.select(min(remaining, .2)):
                        chunk = os.read(key.fileobj.fileno(), 8192)
                        if not chunk:
                            selector.unregister(key.fileobj)
                        else:
                            buffers[key.fileobj].extend(chunk)
                            if len(buffers[key.fileobj]) > 65536:
                                raise Failure('control_output_limit')
            code = child.wait(timeout=max(.01, deadline - time.monotonic()))
            result = subprocess.CompletedProcess(args, code, bytes(buffers[child.stdout]),
                                                 bytes(buffers[child.stderr]))
            if code:
                raise subprocess.CalledProcessError(code, args)
            return result
        finally:
            if child.poll() is None:
                child.kill()
                child.wait()


def control_validate():
    # Unlike secure_root(), these checks cannot create or chmod anything.
    for path in (ROOT.parent.parent, ROOT.parent, ROOT):
        info = path.lstat()
        if not stat.S_ISDIR(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022:
            raise Failure('unsafe_runtime_path')
    validate_privileged_paths()
    meta = json.loads(read_private(ROOT / 'manifest.json'))
    user = pwd.getpwnam(USER)
    if (user.pw_uid == 0 or user.pw_uid != meta['uid'] or user.pw_gid != meta['gid'] or
            user.pw_dir != str(ROOT / 'session')):
        raise Failure('account_changed')
    if (meta.get('backend') != 'nvidia-xorg-nvfbc' or meta.get('desktop') != 'plasma-x11' or
            not re.fullmatch(r':(?:19[0-9]|2[0-8][0-9])', meta['display']) or
            not re.fullmatch(r'[0-9a-f]{64}', meta['token'])):
        raise Failure('configuration_changed')
    for name in ('session', 'session/run', 'session/run/pulse'):
        info = (ROOT / name).lstat()
        if (not stat.S_ISDIR(info.st_mode) or info.st_uid != user.pw_uid or
                info.st_gid != user.pw_gid or info.st_mode & 0o077):
            raise Failure('unsafe_runtime_path')
    previous = read_private(ROOT / 'sunshine.conf')
    suffix = fixed_config()
    if not previous.endswith(suffix):
        raise Failure('configuration_changed')
    base, overrides = split_sunshine_settings(previous[:-len(suffix)])
    config = shared_config(base64.b64encode(base.encode()).decode())
    hw = hardware('', meta['gpu_bus_id'])
    if (previous != render_sunshine_settings(config, overrides) + suffix or
            meta['digest'] != runtime_digest(config, hw, WORKER) or
            read_private(ROOT / 'worker.py') != WORKER or
            read_private(ROOT / 'supervisord.conf') != supervisor_config(ROOT) or
            read_private(ROOT / 'xorg-worker.py') != XORG_WORKER or
            not configured_xorg_output(hw) or
            read_private(ROOT / 'monitor.edid', binary=True) != base64.b64decode(hw['edid']) or
            any(not (ROOT / 'modules' / name).is_symlink() or
                os.readlink(ROOT / 'modules' / name) != target for name, target in hw['modules'].items())):
        raise Failure('configuration_changed')
    if meta.get('audio_backend') != 'pipewire':
        raise Failure('audio_configuration_changed')
    validate_pipewire_files()
    return user, meta, hashlib.sha256(base64.b64decode(hw['edid'])).hexdigest()


def control_options(user, meta):
    return dict(env=session_env(user, meta), cwd='/', user=user.pw_uid,
                group=user.pw_gid, extra_groups=[])


def control_supervisor(user, meta):
    options = dict(env=dict(session_env(user, meta), HOME=str(ROOT), USER='root',
                           LOGNAME='root', PYTHONNOUSERSITE='1',
                           PYTHONDONTWRITEBYTECODE='1'), cwd=ROOT)
    ctl = ['supervisorctl', '-c', str(ROOT / 'supervisord.conf')]
    pid = int(command(ctl + ['pid'], **options).stdout.strip())
    process = Path('/proc', str(pid))
    args = (process / 'cmdline').read_bytes().split(b'\0')
    if (pid <= 1 or process.stat().st_uid != 0 or
            str(ROOT / 'supervisord.conf').encode() not in args or
            not any(Path(os.fsdecode(arg)).name == 'supervisord' for arg in args if arg)):
        raise Failure('supervisor_unreachable')
    if int(read_private(ROOT / 'control/supervisord.pid').strip()) != pid:
        raise Failure('supervisor_unreachable')
    # Check each pid separately: supervisorctl status returns nonzero for a stopped
    # program. A private XML-RPC query avoids accepting arbitrary CLI error output.
    import http.client
    import socket
    import xmlrpc.client

    class PrivateConnection(http.client.HTTPConnection):
        def connect(self):
            self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
            self.sock.settimeout(5)
            self.sock.connect(str(ROOT / 'control/supervisor.sock'))

    def rpc(method):
        conn = PrivateConnection('localhost', timeout=5)
        try:
            body = xmlrpc.client.dumps((), methodname='supervisor.' + method).encode()
            conn.request('POST', '/RPC2', body, {'Content-Type': 'text/xml'})
            response = conn.getresponse()
            data = response.read(65537)
            if response.status != 200 or len(data) > 65536 or b'<!' in data:
                raise Failure('supervisor_unreachable')
            values, _ = xmlrpc.client.loads(data)
            if len(values) != 1:
                raise Failure('supervisor_unreachable')
            return values[0]
        finally:
            conn.close()

    if rpc('getPID') != pid:
        raise Failure('supervisor_unreachable')
    processes = rpc('getAllProcessInfo')
    if {p['name'] for p in processes} != {'desktop', 'xorg'} or len(processes) != 2:
        raise Failure('configuration_changed')
    result = {p['name']: p for p in processes}
    for name, info in result.items():
        if info['group'] != name:
            raise Failure('configuration_changed')
        if info['statename'] == 'RUNNING':
            proc = Path('/proc', str(info['pid']))
            uid = user.pw_uid if name == 'desktop' else 0
            if proc.stat().st_uid != uid:
                raise Failure('account_changed')
            # The private supervisor must actually be this process's parent.
            status = (proc / 'status').read_text()
            if not re.search(r'^PPid:\s+' + str(pid) + r'$', status, re.M):
                raise Failure('supervisor_unreachable')
    return ctl, options, result


def control_health(user, meta, processes):
    if processes['desktop']['statename'] != 'RUNNING':
        return None
    # Inspect the desktop's /proc entries as its uid, just like WORKER. Container
    # root need not (and usually does not) have CAP_SYS_PTRACE over other uids.
    script = r'''import json
import os
from pathlib import Path
import stat
import sys
import time
root = Path('/opt/noland/runtime')
meta = json.loads((root / 'manifest.json').read_text())
fd = os.open(root / 'session/health.json', os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
with os.fdopen(fd, 'r') as stream:
    info = os.fstat(stream.fileno())
    if not stat.S_ISREG(info.st_mode) or info.st_uid != os.getuid() or info.st_size > 4096:
        sys.exit(1)
    health = json.loads(stream.read(4097))
pid = health['pid']
proc = Path('/proc', str(pid))
if (health['token'] != meta['token'] or not 0 <= time.time() - health['time'] < 4 or
        type(pid) is not int or pid <= 1 or proc.stat().st_uid != os.getuid() or
        os.readlink(proc / 'exe') != '/opt/noland/sunshine-x11/bin/sunshine' or
        os.getpgid(pid) != int(sys.argv[1])):
    sys.exit(1)
inodes = set()
for path in (proc / 'fd').iterdir():
    try:
        target = os.readlink(path)
        if target.startswith('socket:['):
            inodes.add(target[8:-1])
    except FileNotFoundError:
        pass
rows = Path('/proc/net/tcp').read_text().splitlines()[1:]
if not any(row.split()[1] == '0100007F:BB75' and row.split()[3] == '0A' and
           row.split()[9] in inodes for row in rows):
    sys.exit(1)
print(pid)
'''
    try:
        return int(command(['/usr/bin/python3', '-I', '-B', '-c', script,
                            str(processes['desktop']['pid'])],
                           **control_options(user, meta)).stdout.strip())
    except (OSError, ValueError, subprocess.SubprocessError):
        return None


def control_idle(user, meta, processes):
    pid = control_health(user, meta, processes)
    if pid is None:
        # Recovery of a stopped owned worker is safe only with no Sunshine TCP
        # listeners. A running/unhealthy worker is ambiguous, so never kill it.
        if processes['desktop']['statename'] not in ('STOPPED', 'EXITED', 'FATAL'):
            raise Failure('session_not_ready')
        for name in ('tcp', 'tcp6'):
            for row in Path('/proc/net', name).read_text().splitlines()[1:]:
                fields = row.split()
                if fields[3] == '0A' and int(fields[1].split(':')[-1], 16) in (47984, 47989, 47990, 48010):
                    raise Failure('session_not_ready')
        return
    import http.client
    import xml.etree.ElementTree as ET
    conn = http.client.HTTPConnection('127.0.0.1', 47989, timeout=3)
    try:
        conn.request('GET', '/serverinfo')
        response = conn.getresponse()
        data = response.read(16385)
        if response.status != 200 or len(data) > 16384 or b'<!' in data:
            raise Failure('session_not_ready')
        document = ET.fromstring(data)
        if document.get('status_code') != '200':
            raise Failure('session_not_ready')
        if document.findtext('currentgame') != '0' or document.findtext('state') != 'SUNSHINE_SERVER_FREE':
            raise Failure('stream_active')
        if control_health(user, meta, processes) != pid:
            raise Failure('session_not_ready')
    finally:
        conn.close()


def control_mode(mode):
    if (not isinstance(mode, dict) or set(mode) != {'width', 'height', 'refreshMillihz'} or
            any(type(value) is not int for value in mode.values()) or
            not 320 <= mode['width'] <= 4095 or not 200 <= mode['height'] <= 4095 or
            not 30000 <= mode['refreshMillihz'] <= 240000):
        raise Failure('invalid_arguments')
    return mode


def control_selection(meta):
    path = ROOT / 'display-mode.json'
    if not path.exists() and not path.is_symlink():
        return None
    saved = json.loads(read_private(path))
    mode = control_mode(saved['mode'])
    if any(not isinstance(saved.get(key), str) or not re.fullmatch(r'[0-9a-f]{64}', saved[key])
           for key in ('token', 'digest')):
        raise Failure('configuration_changed')
    if saved['token'] != meta['token'] or saved['digest'] != meta['digest']:
        # Explicit re-provisioning can change the runtime binding. Retain the old
        # selection in place for recovery, but do not replay it or prevent startup.
        # Status reports no current selection until a new explicit apply replaces it.
        return None
    return mode


def control_modes(user, meta):
    text = command(['xrandr', '--query'], **control_options(user, meta)).stdout.decode()
    outputs, modes, active = [], [], None
    current = None
    for line in text.splitlines():
        if line and not line[0].isspace():
            fields = line.split()
            current = fields[0] if len(fields) > 1 and fields[1] == 'connected' else None
            if current:
                if not re.fullmatch(r'[A-Za-z0-9_.:-]{1,128}', current):
                    raise Failure('configuration_changed')
                outputs.append(current)
        elif current:
            match = re.fullmatch(r'\s+(\d+)x(\d+)\s+(.+)', line)
            if not match:
                continue
            for rate in match[3].split():
                timing = re.fullmatch(r'(\d+(?:\.\d+)?)([+*]*)', rate)
                if not timing:
                    continue
                mode = dict(width=int(match[1]), height=int(match[2]),
                            refreshMillihz=round(float(timing[1]) * 1000))
                modes.append(mode)
                if '*' in timing[2]:
                    if active is not None:
                        raise Failure('configuration_changed')
                    active = mode
    if len(outputs) != 1 or active is None:
        raise Failure('session_not_ready')
    return outputs[0], modes, active


def control_matching(mode, candidates):
    # xrandr prints two decimal places; EDID clocks may yield 59.94 for 60 Hz.
    matches = [candidate for candidate in candidates if
               candidate['width'] == mode['width'] and candidate['height'] == mode['height'] and
               abs(candidate['refreshMillihz'] - mode['refreshMillihz']) <= 100]
    if not matches:
        raise Failure('mode_unavailable')
    return min(matches, key=lambda candidate: abs(candidate['refreshMillihz'] - mode['refreshMillihz']))


def prefer_high_clock_output(user, meta, hw):
    preferred = preferred_edid_timing(hw)
    if preferred is None:
        return
    mode, clock = preferred
    try:
        control_matching(mode, control_modes(user, meta)[1])
        return
    except Failure as exc:
        if str(exc) != 'mode_unavailable':
            raise
    current = configured_xorg_output(hw)
    log = ROOT / 'control/Xorg.log'
    fd = os.open(log, os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, 'rb') as stream:
        info = os.fstat(stream.fileno())
        if not stat.S_ISREG(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022:
            raise Failure('unsafe_runtime_path')
        stream.seek(max(info.st_size - 65536, 0))
        candidate = higher_clock_output(stream.read(65536).decode('utf-8', errors='replace'), current, clock)
    if candidate is None:
        return
    ctl, options, processes = control_supervisor(user, meta)
    control_idle(user, meta, processes)

    def stop_running():
        _, _, processes = control_supervisor(user, meta)
        for name in ('desktop', 'xorg'):
            if processes[name]['statename'] not in ('STOPPED', 'EXITED', 'FATAL'):
                command(ctl + ['stop', name], **options)

    def start_and_wait():
        for name in ('xorg', 'desktop'):
            command(ctl + ['start', name], **options)
        deadline = time.monotonic() + 25
        while time.monotonic() < deadline:
            _, _, processes = control_supervisor(user, meta)
            if control_health(user, meta, processes) is not None:
                return
            time.sleep(.5)
        raise Failure('session_not_ready')

    xorg = ROOT / 'xorg.conf'
    try:
        stop_running()
        replace_private(xorg, xorg_config(hw, candidate), user.pw_gid)
        start_and_wait()
        control_matching(mode, control_modes(user, meta)[1])
    except (Failure, OSError, subprocess.SubprocessError):
        stop_running()
        replace_private(xorg, xorg_config(hw, current), user.pw_gid)
        start_and_wait()


def control_switch(user, meta, mode):
    output, available, _ = control_modes(user, meta)
    selected = control_matching(mode, available)
    try:
        command(['xrandr', '--output', output, '--mode', f"{selected['width']}x{selected['height']}",
                 '--rate', f"{selected['refreshMillihz'] / 1000:.3f}"], **control_options(user, meta))
        _, _, active = control_modes(user, meta)
        control_matching(mode, [active])
    except (Failure, subprocess.CalledProcessError) as exc:
        raise Failure('mode_apply_failed') from exc


def control_restore_selection(user, meta):
    selected = control_selection(meta)
    if selected is not None:
        _, _, active = control_modes(user, meta)
        if (active['width'] != selected['width'] or active['height'] != selected['height'] or
                abs(active['refreshMillihz'] - selected['refreshMillihz']) > 100):
            _, _, processes = control_supervisor(user, meta)
            control_idle(user, meta, processes)
            control_switch(user, meta, selected)


def control_start_supervisor(user, meta):
    """Recover a dead private supervisor after restart, under startup.lock."""
    import socket
    pidfile = ROOT / 'control/supervisord.pid'
    if pidfile.exists():
        pid = int(read_private(pidfile).strip())
        if pid <= 1 or Path('/proc', str(pid)).exists():
            raise Failure('supervisor_unreachable')
    # A missing/stale pidfile alone is not evidence that the supervisor is dead.
    # Refuse to launch alongside a surviving supervisor or orphaned worker.
    owned_paths = {str(ROOT / name).encode() for name in
                   ('supervisord.conf', 'worker.py', 'xorg-worker.py', 'xorg.conf')}
    for process in Path('/proc').iterdir():
        if not process.name.isdecimal():
            continue
        try:
            args = (process / 'cmdline').read_bytes().split(b'\0')
        except FileNotFoundError:
            continue
        if owned_paths.intersection(args):
            raise Failure('supervisor_unreachable')
    sockpath = ROOT / 'control/supervisor.sock'
    with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as connection:
        connection.settimeout(2)
        try:
            connection.connect(str(sockpath))
        except (FileNotFoundError, ConnectionRefusedError):
            pass
        else:
            raise Failure('supervisor_unreachable')
    control_idle(user, meta, {'desktop': {'statename': 'STOPPED'}})
    # Recheck root ownership/types immediately before removing only stale private
    # control endpoints. Configuration, pairing and session data are retained.
    validate_privileged_paths()
    sockpath.unlink(missing_ok=True)
    pidfile.unlink(missing_ok=True)
    options = dict(env=dict(session_env(user, meta), HOME=str(ROOT), USER='root',
                           LOGNAME='root', PYTHONNOUSERSITE='1',
                           PYTHONDONTWRITEBYTECODE='1'), cwd=ROOT)
    command(['supervisord', '-c', str(ROOT / 'supervisord.conf')],
            start_new_session=True, umask=0o077, **options)


def control_recover(user, meta, restart=False):
    supervisor_started = False
    try:
        ctl, options, processes = control_supervisor(user, meta)
    except subprocess.CalledProcessError:
        control_start_supervisor(user, meta)
        supervisor_started = True
        ctl, options, processes = control_supervisor(user, meta)
    if (processes['xorg']['statename'] == 'RUNNING' and
            control_health(user, meta, processes) is not None):
        if supervisor_started:
            control_restore_selection(user, meta)
            return
        if not restart:
            return
        control_idle(user, meta, processes)
        command(ctl + ['restart', 'desktop'], **options)
    else:
        # Never interrupt an active or unverified running desktop to repair it.
        if processes['desktop']['statename'] in ('STOPPED', 'EXITED', 'FATAL'):
            control_idle(user, meta, processes)
        for name in ('xorg', 'desktop'):
            if processes[name]['statename'] in ('STOPPED', 'EXITED', 'FATAL'):
                try:
                    command(ctl + ['start', name], **options)
                except subprocess.CalledProcessError:
                    # Autostart may have won; live health below decides success.
                    pass
    deadline = time.monotonic() + 55
    while time.monotonic() < deadline:
        _, _, processes = control_supervisor(user, meta)
        if (processes['xorg']['statename'] == 'RUNNING' and
                control_health(user, meta, processes) is not None):
            control_restore_selection(user, meta)
            return
        time.sleep(.5)
    raise Failure('session_not_ready')


def sunshine_api_settings(request):
    import http.client
    import ssl
    username, password = request.get('username'), request.get('password')
    if (not isinstance(username, str) or not username or ':' in username or len(username) > 1024 or
            not isinstance(password, str) or not password or len(password) > 4096):
        raise Failure('sunshine_auth')
    auth = base64.b64encode(f'{username}:{password}'.encode()).decode()
    # TLS is confined to the verified rental's loopback. SSH authenticates the
    # rental; never follow redirects or return the API's raw response.
    conn = http.client.HTTPSConnection('127.0.0.1', 47990, timeout=4,
                                       context=ssl._create_unverified_context())
    try:
        conn.request('GET', '/api/config', headers={'Authorization': 'Basic ' + auth,
                     'Origin': 'https://127.0.0.1:47990'})
        response = conn.getresponse()
        if response.status in (401, 403):
            raise Failure('sunshine_auth')
        data = response.read(65537)
        if response.status != 200 or len(data) > 65536:
            raise Failure('sunshine_api_unavailable')
        payload = json.loads(data)
        if not isinstance(payload, dict) or payload.get('status') in (False, 'false'):
            raise Failure('sunshine_api_unavailable')
        values = payload.get('config', payload)
        if not isinstance(values, dict):
            raise Failure('sunshine_api_unavailable')
        return sunshine_settings_patch({key: values[key] for key in EDITABLE_SUNSHINE if key in values})
    except (OSError, ValueError, http.client.HTTPException):
        raise Failure('sunshine_api_unavailable') from None
    finally:
        conn.close()


def control_sunshine_settings(action, request, user, meta):
    path = ROOT / 'sunshine.conf'
    previous = read_private(path)
    suffix = fixed_config()
    base, overrides = split_sunshine_settings(previous[:-len(suffix)])
    ctl, options, processes = control_supervisor(user, meta)
    if control_health(user, meta, processes) is None:
        raise Failure('session_not_ready')
    values = sunshine_api_settings(request)
    if action == 'sunshine-read':
        # Sunshine omits absent directives from its config response.
        return {key: int(value) for key, value in values.items()}
    control_idle(user, meta, processes)
    changes = sunshine_settings_patch(request.get('settings'))
    updated = {} if action == 'sunshine-reset' else {**overrides, **changes}
    desired = render_sunshine_settings(base, updated) + suffix
    if desired != previous:
        original_values = values
        def restart_and_read():
            command(ctl + ['restart', 'desktop'], **options)
            deadline = time.monotonic() + 25
            while time.monotonic() < deadline:
                _, _, current = control_supervisor(user, meta)
                if control_health(user, meta, current) is not None:
                    control_restore_selection(user, meta)
                    return sunshine_api_settings(request)
                time.sleep(.5)
            raise Failure('session_not_ready')

        replace_private(path, desired, user.pw_gid)
        try:
            values = restart_and_read()
            expected = {**sunshine_fields(base), **updated}
            if any(values.get(key) != expected.get(key) for key in EDITABLE_SUNSHINE
                   if key in expected or key in overrides):
                raise Failure('sunshine_settings_unverified')
        except Exception:
            try:
                replace_private(path, previous, user.pw_gid)
                if restart_and_read() != original_values:
                    raise Failure('sunshine_settings_unverified')
            except Exception:
                raise Failure('sunshine_settings_recovery_required') from None
            raise Failure('sunshine_settings_rolled_back') from None
    return {key: int(value) for key, value in values.items()}


def control_run(action, instance_id, mode):
    if (os.geteuid() != 0 or not (Path('/.dockerenv').is_file() or Path('/run/.containerenv').is_file()) or
            (os.environ.get('CONTAINER_ID') and os.environ['CONTAINER_ID'] != instance_id)):
        raise Failure('invalid_scope')
    if action not in ('status', 'apply', 'restart', 'recover',
                      'sunshine-read', 'sunshine-save', 'sunshine-reset'):
        raise Failure('invalid_arguments')
    # Validate the parent chain before opening even the existing lock file.
    for path in (ROOT.parent.parent, ROOT.parent, ROOT):
        info = path.lstat()
        if not stat.S_ISDIR(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o022:
            raise Failure('unsafe_runtime_path')
    fd = os.open(ROOT / 'startup.lock', os.O_RDONLY | os.O_NOFOLLOW | os.O_NONBLOCK)
    with os.fdopen(fd, 'r'):
        info = os.fstat(fd)
        if not stat.S_ISREG(info.st_mode) or info.st_uid != 0 or info.st_mode & 0o077:
            raise Failure('unsafe_runtime_path')
        try:
            fcntl.flock(fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            raise Failure('startup_busy')
        user, meta, edid_hash = control_validate()
        if meta.get('instance_id') != instance_id:
            raise Failure('wrong_rental')
        if action.startswith('sunshine-'):
            return control_sunshine_settings(action, mode, user, meta)
        selected = control_selection(meta)
        if action in ('restart', 'recover'):
            control_recover(user, meta, restart=action == 'restart')
        ctl, options, processes = control_supervisor(user, meta)
        if action == 'apply':
            if processes['xorg']['statename'] != 'RUNNING':
                raise Failure('session_not_ready')
            control_mode(mode)
            control_matching(mode, control_modes(user, meta)[1])
            control_idle(user, meta, processes)
            if control_health(user, meta, processes) is None:
                raise Failure('session_not_ready')
            control_switch(user, meta, mode)
            if control_health(user, meta, processes) is None:
                raise Failure('session_not_ready')
        _, _, processes = control_supervisor(user, meta)
        xorg_active = processes['xorg']['statename'] == 'RUNNING'
        output, available, active = None, [], None
        if xorg_active:
            output, available, active = control_modes(user, meta)
        sunshine_active = control_health(user, meta, processes) is not None
        if action != 'status' and not sunshine_active:
            raise Failure('session_not_ready')
        if action == 'apply':
            try:
                control_matching(mode, [active])
            except (Failure, TypeError):
                raise Failure('mode_apply_failed')
            replace_private(ROOT / 'display-mode.json', json.dumps({
                'token': meta['token'], 'digest': meta['digest'], 'mode': mode}), user.pw_gid)
            selected = mode
        return dict(installedProfileHash=edid_hash, outputName=output, activeMode=active,
                    selectedMode=selected, availableModes=available, xorgActive=xorg_active,
                    sunshineActive=sunshine_active)


def control_main():
    import signal
    import socket
    global command, USER
    command = control_command
    # Bound the complete operation as well as subprocess output and socket waits.
    socket.setdefaulttimeout(5)
    def timed_out(*_):
        raise Failure('control_timeout')
    signal.signal(signal.SIGALRM, timed_out)
    signal.alarm(100)
    nonce, result, observation = 'invalid', 'invalid_arguments', None
    try:
        metadata = json.loads(read_private(ROOT / 'manifest.json'))
        USER = metadata.get('user', 'noland-stream')
        if not re.fullmatch(r'[a-z_][a-z0-9_-]{2,31}', USER):
            raise Failure('invalid_username')
        if len(sys.argv) != 6 or not re.fullmatch(r'[a-f0-9]{32}', sys.argv[2]):
            raise Failure('invalid_arguments')
        nonce = sys.argv[2]
        if not re.fullmatch(r'[1-9][0-9]{0,19}', sys.argv[4]) or len(sys.argv[5]) > 512:
            raise Failure('invalid_arguments')
        action = sys.argv[3]
        if action.startswith('sunshine-'):
            if sys.argv[5] or not isinstance(globals().get('SUNSHINE_REQUEST'), dict):
                raise Failure('invalid_arguments')
            payload = SUNSHINE_REQUEST
        else:
            payload = json.loads(base64.b64decode(sys.argv[5], validate=True))
        observation = control_run(action, sys.argv[4], payload)
        result = 'ok'
    except Failure as exc:
        result = str(exc)
    except Exception:
        # Never return subprocess output, paths from exceptions, session tokens,
        # cookies, or response bodies to the desktop/logs.
        result = 'control_failed'
    finally:
        signal.alarm(0)
    print(json.dumps(dict(nonce=nonce, result=result, status=observation)), flush=True)
    return 0 if result == 'ok' else 1


def main():
    global USER
    nonce = sys.argv[1] if len(sys.argv) > 1 else 'invalid'
    if not re.fullmatch(r'[A-Za-z0-9_-]{1,128}', nonce):
        nonce, result = 'invalid', 'invalid_nonce'
    else:
        try:
            if len(sys.argv) > 7:
                raise Failure('invalid_arguments')
            requested_user = sys.argv[6] if len(sys.argv) > 6 else USER
            if not re.fullmatch(r'[a-z_][a-z0-9_-]{2,31}', requested_user):
                raise Failure('invalid_username')
            USER = requested_user
            phase = sys.argv[3] if len(sys.argv) > 3 else 'start'
            if phase not in ('configure', 'start', 'replace-configure', 'replace-start',
                             'migrate-plasma-configure', 'migrate-plasma-start'):
                raise Failure('invalid_arguments')
            encoded = sys.argv[2] if len(sys.argv) > 2 else ''
            config = None if phase.startswith('migrate-plasma-') and not encoded else shared_config(encoded)
            result = start(config, phase,
                           sys.argv[4] if len(sys.argv) > 4 else '',
                           sys.argv[5] if len(sys.argv) > 5 else '')
        except Failure as exc:
            result = str(exc)
        except (OSError, KeyError, ValueError, subprocess.SubprocessError):
            result = 'startup_error'
    print(f'NOLAND_SUNSHINE_STARTUP_V1 {nonce} {result}', flush=True)
    return 0 if result == 'started' else 1


if __name__ == '__main__':
    sys.exit(control_main() if len(sys.argv) > 1 and sys.argv[1] == 'control-v1' else main())
