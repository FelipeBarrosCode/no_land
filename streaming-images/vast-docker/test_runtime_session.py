"""Companion descriptor tests; no accounts/services or remote files touched."""
import importlib.util
import json
from pathlib import Path
from types import SimpleNamespace
import tempfile
import unittest
from unittest.mock import patch

SPEC = importlib.util.spec_from_file_location(
    'startup', Path(__file__).with_name('startup-sunshine-x11.py'))
startup = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(startup)


class RuntimeSessionTests(unittest.TestCase):
    def test_descriptor_matches_managed_session_without_health_secret(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            user = SimpleNamespace(pw_name='noland-stream', pw_uid=996, pw_gid=989)
            meta = {'display': ':194', 'token': 'not-for-the-companion'}
            writes = []

            def write(path, text, gid):
                writes.append(gid)
                path.write_text(text)

            with patch.object(startup, 'ROOT', root), \
                    patch.object(startup, 'write_private', side_effect=write), \
                    patch.object(startup, 'read_private', side_effect=lambda p: p.read_text()):
                startup.ensure_runtime_session_descriptor(user, meta)
                first = (root / 'runtime-session.json').read_bytes()
                startup.ensure_runtime_session_descriptor(user, meta)
                self.assertEqual(first, (root / 'runtime-session.json').read_bytes())
                value = json.loads(first)
                self.assertEqual(value['display'], ':194')
                self.assertEqual(value['xSocket'], '/tmp/.X11-unix/X194')
                self.assertEqual(value['pulseSocket'], str(root / 'session/run/pulse/native'))
                self.assertEqual(value['xdgDataHome'], str(root / 'session/data'))
                self.assertNotIn(meta['token'], first.decode())
                self.assertEqual(writes, [989])
                with self.assertRaisesRegex(startup.Failure, 'runtime_session_conflict'):
                    startup.ensure_runtime_session_descriptor(user, {'display': ':195'})
                self.assertEqual(first, (root / 'runtime-session.json').read_bytes())


if __name__ == '__main__':
    unittest.main()
