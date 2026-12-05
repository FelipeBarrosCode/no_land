"""Private PipeWire configuration/migration tests; no real services or accounts."""
import ast
import base64
import importlib.util
import json
from pathlib import Path
from types import SimpleNamespace
import tempfile
import unittest
from unittest.mock import patch

SPEC = importlib.util.spec_from_file_location('startup', Path(__file__).with_name('startup-sunshine-x11.py'))
startup = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(startup)


class PipeWireTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.root_patch = patch.object(startup, 'ROOT', self.root)
        self.root_patch.start()
        self.addCleanup(self.root_patch.stop)

    def test_private_configs_keep_kvm_clock_with_docker_quantum_floor(self):
        with patch.object(startup, 'read_private', return_value='wireplumber.profiles = { }\n'):
            files = startup.pipewire_files()
        core, pulse, policy = (files[name] for name in ('pipewire.conf', 'pipewire-pulse.conf', 'wireplumber.conf'))
        for key, value in [('rate', 48000), ('quantum', 512), ('min-quantum', 512),
                           ('max-quantum', 1024), ('quantum-limit', 8192)]:
            self.assertIn(f'default.clock.{key} = {value}', core)
            kvm = (Path(__file__).resolve().parents[2] / 'src-tauri/src/services/sunshine.rs').read_text()
            kvm_value = 128 if key == "min-quantum" else 256 if key == "quantum" else value
            self.assertIn(f'default.clock.{key} = {kvm_value}', kvm)
        self.assertIn(str(self.root / 'session/run/pulse/native'), pulse)
        self.assertNotIn('tcp:', pulse)
        for key in ('pulse.min.req', 'pulse.min.frag', 'pulse.min.quantum'):
            self.assertIn(f'{key} = 512/48000', pulse)
        for feature in ('hardware.audio', 'hardware.bluetooth', 'hardware.video-capture',
                        'monitor.alsa', 'monitor.bluez', 'monitor.v4l2'):
            self.assertIn(feature + ' = disabled', policy)
        self.assertIn('linking.follow-default-target = true', policy)
        self.assertIn('node.stream.restore-target = false', policy)
        self.assertNotIn('vm.overrides', core + pulse)

    def test_recognized_quantum_upgrade_preserves_original_and_is_idempotent(self):
        user = SimpleNamespace(pw_gid=4242)
        current = 'default.clock.min-quantum = 512\n'
        legacy = current.replace('512', '128')
        (self.root / 'pipewire.conf').write_text(legacy)
        files = {'pipewire.conf': current, 'pipewire-pulse.conf': 'pulse\n'}
        with patch.object(startup, 'read_private', side_effect=self.read_fixture), \
                patch.object(startup, 'pipewire_files', return_value=files), \
                patch.object(startup.os, 'fchown'):
            startup.ensure_pipewire_files(user)
            startup.ensure_pipewire_files(user)
        self.assertEqual((self.root / 'pipewire.conf').read_text(), current)
        self.assertEqual((self.root / 'pipewire.conf.quantum128.bak').read_text(), legacy)

    def test_unknown_audio_edit_blocks_quantum_upgrade_before_writes(self):
        user = SimpleNamespace(pw_gid=4242)
        legacy = 'default.clock.min-quantum = 128\n'
        (self.root / 'pipewire.conf').write_text(legacy)
        (self.root / 'pipewire-pulse.conf').write_text('unrecognized user edit')
        files = {'pipewire.conf': legacy.replace('128', '512'), 'pipewire-pulse.conf': 'pulse\n'}
        with patch.object(startup, 'read_private', side_effect=self.read_fixture), \
                patch.object(startup, 'pipewire_files', return_value=files), \
                patch.object(startup, 'replace_private') as replace, \
                patch.object(startup, 'write_private') as write:
            with self.assertRaisesRegex(startup.Failure, 'audio_configuration_changed'):
                startup.ensure_pipewire_files(user)
        replace.assert_not_called()
        write.assert_not_called()
        self.assertEqual((self.root / 'pipewire.conf').read_text(), legacy)

    def test_capture_minimum_upgrade_preserves_legacy_and_is_idempotent(self):
        user = SimpleNamespace(pw_gid=4242)
        with patch.object(startup, 'read_private', return_value='wireplumber.profiles = { }\n'):
            files = startup.pipewire_files()
        current = files['pipewire-pulse.conf']
        legacy = current.replace('512/48000', '256/48000')
        for key in ('pulse.min.req', 'pulse.min.frag', 'pulse.min.quantum'):
            legacy = legacy.replace(f'{key} = 256/48000', f'{key} = 128/48000')
        for name, content in files.items():
            (self.root / name).write_text(legacy if name == 'pipewire-pulse.conf' else content)
        with patch.object(startup, 'read_private', side_effect=self.read_fixture), \
                patch.object(startup, 'pipewire_files', return_value=files), \
                patch.object(startup.os, 'fchown'):
            startup.ensure_pipewire_files(user)
            startup.ensure_pipewire_files(user)
        self.assertEqual((self.root / 'pipewire-pulse.conf').read_text(), current)
        self.assertEqual((self.root / 'pipewire-pulse.conf.minimum128.bak').read_text(), legacy)

    def test_aligned_256_graph_and_capture_upgrade_together(self):
        user = SimpleNamespace(pw_gid=4242)
        with patch.object(startup, 'read_private', return_value='wireplumber.profiles = { }\n'):
            files = startup.pipewire_files()
        for name, content in files.items():
            legacy = content.replace(' = 512\n', ' = 256\n').replace('512/48000', '256/48000')
            (self.root / name).write_text(legacy)
        with patch.object(startup, 'read_private', side_effect=self.read_fixture), \
                patch.object(startup, 'pipewire_files', return_value=files), \
                patch.object(startup.os, 'fchown'):
            startup.ensure_pipewire_files(user)
            startup.validate_pipewire_files()
        self.assertTrue((self.root / 'pipewire.conf.quantum256.bak').exists())
        self.assertTrue((self.root / 'pipewire-pulse.conf.minimum256.bak').exists())

    def test_unsupported_wireplumber_policy_is_rejected(self):
        with patch.object(startup, 'read_private', return_value='# old policy format\n'):
            with self.assertRaisesRegex(startup.Failure, 'pipewire_policy_unsupported'):
                startup.pipewire_files()

    def test_worker_uses_pipewire_not_pulseaudio_or_provider_systemd(self):
        compile(startup.WORKER, 'worker.py', 'exec')
        self.assertIn("spawn(['pulseaudio'", startup.PULSE_WORKER)
        self.assertNotIn("spawn(['pulseaudio'", startup.WORKER)
        for binary in ('/usr/bin/pipewire', '/usr/bin/pipewire-pulse', '/usr/bin/wireplumber'):
            self.assertIn(binary, startup.WORKER)
        self.assertIn("'--profile=noland'", startup.WORKER)
        self.assertNotIn('systemctl', startup.WORKER)
        self.assertNotIn('audio_sink', startup.fixed_config())
        self.assertNotIn('virtual_sink', startup.fixed_config())
        self.assertIn('audio_sink = \nvirtual_sink = \n', startup.fixed_config(blank_audio=True))
        self.assertIn('audio_sink = noland\n', startup.fixed_config(legacy_audio=True))

    def fixture(self):
        user = SimpleNamespace(pw_uid=4242, pw_gid=4242, pw_name='noland-stream',
                               pw_dir=str(self.root / 'session'))
        config = startup.shared_config(base64.b64encode(b'sunshine_name = Test').decode())
        hw = {'gpu_bus_id': 'PCI:1:0:0', 'driver_version': '580.1',
              'edid': base64.b64encode(bytes(128)).decode(), 'modules': {}}
        meta = {'uid': user.pw_uid, 'gid': user.pw_gid, 'display': ':190',
                'token': 'a' * 64, 'backend': 'nvidia-xorg-nvfbc', 'desktop': 'plasma-x11',
                'gpu_bus_id': hw['gpu_bus_id'],
                'digest': startup.runtime_digest(config, hw, startup.PULSE_WORKER)}
        files = {'worker.py': startup.PULSE_WORKER, 'manifest.json': json.dumps(meta),
                 'sunshine.conf': config + startup.fixed_config(legacy_audio=True),
                 'supervisord.conf': startup.supervisor_config(self.root),
                 'xorg-worker.py': startup.XORG_WORKER, 'xorg.conf': startup.xorg_config(hw),
                 'Xauthority': 'existing-cookie', 'session/credentials/cakey.pem': 'existing-key',
                 'session/sunshine-state.json': 'existing-pairing'}
        for name, content in files.items():
            path = self.root / name
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text(content)
        (self.root / 'monitor.edid').write_bytes(bytes(128))
        (self.root / 'control').mkdir()
        (self.root / 'control/supervisor.sock').touch()
        return user, config, hw, meta, files

    def read_fixture(self, path, binary=False):
        return path.read_bytes() if binary else path.read_text()

    def test_exact_legacy_migration_stops_only_managed_desktop_and_preserves_pairing(self):
        user, config, hw, meta, files = self.fixture()
        with patch.object(startup, 'validate_privileged_paths'), \
                patch.object(startup, 'read_private', side_effect=self.read_fixture), \
                patch.object(startup, 'pipewire_files', return_value={'pipewire.conf': 'fixed config'}), \
                patch.object(startup.os, 'fchown'), \
                patch.object(startup.subprocess, 'run', return_value=SimpleNamespace(stdout=b'desktop RUNNING pid 123')), \
                patch.object(startup, 'command') as command:
            startup.migrate_pipewire(config, hw, user, meta)
        command.assert_called_once()
        self.assertEqual(command.call_args.args[0][-2:], ['stop', 'desktop'])
        self.assertEqual(meta['audio_backend'], 'pipewire')
        self.assertNotEqual(meta['token'], 'a' * 64)
        self.assertEqual((self.root / 'worker.py').read_text(), startup.WORKER)
        self.assertEqual((self.root / 'sunshine.conf').read_text(), config + startup.fixed_config())
        for name in ('worker.py', 'manifest.json', 'sunshine.conf'):
            self.assertEqual((self.root / (name + '.pulse.bak')).read_text(), files[name])
        for name in ('Xauthority', 'session/credentials/cakey.pem', 'session/sunshine-state.json'):
            self.assertEqual((self.root / name).read_text(), files[name])
        self.assertEqual((self.root / 'monitor.edid').read_bytes(), bytes(128))

    def test_unknown_worker_is_rejected_before_service_stop_or_config_writes(self):
        user, config, hw, meta, files = self.fixture()
        (self.root / 'worker.py').write_text('unrecognized user changes')
        with patch.object(startup, 'validate_privileged_paths'), \
                patch.object(startup, 'read_private', side_effect=self.read_fixture), \
                patch.object(startup, 'ensure_pipewire_files') as configure, \
                patch.object(startup, 'command') as command:
            with self.assertRaisesRegex(startup.Failure, 'audio_migration_conflict'):
                startup.migrate_pipewire(config, hw, user, meta)
        configure.assert_not_called()
        command.assert_not_called()

    def test_audio_health_rejects_standalone_pulseaudio(self):
        tree = ast.parse(startup.WORKER)
        health = next(node for node in tree.body if isinstance(node, ast.FunctionDef) and node.name == 'audio_health')
        def run(args):
            value = {'server_name': 'PulseAudio (on PipeWire 1.0.7)', 'default_sink_name': 'noland'} if 'info' in args else [{'name': 'noland'}]
            return SimpleNamespace(stdout=json.dumps(value).encode())
        namespace = {'json': json, 'run': run}
        exec(compile(ast.Module(body=[health], type_ignores=[]), 'audio-test', 'exec'), namespace)
        namespace['audio_health']()
        namespace['run'] = lambda args: SimpleNamespace(stdout=b'{"server_name":"pulseaudio"}')
        with self.assertRaisesRegex(RuntimeError, 'PipeWire'):
            namespace['audio_health']()


if __name__ == '__main__':
    unittest.main()
