"""Run a bounded private-home/window smoke test on an explicitly selected rental.

Usage: python3 verify-container-runtime.py INSTANCE_ID /path/to/storage-fixture.c
Creates one retained qualification app and its own data; never uses a real game's files.
"""
import json
import os
from pathlib import Path
import pwd
import re
import subprocess
import sys
import time
import uuid


def main():
    expected, source = sys.argv[1:]
    root = Path('/opt/noland/runtime')
    manifest = json.loads((root / 'manifest.json').read_text())
    assert str(manifest['instance_id']) == expected
    name = manifest.get('user', 'noland-stream')
    assert isinstance(name, str) and re.fullmatch(r'[a-z_][a-z0-9_-]{2,31}', name)
    user = pwd.getpwnam(name)
    descriptor = json.loads((root / 'runtime-session.json').read_text())
    assert user.pw_uid == descriptor['uid'] and descriptor['display'] == manifest['display']
    home = Path(user.pw_dir)
    env = {
        'HOME': str(home), 'PATH': '/usr/local/bin:/usr/bin:/bin',
        'USER': user.pw_name, 'LOGNAME': user.pw_name, 'LANG': 'C.UTF-8',
        'XDG_CONFIG_HOME': descriptor['xdgConfigHome'],
        'XDG_DATA_HOME': descriptor['xdgDataHome'],
        'XDG_STATE_HOME': descriptor['xdgStateHome'],
        'DISPLAY': descriptor['display'], 'XAUTHORITY': descriptor['authoritySource'],
    }

    def run(args, input=None, timeout=240):
        result = subprocess.run(
            args, input=input, capture_output=True, env=env, cwd=home,
            user=user.pw_uid, group=user.pw_gid, extra_groups=[], timeout=timeout)
        if result.returncode:
            raise RuntimeError(f'{args[0]} failed: {result.stderr.decode(errors="replace")[-5000:]}')
        return result.stdout.decode()

    def runtime(*args):
        return json.loads(run(['/usr/local/bin/noland-runtime', *args]))

    doctor = runtime('doctor', '--json')
    assert doctor['compatibility'] == 'validated-session', doctor
    unique = str(uuid.uuid4())
    install = Path(descriptor['xdgDataHome']) / 'noland-runtime/qualifications' / unique
    run(['/usr/bin/mkdir', '-p', str(install / 'bin')])
    executable = install / 'bin/storage-fixture'
    run(['/usr/bin/gcc', '-O2', '-Wall', '-Wextra', '-Werror', '-x', 'c', '-', '-ldl',
         '-o', str(executable)], input=Path(source).read_bytes())
    registration = runtime('register', '--file', str(executable))
    app_id = registration['id']
    adopted = runtime('storage', 'adopt', '--app-id', app_id, '--install-root', str(install))
    data_root = Path(adopted['binding']['dataRoot'])
    save = data_root / '.local/share/noland-storage-fixture/counter.txt'
    results = []
    for expected_counter in (17, 18):
        job = runtime('launch', '--app-id', app_id)
        log = Path(job['log'])
        deadline = time.monotonic() + 25
        observed = None
        while time.monotonic() < deadline:
            for line in log.read_text(errors='replace').splitlines():
                if line.startswith('{"counter":'):
                    observed = json.loads(line)
                    break
            if observed:
                break
            time.sleep(0.2)
        assert observed and observed['counter'] == expected_counter, log.read_text(errors='replace')
        windows = run(['/usr/bin/xwininfo', '-root', '-tree'])
        assert f'storage fixture counter {expected_counter}' in windows, windows
        assert observed['display'] == descriptor['display'] and observed['home'] == '/home/runtime'
        image = json.loads(Path('/etc/noland-runtime/image.json').read_text())
        assert observed['runtimeImage'] == image['recipeSha256']
        assert int(save.read_text()) == expected_counter
        # Wait for this owned worker to exit before the next invocation.
        while time.monotonic() < deadline:
            path = Path('/proc') / str(job['pid']) / 'stat'
            if not path.exists() or path.read_text().rsplit(') ', 1)[1].split()[0] == 'Z':
                break
            time.sleep(0.2)
        else:
            raise RuntimeError('Qualification worker did not exit within its bound')
        results.append(observed)
    result = {
        'instanceId': expected, 'appId': adopted['binding']['appId'],
        'localRegistrationId': app_id, 'installRoot': str(install),
        'dataRoot': str(data_root), 'launches': results,
        'runtimeChecks': [{'name': c['name'], 'ok': c['ok']} for c in doctor['checks']],
    }
    print(json.dumps(result), flush=True)


if __name__ == '__main__':
    main()
