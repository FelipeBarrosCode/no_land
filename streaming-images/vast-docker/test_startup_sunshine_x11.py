"""Isolated tests: no accounts, services, display, network or rental mutation."""
import ast
import base64
import importlib.util
import json
import os
import re
from pathlib import Path
from types import SimpleNamespace
import tempfile
import unittest
from unittest.mock import Mock, patch

SPEC = importlib.util.spec_from_file_location('startup', Path(__file__).with_name('startup-sunshine-x11.py'))
startup = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(startup)


def encoded(text):
    return base64.b64encode(text.encode()).decode()


class StartupTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.patch = patch.object(startup, 'ROOT', self.root)
        self.patch.start()
        self.addCleanup(self.patch.stop)

    def test_sunshine_overrides_round_trip_and_keep_provisioning_identity(self):
        base = startup.shared_config(encoded('nvenc_preset = 3\nfec_percentage = 25'))
        patch_values = startup.sunshine_settings_patch({'nvenc_preset': 5, 'fec_percentage': '0'})
        changed = startup.render_sunshine_settings(base, patch_values)
        self.assertEqual(startup.split_sunshine_settings(changed), (base, patch_values))
        self.assertEqual(startup.render_sunshine_settings(base, {}), base)
        self.assertEqual(startup.render_sunshine_settings(base, {'nvenc_preset': '3'}), base)
        for forbidden in ({'bind_address': '0.0.0.0'}, {'nvenc_preset': True},
                          {'nvenc_preset': '2\nbind_address = 0.0.0.0'},
                          {'fec_percentage': 101}):
            with self.assertRaisesRegex(startup.Failure, 'invalid_sunshine_settings'):
                startup.sunshine_settings_patch(forbidden)
        with self.assertRaisesRegex(startup.Failure, 'configuration_changed'):
            startup.split_sunshine_settings(changed.replace('"3"', '"3","port":"47989"'))

    def test_sunshine_settings_failed_verification_restores_original_config(self):
        original = startup.shared_config(encoded('nvenc_preset = 3\nfec_percentage = 25'))
        original += startup.fixed_config()
        path = self.root / 'sunshine.conf'
        path.write_text(original)
        user = SimpleNamespace(pw_gid=4242)
        with patch.object(startup, 'read_private', side_effect=lambda value: value.read_text()), \
             patch.object(startup, 'replace_private', side_effect=lambda target, value, _: target.write_text(value)), \
             patch.object(startup, 'control_supervisor', return_value=(['supervisorctl'], {}, {})), \
             patch.object(startup, 'control_health', return_value=123), \
             patch.object(startup, 'control_restore_selection'), \
             patch.object(startup, 'control_idle'), \
             patch.object(startup, 'command') as command, \
             patch.object(startup, 'sunshine_api_settings', return_value={'nvenc_preset': '3', 'fec_percentage': '25'}):
            with self.assertRaisesRegex(startup.Failure, 'sunshine_settings_rolled_back'):
                startup.control_sunshine_settings('sunshine-save', {'settings': {'nvenc_preset': 5}}, user, {})
        self.assertEqual(path.read_text(), original)
        self.assertEqual(command.call_count, 2)

    def test_sunshine_settings_api_reads_only_the_loopback_allowlist(self):
        with patch('http.client.HTTPSConnection') as https:
            connection = https.return_value
            response = connection.getresponse.return_value
            response.status = 200
            response.read.return_value = b'{"status":true,"nvenc_preset":"3","fec_percentage":"25","secret":"not returned"}'
            actual = startup.sunshine_api_settings({'username': 'fixture', 'password': 'password'})
            self.assertEqual(actual, {'nvenc_preset': '3', 'fec_percentage': '25'})
            self.assertEqual(https.call_args.args, ('127.0.0.1', 47990))
            self.assertEqual(connection.request.call_args.args, ('GET', '/api/config'))
            self.assertEqual(connection.request.call_args.kwargs['headers']['Authorization'],
                             'Basic ' + encoded('fixture:password'))
            response.status = 401
            with self.assertRaisesRegex(startup.Failure, 'sunshine_auth'):
                startup.sunshine_api_settings({'username': 'fixture', 'password': 'wrong'})

    def nvidia_xfce_fixture(self):
        config = startup.shared_config(encoded('sunshine_name = Existing rental\nfec_percentage = 25'))
        hw = {'gpu_bus_id': 'PCI:1:0:0', 'driver_version': '580.1',
              'edid': base64.b64encode(bytes(128)).decode(), 'modules': {}}
        user = SimpleNamespace(pw_uid=4242, pw_gid=4242, pw_name=startup.USER,
                               pw_dir=str(self.root / 'session'))
        meta = {'uid': 4242, 'gid': 4242, 'display': ':190', 'token': 'old-token',
                'backend': 'nvidia-xorg-nvfbc', 'gpu_bus_id': hw['gpu_bus_id'],
                'digest': startup.runtime_digest(config, hw, startup.NVIDIA_XFCE_WORKER)}
        for name, text in {'worker.py': startup.NVIDIA_XFCE_WORKER,
                           'manifest.json': json.dumps(meta),
                           'sunshine.conf': config + startup.fixed_config(),
                           'supervisord.conf': startup.supervisor_config(self.root),
                           'xorg-worker.py': startup.XORG_WORKER,
                           'xorg.conf': startup.xorg_config(hw),
                           'Xauthority': 'existing-cookie', 'pulse.pa': 'existing-pulse',
                           'worker.py.xvfb.bak': 'older-backup',
                           'session/sunshine-state.json': 'existing-pairing',
                           'session/credentials/cakey.pem': 'existing-key'}.items():
            path = self.root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(text)
        (self.root / 'monitor.edid').write_bytes(bytes(128))
        return config, hw, user, meta

    def test_plasma_worker_retains_legacy_generations(self):
        self.assertIn("spawn(['xfce4-session'])", startup.LEGACY_WORKER)
        self.assertIn("spawn(['xfce4-session'])", startup.NVIDIA_XFCE_WORKER)
        self.assertNotIn("spawn(['Xvfb'", startup.NVIDIA_XFCE_WORKER)
        self.assertNotIn("spawn(['xfce4-session'])", startup.WORKER)
        self.assertIn("spawn(['startplasma-x11'])", startup.WORKER)
        self.assertIn("'systemdBoot', 'false'", startup.WORKER)
        self.assertIn("XDG_SESSION_TYPE='x11'", startup.WORKER)
        self.assertIn("'libnvidia-fbc.so.1'", startup.WORKER)
        compile(startup.WORKER, 'worker.py', 'exec')

    def test_explicit_plasma_migration_preserves_state_and_is_idempotent(self):
        config, hw, user, meta = self.nvidia_xfce_fixture()
        before = {p.relative_to(self.root): p.read_bytes() for p in self.root.rglob('*') if p.is_file()}
        def read(path, binary=False):
            return path.read_bytes() if binary else path.read_text()
        with patch.object(startup, 'read_private', side_effect=read), \
                patch.object(startup, 'validate_privileged_paths'), \
                patch.object(startup, 'ensure_pipewire_files', create=True), \
                patch.object(startup.pwd, 'getpwnam', return_value=user), \
                patch.object(startup.os, 'fchown'), \
                patch.object(startup, 'command') as command, \
                patch.object(startup.subprocess, 'run', return_value=SimpleNamespace(
                    stdout=b'desktop RUNNING pid 123, uptime 0:01:00')):
            with self.assertRaisesRegex(startup.Failure, 'plasma_migration_required'):
                startup.provision(config, hw)
            command.assert_not_called()
            _, updated = startup.provision(config, hw, plasma_migration=True)
            self.assertEqual([call.args[0][-2:] for call in command.call_args_list],
                             [[str(self.root / 'supervisord.conf'), 'pid'], ['stop', 'desktop']])
            self.assertEqual(updated['desktop'], 'plasma-x11')
            self.assertNotEqual(updated['token'], meta['token'])
            command.reset_mock()
            self.assertEqual(startup.provision(config, hw, plasma_migration=True)[1], updated)
            command.assert_not_called()
        for name, content in before.items():
            if str(name) in ('worker.py', 'manifest.json'):
                self.assertEqual((self.root / (str(name) + '.xfce.bak')).read_bytes(), content)
            else:
                self.assertEqual((self.root / name).read_bytes(), content)

    def test_plasma_migration_rejects_tampering_and_backup_collisions_before_stop(self):
        config, hw, user, meta = self.nvidia_xfce_fixture()
        def read(path, binary=False):
            return path.read_bytes() if binary else path.read_text()
        for name in ('worker.py', 'sunshine.conf', 'supervisord.conf', 'xorg.conf',
                     'xorg-worker.py', 'manifest.json', 'worker.py.xfce.bak', 'manifest.json.xfce.bak'):
            path = self.root / name
            original = path.read_bytes() if path.exists() else None
            if name == 'manifest.json':
                path.write_text(json.dumps(dict(meta, digest='tampered')))
            else:
                path.write_text('tampered')
            with self.subTest(name=name), patch.object(startup, 'read_private', side_effect=read), \
                    patch.object(startup, 'validate_privileged_paths'), \
                    patch.object(startup.pwd, 'getpwnam', return_value=user), \
                    patch.object(startup, 'command') as command:
                with self.assertRaises(startup.Failure):
                    startup.provision(config, hw, plasma_migration=True)
                command.assert_not_called()
            if original is None:
                path.unlink()
            else:
                path.write_bytes(original)

    def test_plasma_migration_cli_reuses_saved_settings(self):
        with patch.object(startup.sys, 'argv', ['-', 'nonce', '', 'migrate-plasma-start']), \
                patch.object(startup, 'start', return_value='started') as start, \
                patch('builtins.print'):
            self.assertEqual(startup.main(), 0)
        start.assert_called_once_with(None, 'migrate-plasma-start', '', '')

    def test_config_defaults_and_allowlist(self):
        self.assertIn('encoder = nvenc', startup.shared_config(''))
        config = startup.shared_config(encoded('# comment\nencoder = software\nsunshine_name = My desktop'))
        self.assertIn('encoder = software', config)
        for text in ('port = 65535', 'bind_address = 999.1.1.1', 'file_apps = /tmp/apps',
                     'global_prep_cmd = []', 'encoder = nvenc\nencoder = software',
                     'sunshine_name = bad%name', 'capture = arbitrary',
                                          'fec_percentage = 101', 'nvenc_preset = 8', 'minimum_fps_target = 999',
                                          'ping_timeout = 0', 'output_name = $(touch /tmp/bad)',
                                          'csrf_allowed_origins = https://example.com/path',
                                          'csrf_allowed_origins = https://example.com:99999',
                                          'csrf_allowed_origins = https://user:pass@example.com'):
            with self.subTest(text=text), self.assertRaises(startup.Failure):
                startup.shared_config(encoded(text))
        with self.assertRaises(startup.Failure):
            startup.shared_config('!not-base64!')

    def test_full_shared_renderer_config_is_validated_then_overridden(self):
        shared = '''port = 47989
origin_web_ui_allowed = all
csrf_allowed_origins = https://localhost:47990,https://127.0.0.1:47990,https://10.77.0.1:47990
system_tray = disabled
upnp = off
encoder = nvenc
av1_mode = 1
hevc_mode = 0
minimum_fps_target = 60
capture = x11
nvenc_latency_over_power = enabled
nvenc_preset = 3
fec_percentage = 25
output_name = 
ping_timeout = 30000
'''
        source = (Path(__file__).resolve().parents[2] / 'src-tauri/src/services/sunshine.rs').read_text()
        renderer = source.split('pub fn render_config(', 1)[1].split('pub async fn ', 1)[0]
        keys = set(re.findall(r'"([a-z_0-9]+)"\.to_string\(\),', renderer))
        fixture_keys = {line.partition('=')[0].strip() for line in shared.splitlines()}
        self.assertEqual(keys - {'bind_address'}, fixture_keys, 'update fixture when render_config changes')
        app_config = (Path(__file__).resolve().parents[2] / 'src-tauri/src/services/app_config.rs').read_text()
        defaults = app_config.split('sunshine: SunshineDefaults {', 1)[1].split('wireguard:', 1)[0]
        original = dict(line.split(' = ', 1) for line in shared.splitlines())
        for key in ('av1_mode', 'hevc_mode', 'minimum_fps_target', 'nvenc_preset',
                    'fec_percentage', 'ping_timeout', 'port'):
            self.assertEqual(original[key], re.search(rf'\b{key}: ([0-9]+)', defaults).group(1))
        for key in ('encoder', 'nvenc_latency_over_power'):
            self.assertEqual(original[key], re.search(rf'\b{key}: "([^"]+)"', defaults).group(1))
        self.assertIn('bind_address: env::var("NOLAND_SUNSHINE_BIND_ADDRESS").unwrap_or_default()', defaults)
        self.assertIn('"' + original['csrf_allowed_origins'] + '"', defaults)
        result = startup.shared_config(encoded(shared))
        entries = [line.partition(' = ') for line in result.splitlines()]
        values = {key: value for key, _, value in entries}
        self.assertEqual(len(entries), len(values), 'duplicate keys must not reach Sunshine')
        for key, value in startup.SESSION_OVERRIDES.items():
            self.assertEqual(values[key], value)
        for key in fixture_keys - startup.SESSION_OVERRIDES.keys():
            original = dict(line.split(' = ', 1) for line in shared.splitlines())
            self.assertEqual(values[key], original[key])
        self.assertEqual(startup.shared_config(encoded(shared.replace('port = 47989', 'port = 50000'))), result)
        alternate = shared.replace('capture = x11', 'capture = kms').replace('output_name = ', 'output_name = HDMI-0')
        self.assertEqual(startup.shared_config(encoded(alternate + 'bind_address = 0.0.0.0\n')), result)

    def test_default_port_reservations_fail_closed_and_close_sockets(self):
        tree = ast.parse(startup.WORKER)
        function = next(node for node in tree.body if isinstance(node, ast.FunctionDef) and node.name == 'check_ports')
        ports = [47984, 47989, 47990, 48010, 47998, 47999, 48000]
        for conflict in [None] + ports:
            sockets = []
            def make_socket(family, kind):
                sock = Mock()
                sock.bind.side_effect = lambda address: (_ for _ in ()).throw(OSError('occupied')) if address[1] == conflict else None
                sockets.append((kind, sock))
                return sock
            socket_module = SimpleNamespace(AF_INET=2, SOCK_STREAM=1, SOCK_DGRAM=2, socket=make_socket)
            namespace = {'socket': socket_module}
            exec(compile(ast.Module(body=[function], type_ignores=[]), 'worker-test', 'exec'), namespace)
            if conflict is None:
                namespace['check_ports']()
            else:
                with self.assertRaisesRegex(OSError, 'occupied'):
                    namespace['check_ports']()
            for index, (kind, sock) in enumerate(sockets):
                self.assertEqual(kind, 1 if index < 4 else 2)
                sock.bind.assert_called_once_with(('127.0.0.1', ports[index]))
                sock.close.assert_called_once()
                sock.setsockopt.assert_not_called()

    def test_health_requires_fresh_matching_generation(self):
        (self.root / 'session').mkdir()
        health = self.root / 'session/health.json'
        for token, timestamp, pid, expected in (
                ('ours', 99, 123, True), ('other', 99, 123, False),
                ('ours', 80, 123, False), ('ours', 101, 123, False), ('ours', 99, 0, False)):
            health.write_text(json.dumps({'token': token, 'time': timestamp, 'pid': pid}))
            self.assertEqual(startup.healthy({'token': 'ours'}, now=100), expected)

    def test_foreign_files_are_not_overwritten(self):
        foreign = self.root / 'keep-me'
        foreign.write_text('unchanged')
        with self.assertRaisesRegex(startup.Failure, 'incomplete_runtime'):
            startup.provision('')
        self.assertEqual(foreign.read_text(), 'unchanged')

    def provision(self):
        user = SimpleNamespace(pw_uid=4242, pw_gid=4242, pw_name=startup.USER,
                               pw_dir=str(self.root / 'session'))
        with patch.object(startup.pwd, 'getpwnam', side_effect=[KeyError(), user]), \
                patch.object(startup, 'command') as command, patch.object(startup.os, 'chown'), \
                patch.object(startup.os, 'fchown'):
            result = startup.provision(startup.shared_config(''))
        return user, result[1], command

    def test_provision_secure_files_fixed_config_and_idempotence(self):
        user, meta, command = self.provision()
        self.assertEqual(command.call_args_list[0].args[0][0], 'useradd')
        self.assertEqual(command.call_args_list[1].args[0][0], 'xauth')
        for name in ('manifest.json', 'worker.py', 'sunshine.conf', 'Xauthority', 'supervisord.conf'):
            self.assertEqual((self.root / name).stat().st_mode & 0o777, 0o640)
        config = (self.root / 'sunshine.conf').read_text()
        for setting in ('bind_address = 127.0.0.1', 'port = 47989', 'capture = x11',
                        'audio_sink = noland', 'upnp = off'):
            self.assertIn(setting, config)
        self.assertEqual((self.root / 'session/run').stat().st_mode & 0o777, 0o700)
        self.assertEqual(json.loads((self.root / 'apps.json').read_text())['apps'][0]['name'], 'Desktop')
        with patch.object(startup.pwd, 'getpwnam', return_value=user), patch.object(startup, 'command') as cmd:
            self.assertEqual(startup.provision(startup.shared_config(''))[1], meta)
            cmd.assert_not_called()
            with self.assertRaisesRegex(startup.Failure, 'configuration_changed'):
                startup.provision(startup.shared_config(encoded('encoder = software')))

    def test_created_permissions_ignore_ssh_umask_before_manifest_commit(self):
        self.root = self.root / 'opt/noland/runtime'
        real_lstat = Path.lstat
        def root_owned(path):
            info = real_lstat(path)
            return SimpleNamespace(st_mode=info.st_mode, st_uid=0)
        original_write = startup.write_private
        committed = []
        def checked_write(path, content, gid):
            if path.name == 'manifest.json':
                for name in ('worker.py', 'sunshine.conf', 'apps.json', 'pulse.pa',
                             'supervisord.conf', 'Xauthority'):
                    self.assertEqual((self.root / name).stat().st_mode & 0o777, 0o640)
                for name in ('session', 'session/run', 'session/run/pulse', 'session/config',
                             'session/data', 'session/cache', 'session/credentials'):
                    self.assertEqual((self.root / name).stat().st_mode & 0o777, 0o700)
                self.assertEqual(self.root.stat().st_mode & 0o777, 0o750)
                committed.append(True)
            original_write(path, content, gid)
        previous = os.umask(0o077)
        try:
            with patch.object(startup, 'ROOT', self.root):
                with patch.object(Path, 'lstat', autospec=True, side_effect=root_owned):
                    startup.secure_root()
                self.assertEqual(self.root.parent.stat().st_mode & 0o777, 0o755)
                self.assertEqual(self.root.parent.parent.stat().st_mode & 0o777, 0o755)
                with patch.object(startup, 'write_private', side_effect=checked_write):
                    self.provision()
                self.assertEqual((self.root / 'manifest.json').stat().st_mode & 0o777, 0o640)
        finally:
            os.umask(previous)
        self.assertEqual(committed, [True])

    def test_existing_shared_parent_permissions_are_not_loosened(self):
        opt = self.root / 'opt'
        noland = opt / 'noland'
        opt.mkdir(mode=0o755)
        opt.chmod(0o755)
        noland.mkdir(mode=0o700)
        real_lstat = Path.lstat
        def root_owned(path):
            return SimpleNamespace(st_mode=real_lstat(path).st_mode, st_uid=0)
        with patch.object(startup, 'ROOT', noland / 'runtime'), \
                patch.object(Path, 'lstat', autospec=True, side_effect=root_owned):
            with self.assertRaisesRegex(startup.Failure, 'unsafe_runtime_path'):
                startup.secure_root()
            self.assertEqual(noland.stat().st_mode & 0o777, 0o700)
            self.assertFalse((noland / 'runtime').exists())
            noland.chmod(0o711)
            startup.secure_root()
            self.assertEqual(noland.stat().st_mode & 0o777, 0o711)

    def test_failure_marker_retains_nonce_with_exit_one(self):
        for failure in (startup.Failure('unsafe_runtime_path'), OSError('private details')):
            with patch.object(startup.sys, 'argv', ['-', 'caller_nonce']), \
                    patch.object(startup, 'start', side_effect=failure), patch('builtins.print') as output:
                self.assertEqual(startup.main(), 1)
            expected = 'unsafe_runtime_path' if isinstance(failure, startup.Failure) else 'startup_error'
            output.assert_called_once_with(f'NOLAND_SUNSHINE_STARTUP_V1 caller_nonce {expected}', flush=True)

    def test_environment_does_not_inherit_existing_desktop(self):
        user = SimpleNamespace(pw_name='dedicated')
        with patch.dict(os.environ, {'DISPLAY': ':0', 'XAUTHORITY': '/existing/cookie', 'LD_PRELOAD': '/bad'}):
            env = startup.session_env(user, {'display': ':90'})
        self.assertEqual(env['DISPLAY'], ':90')
        self.assertNotIn('LD_PRELOAD', env)
        self.assertEqual(env['XAUTHORITY'], str(self.root / 'Xauthority'))
        self.assertIn('/session/run/pulse/native', env['PULSE_SERVER'])

    def test_supervisor_scoped_and_group_supervised(self):
        config = startup.supervisor_config(self.root)
        for setting in ('autorestart=true', 'stopasgroup=true', 'killasgroup=true',
                        'chmod=0600', '[program:desktop]'):
            self.assertIn(setting, config)
        self.assertNotIn('inet_http_server', config)
        self.assertNotIn('/etc/supervisor', config)

    def test_worker_compiles_and_checks_child_socket_before_http(self):
        tree = ast.parse(startup.WORKER)
        compile(tree, 'worker.py', 'exec')
        # Load just the readiness function, never execute worker startup.
        function = next(node for node in tree.body if isinstance(node, ast.FunctionDef) and node.name == 'server_ready')
        listener = Mock(return_value=False)
        http = Mock()
        namespace = {'alive': Mock(), 'owned_listener': listener, 'http': http}
        exec(compile(ast.Module(body=[function], type_ignores=[]), 'worker-test', 'exec'), namespace)
        self.assertFalse(namespace['server_ready'](SimpleNamespace(pid=987)))
        listener.assert_called_once_with(987)
        http.client.HTTPConnection.assert_not_called()
        listener.return_value = True
        response = http.client.HTTPConnection.return_value.getresponse.return_value
        response.status = 200
        response.read.return_value = b'<hostname>owned</hostname>'
        self.assertTrue(namespace['server_ready'](SimpleNamespace(pid=987)))
        http.client.HTTPConnection.assert_called_once_with('127.0.0.1', 47989, timeout=1)

    def test_listener_requires_exact_pid_inode_loopback_and_port(self):
        tree = ast.parse(startup.WORKER)
        function = next(node for node in tree.body if isinstance(node, ast.FunctionDef) and node.name == 'owned_listener')
        fd = Mock()
        fd.iterdir.return_value = ['fd1']
        table = Mock()
        path = Mock(side_effect=lambda *args: table if args == ('/proc/net/tcp',) else fd)
        namespace = {'Path': path, 'os': SimpleNamespace(readlink=lambda _: 'socket:[123]')}
        exec(compile(ast.Module(body=[function], type_ignores=[]), 'worker-test', 'exec'), namespace)
        for address, inode, expected in ((f'0100007F:{47989:04X}', '123', True),
                                         (f'00000000:{47989:04X}', '123', False),
                                         (f'0100007F:{47989:04X}', '456', False),
                                         (f'0100007F:{48121:04X}', '123', False)):
            table.read_text.return_value = f'header\n0: {address} 00000000:0000 0A 0 0 0 0 0 {inode}\n'
            self.assertEqual(namespace['owned_listener'](987), expected)

    def test_start_reuses_supervisor_without_stopping_or_relaunching(self):
        user = SimpleNamespace(pw_uid=4242, pw_gid=4242, pw_name='dedicated')
        meta = {'display': ':90', 'token': 'ours'}
        with patch.object(startup.os, 'geteuid', return_value=0), \
                patch.object(startup.Path, 'is_file', return_value=True), \
                patch.object(startup.os, 'access', return_value=True), \
                patch.object(startup.shutil, 'which', return_value='/tool'), \
                patch.object(startup, 'secure_root'), \
                patch.object(startup, 'provision', return_value=(user, meta)), \
                patch.object(startup, 'healthy', return_value=True), \
                patch.object(startup, 'command', side_effect=[
                    SimpleNamespace(stdout=b'123'),
                    SimpleNamespace(stdout=b'desktop RUNNING pid 456, uptime 1:00:00')]) as cmd:
            self.assertEqual(startup.start(''), 'started')
        self.assertEqual(len(cmd.call_args_list), 2)
        for call in cmd.call_args_list:
            self.assertEqual(call.args[0][0], 'supervisorctl')
            self.assertEqual(call.kwargs['user'], 4242)
            self.assertEqual(call.kwargs['extra_groups'], [])
        self.assertEqual(cmd.call_args_list[1].args[0][-2:], ['status', 'desktop'])

    def test_configure_validates_locks_and_provisions_without_services(self):
        user = SimpleNamespace(pw_uid=4242, pw_gid=4242, pw_name='dedicated')
        events = []
        with patch.object(startup.os, 'geteuid', return_value=0), \
                patch.object(startup.Path, 'is_file', return_value=True), \
                patch.object(startup.os, 'access', return_value=True), \
                patch.object(startup.shutil, 'which', return_value='/tool') as which, \
                patch.object(startup, 'secure_root', side_effect=lambda: events.append('secure')), \
                patch.object(startup.fcntl, 'flock', side_effect=lambda *args: events.append('lock')), \
                patch.object(startup, 'provision', side_effect=lambda config: (
                    events.append('provision') or (user, {}))) as provision, \
                patch.object(startup, 'command') as command, \
                patch.object(startup, 'healthy') as healthy:
            self.assertEqual(startup.start('config', 'configure'), 'started')
        self.assertEqual(events, ['secure', 'lock', 'provision'])
        self.assertEqual(which.call_count, len(startup.TOOLS))
        provision.assert_called_once_with('config')
        command.assert_not_called()
        healthy.assert_not_called()

    def test_phase_dispatch_and_legacy_default(self):
        config = encoded('encoder = software')
        for extra, phase in (([], 'start'), ([config], 'start'),
                             ([config, 'configure'], 'configure'), ([config, 'start'], 'start')):
            with self.subTest(extra=extra), \
                    patch.object(startup.sys, 'argv', ['-', 'nonce'] + extra), \
                    patch.object(startup, 'start', return_value='started') as start, \
                    patch('builtins.print') as output:
                self.assertEqual(startup.main(), 0)
                start.assert_called_once_with(
                    startup.shared_config(config if extra else ''), phase, '', ''
                )
                output.assert_called_once_with('NOLAND_SUNSHINE_STARTUP_V1 nonce started', flush=True)

    def test_invalid_phase_and_extra_arguments_fail_without_dispatch(self):
        for extra in (['', 'invalid'], ['', 'configure', '', '', 'user', 'extra']):
            with self.subTest(extra=extra), \
                    patch.object(startup.sys, 'argv', ['-', 'nonce'] + extra), \
                    patch.object(startup, 'start') as start, patch('builtins.print') as output:
                self.assertEqual(startup.main(), 1)
                start.assert_not_called()
                output.assert_called_once_with('NOLAND_SUNSHINE_STARTUP_V1 nonce invalid_arguments', flush=True)
        with patch.object(
                startup.sys, 'argv',
                ['-', 'nonce', '', 'configure', '', '', 'profile_user']), \
                patch.object(startup, 'start', return_value='started') as start, \
                patch('builtins.print'):
            self.assertEqual(startup.main(), 0)
            self.assertEqual(startup.USER, 'profile_user')
            start.assert_called_once_with(startup.shared_config(''), 'configure', '', '')
        with patch.object(startup, 'secure_root') as secure:
            with self.assertRaisesRegex(startup.Failure, 'invalid_arguments'):
                startup.start('', 'invalid')
            secure.assert_not_called()

    def test_invalid_nonce_is_not_reflected(self):
        with patch.object(startup.sys, 'argv', ['-', 'bad\nnonce']), patch('builtins.print') as output:
            self.assertEqual(startup.main(), 1)
        output.assert_called_once_with('NOLAND_SUNSHINE_STARTUP_V1 invalid invalid_nonce', flush=True)

    def test_scope_failure_never_provisions(self):
        with patch.object(startup.os, 'geteuid', return_value=1001), patch.object(startup, 'provision') as provision:
            self.assertEqual(startup.start(''), 'invalid_scope')
        provision.assert_not_called()


if __name__ == '__main__':
    unittest.main()
