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

    def test_previous_generation_is_exact_and_unknown_edits_are_not_migrated(self):
        self.assertEqual(hashlib.sha256(startup.PREVIOUS_MANAGED_APP_RUNTIME.encode()).hexdigest(),
                         'b6fede4b9cc222433e17cb26cece5bd12a4e13759b6f2ef095bc748ddf32b9b0')
        path = self.root / 'managed-app-runtime.py'
        path.write_text('fixture')
        user = SimpleNamespace(pw_uid=4242, pw_gid=4242)
        real_lstat = Path.lstat

        def root_owned(path):
            info = real_lstat(path)
            return SimpleNamespace(st_mode=info.st_mode, st_uid=0)

        for installed in (startup.PREVIOUS_MANAGED_APP_RUNTIME, startup.MANAGED_APP_RUNTIME, 'unknown edit'):
            with self.subTest(installed=installed[:30]), \
                    patch.object(startup, 'ROOT', self.root), \
                    patch.object(startup, 'read_private', return_value=installed), \
                    patch.object(startup, 'replace_private') as replace, \
                    patch.object(startup.os, 'chown'), \
                    patch.object(startup.os, 'killpg'), \
                    patch.object(Path, 'lstat', autospec=True, side_effect=root_owned), \
                    patch.object(startup, 'session_env', return_value={}), \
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
                if installed == startup.PREVIOUS_MANAGED_APP_RUNTIME:
                    replace.assert_called_once_with(path, startup.MANAGED_APP_RUNTIME, user.pw_gid)
                else:
                    replace.assert_not_called()


if __name__ == '__main__':
    unittest.main()
