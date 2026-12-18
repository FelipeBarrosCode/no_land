"""Launcher discovery regressions; no remote services, accounts or permissions changed."""
import contextlib
import hashlib
import importlib.util
import os
from pathlib import Path
from types import SimpleNamespace
import tempfile
import unittest
from unittest.mock import Mock, patch

SPEC = importlib.util.spec_from_file_location('startup', Path(__file__).with_name('startup-sunshine-x11.py'))
startup = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(startup)


class LauncherSourceTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.helper = {'__name__': 'isolated_launcher_test'}
        exec(compile(startup.MANAGED_APP_RUNTIME, 'managed-app-runtime.py', 'exec'), self.helper)
        self.home = self.root / 'session'
        self.helper['HOME'] = self.home
        self.system = self.root / 'system'
        self.system.mkdir()
        (self.system / 'safe.desktop').write_text(
            '[Desktop Entry]\nType=Application\nName=Safe app\nExec=/usr/bin/safe-app\n')

    def test_standalone_helper_resolves_manifest_account_and_rejects_wrong_uid(self):
        for manifest, expected in [(b'{"user":"cloud-user"}', 'cloud-user'),
                                   (b'{}', 'noland-stream'), (b'{"user":"bad/name"}', None)]:
            lookup = Mock(return_value=SimpleNamespace(pw_uid=4242, pw_gid=4242))
            with self.subTest(manifest=manifest), patch.dict(
                    self.helper, directory=lambda path: contextlib.nullcontext(1),
                    read=Mock(side_effect=[manifest, b'cookie']),
                    pwd=SimpleNamespace(getpwnam=lookup), os=SimpleNamespace(getuid=lambda: 4243)):
                with self.assertRaisesRegex(ValueError, 'account_changed'):
                    self.helper['environment']()
                if expected:
                    lookup.assert_called_once_with(expected)
                else:
                    lookup.assert_not_called()

    def run_refresh(self, rejected, personal_failure=None):
        visited = []
        real_read = self.helper['read']

        @contextlib.contextmanager
        def directory(path, create=False):
            path = Path(path)
            visited.append(path)
            if path == Path('/usr/local/share/applications'):
                raise rejected
            if path == self.home / '.local/share/applications' and personal_failure:
                raise personal_failure
            target = self.system if path == Path('/usr/share/applications') else path
            if create:
                target.mkdir(parents=True, exist_ok=True)
            fd = os.open(target, os.O_RDONLY | os.O_DIRECTORY)
            try:
                yield fd
            finally:
                os.close(fd)

        # Fixtures belong to the test user, not the real system's root account.
        def read(fd, name, owner, limit=262144):
            return real_read(fd, name, os.getuid(), limit)

        self.helper.update(directory=directory, read=read)
        with patch.object(self.helper['signal'], 'alarm'), \
                patch.object(self.helper['os'], 'access', return_value=False):
            counts = self.helper['refresh']()
        return counts, visited

    def test_unsafe_optional_system_sources_are_skipped_without_chmod(self):
        for failure in (ValueError('unsafe_path'), PermissionError('denied'),
                        OSError('not a directory')):
            with self.subTest(failure=type(failure).__name__):
                with patch.object(os, 'chmod') as chmod:
                    counts, visited = self.run_refresh(failure)
                chmod.assert_not_called()
                self.assertEqual(counts['unsupported'], 1)
                self.assertIn(Path('/usr/share/applications'), visited)
                output = self.home / 'data/applications/safe.desktop'
                self.assertIn('PRoot compatibility', output.read_text())
                self.assertIn('managed-app-runtime.py exec -- /usr/bin/safe-app', output.read_text())
                self.assertTrue((self.home / 'config/autostart/noland-app-overlays.desktop').is_file())

    def test_missing_optional_system_source_still_works(self):
        counts, _ = self.run_refresh(FileNotFoundError('absent'))
        self.assertEqual(counts['created'], 1)
        self.assertEqual(counts['unsupported'], 0)

    def test_unsafe_personal_launcher_source_still_fails_closed(self):
        with self.assertRaisesRegex(ValueError, 'unsafe_path'):
            self.run_refresh(ValueError('unsafe_path'), ValueError('unsafe_path'))

    def test_unsafe_managed_destination_still_fails_closed(self):
        self.helper['directory'] = Mock(side_effect=ValueError('unsafe_path'))
        with self.assertRaisesRegex(ValueError, 'unsafe_path'):
            self.helper['refresh']()

    def test_default_file_handler_has_no_kde_direct_execution_mime_parent(self):
        self.run_refresh(FileNotFoundError('absent'))
        run = Mock(return_value=True)
        self.helper['bounded'] = run
        self.helper['configure_file_launch']({})
        mime = (self.home / 'data/mime/packages/noland-linux-app.xml').read_text()
        launcher = (self.home / 'data/applications/noland-proot-open-file.desktop').read_text()
        self.assertNotIn('sub-class-of', mime)
        self.assertIn('open-file %f', launcher)
        self.assertIn('MimeType=application/x-noland-linux-app;', launcher)
        run.assert_any_call(['/usr/bin/xdg-mime', 'default', 'noland-proot-open-file.desktop',
                             'application/x-noland-linux-app'], {}, 8)

    def test_downloads_launch_as_literal_local_paths_through_proot(self):
        self.run_refresh(FileNotFoundError('absent'))
        execute = Mock()
        confirm = Mock(return_value=True)
        self.helper['file_launch_dialog'] = confirm
        for arch, machine, suffix in (('x86_64', b'\x3e\x00', ''), ('aarch64', b'\xb7\x00', '.AppImage')):
            with self.subTest(arch=arch):
                self.helper['ARCH'] = arch
                path = self.home / f'Download; sample{suffix}'
                header = bytearray(64)
                header[:7] = b'\x7fELF\x02\x01\x01'
                header[16:18] = b'\x03\x00'
                header[18:20] = machine
                header[24] = 1
                if suffix:
                    header[8:11] = b'AI\x02'
                path.write_bytes(header)
                path.chmod(0o600)
                env = {}
                with patch.object(os, 'execve', execute):
                    self.helper['open_linux_file'](str(path), env)
                execute.assert_called_with(self.helper['PROOT'],
                    [self.helper['PROOT'], '-r', '/', '-w', str(self.home), str(path)], env)
                self.assertEqual(env.get('APPIMAGE_EXTRACT_AND_RUN'), '1' if suffix else None)
                self.assertEqual(path.stat().st_mode & 0o777, 0o700)
        self.assertEqual(confirm.call_count, 2)

    def test_file_handler_rejects_mismatched_arch_and_respects_cancel(self):
        self.run_refresh(FileNotFoundError('absent'))
        self.helper['ARCH'] = 'x86_64'
        confirm = Mock(return_value=False)
        self.helper['file_launch_dialog'] = confirm
        path = self.home / 'download'
        header = bytearray(64)
        header[:7] = b'\x7fELF\x02\x01\x01'
        header[16:20] = b'\x02\x00\xb7\x00'
        header[24] = 1
        path.write_bytes(header)
        path.chmod(0o600)
        with patch.object(os, 'execve') as execute:
            with self.assertRaisesRegex(ValueError, 'built for this cloud PC'):
                self.helper['open_linux_file'](str(path), {})
            confirm.assert_not_called()
            header[18:20] = b'\x3e\x00'
            path.write_bytes(header)
            self.assertEqual(self.helper['open_linux_file'](str(path), {}), 0)
            confirm.assert_called_once()
            self.assertEqual(path.stat().st_mode & 0o777, 0o600)
            execute.assert_not_called()

    def test_previous_generations_upgrade_and_unknown_edits_are_preserved(self):
        previous = {
            'undefined USER': '5183cbfae83b490b8de7b4bf38614b71bf59247cb84d6efb9b7f6e1b244a47eb',
            'fixed username': '9105e9105e016d9179b2b5a7c7aa038328617a40c742314adbc6cb06becb5ace',
            'previous generation': 'b6fede4b9cc222433e17cb26cece5bd12a4e13759b6f2ef095bc748ddf32b9b0',
            'last release': 'ea7375f5d0bb5416da0b11d4aa8fbac5dab2d453224ae880a27da6a01a3d4458',
        }
        real_hash = hashlib.sha256

        def installed_hash(data):
            digest = previous.get(data.decode())
            return SimpleNamespace(hexdigest=lambda: digest) if digest else real_hash(data)

        path = self.root / 'managed-app-runtime.py'
        path.write_text('fixture')
        user = SimpleNamespace(pw_uid=4242, pw_gid=4242)
        real_lstat = Path.lstat

        def root_owned(path):
            info = real_lstat(path)
            return SimpleNamespace(st_mode=info.st_mode, st_uid=0)

        for installed in (*previous, startup.MANAGED_APP_RUNTIME, 'unknown edit'):
            with self.subTest(installed=installed[:30]), \
                    patch.object(startup, 'ROOT', self.root), \
                    patch.object(startup, 'read_private', return_value=installed), \
                    patch.object(startup, 'replace_private') as replace, \
                    patch.object(startup.os, 'chown'), \
                    patch.object(startup.os, 'killpg'), \
                    patch.object(Path, 'lstat', autospec=True, side_effect=root_owned), \
                    patch.object(startup, 'session_env', return_value={}), \
                    patch.object(startup.hashlib, 'sha256', side_effect=installed_hash), \
                    patch.object(startup.subprocess, 'Popen') as popen, \
                    patch.object(startup, 'command') as command:
                popen.return_value.wait.return_value = 0
                if installed == 'unknown edit':
                    with self.assertRaisesRegex(startup.Failure, 'app_runtime_conflict'):
                        startup.install_chrome_launcher(user, {})
                    popen.assert_not_called()
                else:
                    startup.install_chrome_launcher(user, {})
                    command.assert_called_once()
                if installed in previous:
                    replace.assert_called_once_with(path, startup.MANAGED_APP_RUNTIME, user.pw_gid)
                else:
                    replace.assert_not_called()


if __name__ == '__main__':
    unittest.main()
