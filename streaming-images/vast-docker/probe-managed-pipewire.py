"""Isolated audio loopback probe. Inject NOLAND_STARTUP_SOURCE over authorized SSH.

No provider or existing managed services are changed. Temporary daemons run as
noland-stream with a separate runtime directory and a private D-Bus session.
"""
import json
import os
from pathlib import Path
import pwd
import shutil
import subprocess
import tempfile

INNER = r'''
import json, math, os, struct, subprocess, time
from pathlib import Path
root = Path(os.environ['PROBE_ROOT'])
children = []
def call(args, **kwargs):
    return subprocess.run(args, capture_output=True, timeout=8, **kwargs)
try:
    for args in [
        ['/usr/bin/pipewire', '-c', 'pipewire.conf'],
        ['/usr/bin/wireplumber', '-c', 'wireplumber.conf', '--profile=noland'],
        ['/usr/bin/pipewire-pulse', '-c', 'pipewire-pulse.conf'],
    ]:
        with open(root / 'session' / ('probe-' + Path(args[0]).name + '.log'), 'wb') as log:
            children.append(subprocess.Popen(args, stdin=subprocess.DEVNULL, stdout=log, stderr=log))
    deadline = time.monotonic() + 12
    while True:
        result = call(['pactl', '--format=json', 'info'])
        if result.returncode == 0:
            info = json.loads(result.stdout)
            sinks = call(['pactl', 'list', 'short', 'sinks'])
            if b'noland' in sinks.stdout:
                break
        if any(child.poll() is not None for child in children):
            raise RuntimeError('audio child exited')
        if time.monotonic() > deadline:
            raise RuntimeError('audio readiness timeout')
        time.sleep(.2)
    print('PROBE SERVER', info.get('server_name'), info.get('default_sample_specification'), flush=True)
    print('PROBE SINKS', sinks.stdout.decode(), flush=True)
    client_env = {key: value for key, value in os.environ.items()
                  if key not in ('PIPEWIRE_CONFIG_DIR', 'PIPEWIRE_CONFIG_PREFIX', 'WIREPLUMBER_CONFIG_DIR')}
    metadata = call(['pw-metadata', '-n', 'settings'], env=client_env)
    print('METADATA', metadata.returncode, metadata.stdout.decode(), metadata.stderr.decode(), flush=True)
    for action, target in [('set-default-sink', 'noland'), ('set-default-source', 'noland.monitor')]:
        if call(['pactl', action, target]).returncode:
            raise RuntimeError('cannot select private audio device')
    recorder = subprocess.Popen(
        ['parec', '--raw', '--rate=48000', '--channels=2', '--format=float32le', '--device=noland.monitor'],
        stdin=subprocess.DEVNULL, stdout=subprocess.PIPE, stderr=subprocess.PIPE)
    try:
        # Stream recording must drain concurrently; otherwise its output pipe can
        # backpressure the graph and stall playback before the tone completes.
        import threading
        captured = bytearray()
        def drain():
            while True:
                chunk = recorder.stdout.read(8192)
                if not chunk:
                    break
                if len(captured) < 4 * 1024 * 1024:
                    captured.extend(chunk)
        reader = threading.Thread(target=drain, daemon=True)
        reader.start()
        tone = b''.join(struct.pack('<ff', .1 * math.sin(2 * math.pi * 440 * i / 48000),
                                   .1 * math.sin(2 * math.pi * 440 * i / 48000)) for i in range(48000))
        playback = call(['pacat', '--playback', '--raw', '--rate=48000', '--channels=2',
                         '--format=float32le', '--device=noland'], input=tone)
        recorder.terminate()
        recorder.wait(timeout=5)
        reader.join(timeout=5)
        samples = struct.unpack('<' + 'f' * (len(captured) // 4), captured[:len(captured) // 4 * 4])
        peak = max((abs(sample) for sample in samples), default=0)
        print('AUDIO LOOPBACK playback_exit', playback.returncode,
              'captured_bytes', len(captured), 'peak', peak, flush=True)
        if playback.returncode or peak < .01:
            raise RuntimeError('private audio loopback not verified')
    finally:
        if recorder.poll() is None:
            recorder.kill()
            recorder.wait()
        recorder.stdout.close()
        recorder.stderr.close()
finally:
    for child in reversed(children):
        if child.poll() is None:
            child.terminate()
    for child in reversed(children):
        try:
            child.wait(timeout=5)
        except subprocess.TimeoutExpired:
            child.kill()
            child.wait()
'''


def main(source):
    ns = {'__name__': 'noland_audio_probe_definitions'}
    exec(compile(source, 'reviewed-startup-source', 'exec'), ns)
    user = pwd.getpwnam('noland-stream')
    probe = Path(tempfile.mkdtemp(prefix='noland-pipewire-probe-', dir='/opt/noland'))
    os.chown(probe, 0, user.pw_gid)
    probe.chmod(0o750)
    try:
        ns['ROOT'] = probe
        for name in ('session', 'session/run', 'session/run/pulse', 'session/config', 'session/data', 'session/cache'):
            path = probe / name
            path.mkdir(mode=0o700)
            os.chown(path, user.pw_uid, user.pw_gid)
        for name, text in ns['pipewire_files']().items():
            ns['write_private'](probe / name, text, user.pw_gid)
        env = {
            'PATH': '/usr/bin:/bin', 'HOME': str(probe / 'session'),
            'USER': user.pw_name, 'LOGNAME': user.pw_name,
            'XDG_CONFIG_HOME': str(probe / 'session/config'), 'XDG_DATA_HOME': str(probe / 'session/data'),
            'XDG_CACHE_HOME': str(probe / 'session/cache'), 'XDG_RUNTIME_DIR': str(probe / 'session/run'),
            'PULSE_SERVER': 'unix:' + str(probe / 'session/run/pulse/native'),
            'PIPEWIRE_CONFIG_DIR': str(probe), 'PIPEWIRE_CONFIG_PREFIX': '',
            'WIREPLUMBER_CONFIG_DIR': str(probe),
            'DBUS_SYSTEM_BUS_ADDRESS': 'unix:path=' + str(probe / 'no-system-bus'), 'PROBE_ROOT': str(probe),
        }
        result = subprocess.run(
            ['/usr/bin/dbus-run-session', '--', '/usr/bin/python3', '-u', '-c', INNER],
            user=user.pw_uid, group=user.pw_gid, extra_groups=[], env=env,
            cwd='/', capture_output=True, text=True, timeout=40)
        print(result.stdout)
        print('PROBE EXIT', result.returncode)
        print(result.stderr[-5000:])
        for path in (probe / 'session').glob('probe-*.log'):
            print(path.name, path.read_text(errors='replace')[-5000:])
        return result.returncode
    finally:
        shutil.rmtree(probe)


if __name__ == '__main__':
    raise SystemExit(main(NOLAND_STARTUP_SOURCE))
