import json
import os
import pathlib
import pwd
import subprocess
import sys
import tempfile
import unittest
import uuid


class SetupTest(unittest.TestCase):
    """Exercise the same stdin/stream protocol that SSH transports."""
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.directory = pathlib.Path(self.tmp.name)
        self.request = dict(user=pwd.getpwuid(os.getuid()).pw_name, instance=42,
                            backend="kvm", interpreter="bash", timeout=6,
                            attempt=str(uuid.uuid4()), validate=False)
        self.helper = pathlib.Path(__file__).with_name("custom_setup.py").read_text()
        # Isolate receipts and the script cwd from the developer's home.
        self.helper = self.helper.replace('pathlib.Path("/tmp")', 'pathlib.Path.cwd()')
        self.helper = self.helper.replace('cwd=env["HOME"]', 'cwd=os.getcwd()')

    def launch(self, **args):
        p = subprocess.Popen([sys.executable, "-I", "-c", self.helper], cwd=self.directory,
                             stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True)
        p.stdin.write(json.dumps(dict(self.request, **args)) + "\n")
        p.stdin.flush()
        self.addCleanup(p.stdout.close)
        self.addCleanup(p.stdin.close)
        self.addCleanup(p.wait, timeout=10)
        return p

    def result(self, **args):
        p = self.launch(**args)
        lines = [json.loads(line) for line in p.stdout]
        self.assertEqual(p.wait(), 0)
        return lines

    def test_stream_and_recover_without_repeating(self):
        p = self.launch(script='echo "$NOLAND_BACKEND"; echo once >> count; sleep 1; echo failure >&2; exit 9')
        first = json.loads(p.stdout.readline())
        self.assertEqual(first["stdout"], "kvm\n")
        self.assertIsNone(p.poll())
        p.stdin.close()
        p.wait(timeout=5)
        frames = self.result(resume=True, offset=first["offset"])
        self.assertEqual(frames[0]["stderr"], "failure\n")
        self.assertEqual(frames[-1], {"status":"failed","exitCode":9})
        self.assertEqual((self.directory / "count").read_text(), "once\n")

    def test_validate_does_not_execute(self):
        frames = self.result(validate=True, interpreter="sh", script="touch unwanted")
        self.assertEqual(frames[-1]["status"],"succeeded")
        self.assertFalse((self.directory / "unwanted").exists())

    def test_python_error_line(self):
        frames = self.result(interpreter="python", script="print('start')\nraise ValueError('bad')")
        self.assertEqual(frames[-1]["line"], 2)
        self.assertEqual(frames[-1]["status"], "failed")

    def test_docker_environment_and_timeout(self):
        frames = self.result(backend="docker", interpreter="python", timeout=1,
                             script="import os,time;print(os.environ['NOLAND_BACKEND']);time.sleep(15)")
        self.assertEqual(frames[0]["stdout"],"docker\n")
        self.assertEqual(frames[-1]["status"],"timedOut")

    def test_cancel(self):
        p = self.launch(script="echo ready; sleep 15")
        self.assertIn("ready", p.stdout.readline())
        p.stdin.write("cancel\n")
        p.stdin.flush()
        self.assertEqual(json.loads(p.stdout.readline())["status"],"cancelled")


if __name__ == "__main__":
    unittest.main()
