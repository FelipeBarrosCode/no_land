"""Exercise upload/install separation using isolated files and command shims."""
import hashlib
import io
import os
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import unittest

SOURCE = Path(__file__).with_name('install-streaming-artifact.sh').read_text()


class ArtifactUploadTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.bin = self.root / 'bin'
        self.bin.mkdir()
        self.nonce = 'a' * 32
        self.work = self.root / ('upload.' + self.nonce)
        self.data = b'precompiled package fixture'
        self.digest = hashlib.sha256(self.data).hexdigest()
        self.trace = self.root / 'commands'
        # Only scope/ownership are simulated; real shell, files, byte counts,
        # permissions, hardlinks, hashes and cleanup are exercised on macOS too.
        self.script = SOURCE.replace(
            '[ -f /.dockerenv ] || [ -f /run/.containerenv ] || fail not_container', ':')
        self.script = self.script.replace('work=/tmp/noland-stream-install.$nonce',
                                          'work=' + str(self.root) + '/upload.$nonce')
        self.installed = self.root / 'installed-relay'
        self.script = self.script.replace('target=/opt/noland/docker-relay/noland-docker-relay',
                                          'target=' + str(self.installed))
        self.script = self.script.replace('parents="/opt /opt/noland /opt/noland/docker-relay"',
                                          'parents="' + str(self.root) + '"')
        self.sunshine = self.root / 'installed-sunshine'
        self.script = self.script.replace('target=/opt/noland/sunshine-x11/bin/sunshine',
                                          'target=' + str(self.sunshine))
        self.script = self.script.replace('parents="/opt /opt/noland /opt/noland/sunshine-x11 /opt/noland/sunshine-x11/bin"',
                                          'parents="' + str(self.root) + '"')
        self.script = self.script.replace('expected=591d0ef5c1a4333e5ebca13bda6200c983e96857979411abe9d2b4f3496066ea',
                                          'expected=' + self.digest)
        self.script = self.script.replace('768dbe41b0df63aedcec9d6501d039bb6863d6eab5ffeb6bf0f678f30dc25f39', self.digest)
        self.shim('id', "print('0')")
        self.shim('stat', """
import os, sys
s = os.stat(sys.argv[-1], follow_symlinks=False)
print(sys.argv[2].replace('%u', '0').replace('%a', oct(s.st_mode & 0o777)[2:]).replace('%h', str(s.st_nlink)))
""")
        self.shim('timeout', """
import os, sys
args = sys.argv[1:]
if args[0].startswith('--kill-after='): args.pop(0)
args.pop(0)
os.execvp(args[0], args)
""")
        self.shim('sha256sum', """
import hashlib, pathlib, sys
digest, name = sys.stdin.read().strip().split(None, 1)
sys.exit(0 if hashlib.sha256(pathlib.Path(name).read_bytes()).hexdigest() == digest else 1)
""")
        self.shim('dpkg-deb', """
import os, pathlib
with pathlib.Path(os.environ['TRACE']).open('a') as f: f.write('dpkg-deb\\n')
print('not-the-approved-package')
""")
        self.shim('dpkg-query', "print('install ok installed', end='')")
        self.shim('dpkg', """
import os, sys
if '--print-architecture' in sys.argv: print(os.environ.get('DEB_ARCH', 'amd64'))
elif os.environ.get('PACKAGE_MODIFIED'): print('package content differs')
""")
        self.env = {**os.environ, 'PATH': str(self.bin) + os.pathsep + os.environ['PATH'],
                    'TRACE': str(self.trace), 'CONTAINER_ID': '42'}

    def shim(self, name, code):
        path = self.bin / name
        path.write_text('#!' + sys.executable + '\n' + code + '\n')
        path.chmod(0o755)

    def command(self, phase, digest=None, kind='sunshine'):
        return ['sh', '-c', self.script, 'test', self.nonce, '42', kind,
                str(len(self.data)), digest or self.digest, phase]

    def phase(self, phase, data=b'', digest=None, kind='sunshine'):
        result = subprocess.run(
            self.command(phase, digest, kind),
            input=data, capture_output=True, env=self.env, timeout=10)
        self.assertEqual(result.returncode, 0, result.stderr.decode())
        return result.stdout.decode()

    def test_upload_only_retains_private_verified_package_without_installing(self):
        self.assertIn(' uploaded\n', self.phase('upload', self.data))
        self.assertEqual((self.work / 'sunshine.deb').read_bytes(), self.data)
        self.assertEqual(self.work.stat().st_mode & 0o777, 0o700)
        self.assertEqual((self.work / 'sunshine.deb').stat().st_mode & 0o777, 0o600)
        self.assertFalse(self.trace.exists())
        # Separate install reaches package validation without receiving any bytes.
        self.assertIn(' wrong_package\n', self.phase('install'))
        self.assertEqual(self.trace.read_text(), 'dpkg-deb\n')
        self.assertFalse(self.work.exists())

    def test_incomplete_and_corrupt_uploads_never_reach_installation(self):
        for payload, reason in [(self.data[:-1], 'invalid_size'),
                                (b'x' * len(self.data), 'invalid_digest')]:
            with self.subTest(reason=reason):
                self.assertIn(' ' + reason + '\n', self.phase('upload', payload))
                self.assertFalse(self.work.exists())
                self.assertFalse(self.trace.exists())

    def test_relay_upload_finishes_when_proxy_keeps_stdin_open(self):
        process = subprocess.Popen(self.command('upload', kind='relay'),
                                   stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                   stderr=subprocess.PIPE, env=self.env)
        try:
            process.stdin.write(self.data)
            process.stdin.flush()
            # Intentionally leave stdin open: a complete, verified frame must be
            # acknowledged without waiting for a provider proxy to forward EOF.
            self.assertEqual(process.wait(timeout=5), 0)
            self.assertIn(b' uploaded\n', process.stdout.read())
            self.assertEqual((self.work / 'noland-docker-relay').read_bytes(), self.data)
            self.assertFalse(self.trace.exists())
        finally:
            if process.poll() is None:
                process.kill()
                process.wait()
            for pipe in (process.stdin, process.stdout, process.stderr):
                pipe.close()

    def test_only_the_pinned_frame_is_staged_not_any_trailing_stream_bytes(self):
        self.assertIn(' uploaded\n', self.phase('upload', self.data + b'ignored trailing bytes'))
        self.assertEqual((self.work / 'sunshine.deb').read_bytes(), self.data)
        self.assertFalse(self.trace.exists())

    def test_install_rechecks_digest_and_rejects_missing_stage(self):
        self.assertIn(' staging_missing\n', self.phase('install'))
        self.phase('upload', self.data)
        (self.work / 'sunshine.deb').write_bytes(b'x' * len(self.data))
        self.assertIn(' invalid_digest\n', self.phase('install'))
        self.assertFalse(self.trace.exists())
        self.assertFalse(self.work.exists())

    def test_install_rejects_symlinks_and_hardlinks(self):
        for symlink in (True, False):
            with self.subTest(symlink=symlink):
                self.phase('upload', self.data)
                package = self.work / 'sunshine.deb'
                other = self.root / 'other'
                other.write_bytes(self.data)
                package.unlink()
                if symlink:
                    package.symlink_to(other)
                else:
                    os.link(other, package)
                self.assertIn(' staging_missing\n', self.phase('install'))
                self.assertEqual(other.read_bytes(), self.data)
                self.assertFalse(self.trace.exists())
                other.unlink()

    def test_relay_precheck_only_reuses_live_safe_matching_binary(self):
        self.assertIn(' needs_install\n', self.phase('check', kind='relay'))
        self.assertFalse(self.work.exists())
        self.installed.write_bytes(self.data)
        self.installed.chmod(0o755)
        self.assertIn(' current\n', self.phase('check', kind='relay'))
        self.assertFalse(self.work.exists(), 'precheck must not create upload staging')
        self.installed.write_bytes(b'changed')
        self.assertIn(' needs_install\n', self.phase('check', kind='relay'))
        self.installed.write_bytes(self.data)
        self.installed.chmod(0o777)
        self.assertIn(' needs_install\n', self.phase('check', kind='relay'))
        self.installed.unlink()
        target = self.root / 'other-relay'
        target.write_bytes(self.data)
        target.chmod(0o755)
        self.installed.symlink_to(target)
        self.assertIn(' needs_install\n', self.phase('check', kind='relay'))

    def test_sunshine_precheck_checks_package_and_live_executable_without_upload(self):
        self.assertIn(' needs_install\n', self.phase('check'))
        self.sunshine.write_bytes(self.data)
        self.sunshine.chmod(0o755)
        self.assertIn(' current\n', self.phase('check'))
        self.env['DEB_ARCH'] = 'arm64'
        self.assertIn(' needs_install\n', self.phase('check'))
        self.env.pop('DEB_ARCH')
        self.env['PACKAGE_MODIFIED'] = '1'
        self.assertIn(' needs_install\n', self.phase('check'))
        self.env.pop('PACKAGE_MODIFIED')
        self.sunshine.write_bytes(b'changed binary')
        self.assertIn(' needs_install\n', self.phase('check'))
        self.assertFalse(self.work.exists())

    def test_runtime_install_acknowledges_only_successful_qualification(self):
        payload = b'''set -eu
[ "$1" = 42 ]
[ "${#2}" = 64 ]
printf '%s\\n' "$1:$2" >> "$TRACE"
exit "${QUALIFICATION_EXIT:-0}"
'''
        bundle = io.BytesIO()
        with tarfile.open(fileobj=bundle, mode='w:gz') as archive:
            entry = tarfile.TarInfo('scripts/runtime/install-container-runtime.sh')
            entry.size = len(payload)
            entry.mode = 0o644
            archive.addfile(entry, io.BytesIO(payload))
        self.data = bundle.getvalue()
        self.digest = hashlib.sha256(self.data).hexdigest()
        for result, expected in [('1', 'runtime_install'), ('0', 'installed')]:
            with self.subTest(qualification_exit=result):
                self.env['QUALIFICATION_EXIT'] = result
                self.assertIn(' needs_install\n', self.phase('check', kind='runtime-sources'))
                self.assertIn(' uploaded\n', self.phase('upload', self.data, kind='runtime-sources'))
                self.assertIn(' ' + expected + '\n', self.phase('install', kind='runtime-sources'))
                self.assertFalse(self.work.exists())
        self.assertEqual(self.trace.read_text().splitlines(), ['42:' + self.digest] * 2)


if __name__ == '__main__':
    unittest.main()
