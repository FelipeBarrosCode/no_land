"""Host-only tests. Never invoke Docker, SSH, or the installed remote relay."""
import base64
import importlib.util
import io
import json
import os
from pathlib import Path
import stat
import tempfile
import time
import unittest
from unittest.mock import patch

SPEC = importlib.util.spec_from_file_location("start_relay", Path(__file__).with_name("start-relay.py"))
relay = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(relay)


class RelayTests(unittest.TestCase):
    def setUp(self):
        self.umask = os.umask(0o077)
        self.environment = patch.dict(os.environ, {}, clear=True)
        self.environment.start()

    def tearDown(self):
        self.environment.stop()
        os.umask(self.umask)

    def header(self):
        return {"instance_id": 42, "files": {
            name: base64.b64encode(b"private DER fixture").decode()
            for name in relay.FILES
        }}

    def test_decode_exact_schema_and_allocation(self):
        self.assertEqual(set(relay.decode_header(self.header())), set(relay.FILES))
        with patch.dict(os.environ, {"CONTAINER_ID": "43"}):
            with self.assertRaises(ValueError):
                relay.decode_header(self.header())
        for value in (0, -1, True, "42", 2**64):
            header = self.header()
            header["instance_id"] = value
            with self.assertRaises(ValueError):
                relay.decode_header(header)
        header = self.header()
        header["files"]["../../escape"] = "YQ=="
        with self.assertRaises(ValueError):
            relay.decode_header(header)

    def test_rejects_empty_oversized_and_bad_base64(self):
        for value in ("", "not base64!", base64.b64encode(b"x" * 32769).decode()):
            header = self.header()
            header["files"]["private-key"] = value
            with self.assertRaises(ValueError):
                relay.decode_header(header)

    def test_header_does_not_consume_lease(self):
        read, write = os.pipe()
        try:
            os.write(write, json.dumps(self.header()).encode() + b"\n\x01")
            self.assertEqual(relay.read_header(read), self.header())
            self.assertEqual(os.read(read, 1), b"\x01")
        finally:
            os.close(read)
            os.close(write)

    def test_header_eof_and_size_are_bounded(self):
        for data in (b"{", b"x" * 64):
            read, write = os.pipe()
            try:
                os.write(write, data)
                os.close(write)
                with patch.object(relay, "MAX_HEADER", 64):
                    with self.assertRaises(ValueError):
                        relay.read_header(read)
            finally:
                os.close(read)

    def test_private_files_argv_output_and_eof_cleanup(self):
        read, write = os.pipe()
        os.close(write)
        output = io.BytesIO()
        seen = []
        header = self.header()
        expected_files = {name: ("DER fixture: " + name).encode() for name in relay.FILES}
        header["files"] = {name: base64.b64encode(value).decode()
                           for name, value in expected_files.items()}

        class Child:
            pid = 999999
            def poll(self):
                return None
            def wait(self, timeout):
                seen.append("reaped")

        def spawn(args, **kwargs):
            seen.append(args)
            paths = [Path(args[args.index("--" + name) + 1]) for name in relay.FILES]
            expected_args = [relay.BINARY]
            for name, path in zip(relay.FILES, paths):
                self.assertEqual(path.read_bytes(), expected_files[name])
                expected_args.extend(["--" + name, str(path)])
                self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o600)
                self.assertEqual(stat.S_IMODE(path.parent.stat().st_mode), 0o700)
            expected_args.extend(["--lifetime-seconds", "28800", "container",
                                  "--listen", "0.0.0.0:6240"])
            self.assertEqual(args, expected_args)
            self.assertNotIn("DER fixture:", repr(args))
            self.assertEqual(kwargs["stdout"], relay.subprocess.DEVNULL)
            self.assertEqual(kwargs["stderr"], relay.subprocess.DEVNULL)
            self.assertTrue(kwargs["start_new_session"])
            return Child()

        try:
            with patch.object(relay.subprocess, "Popen", spawn), patch.object(relay.os, "killpg") as kill:
                relay.supervise(relay.decode_header(header), read, output)
                kill.assert_called_once_with(Child.pid, relay.signal.SIGKILL)
        finally:
            os.close(read)
        self.assertEqual(output.getvalue(), b"READY1\n")
        self.assertEqual(seen[-1], "reaped")
        self.assertFalse(Path(seen[0][2]).parent.exists())
        self.assertEqual(seen[0][-3:], ["container", "--listen", "0.0.0.0:6240"])

    def test_local_process_is_reaped_on_lease_loss(self):
        # A harmless host fixture ignores relay arguments. No relay/network access.
        with tempfile.TemporaryDirectory() as work:
            binary = Path(work, "fixture")
            binary.write_text("#!/usr/bin/python3\nimport time\ntime.sleep(30)\n")
            binary.chmod(0o700)
            read, write = os.pipe()
            children = []
            real_spawn = relay.subprocess.Popen
            def spawn(*args, **kwargs):
                child = real_spawn(*args, **kwargs)
                children.append(child)
                return child
            start = time.monotonic()
            try:
                with patch.object(relay.subprocess, "Popen", spawn):
                    relay.supervise(relay.decode_header(self.header()), read, io.BytesIO(),
                                    binary=str(binary), lease=0.05, lifetime=1)
            finally:
                os.close(read)
                os.close(write)
            self.assertLess(time.monotonic() - start, 3)
            self.assertEqual(children[0].returncode, -relay.signal.SIGKILL)
            self.assertFalse(Path(children[0].args[2]).parent.exists())

    def test_spawn_failure_unlinks_identity(self):
        roots = []
        def fail(args, **_kwargs):
            roots.append(Path(args[2]).parent)
            raise OSError("fixture failure")
        read, write = os.pipe()
        try:
            with patch.object(relay.subprocess, "Popen", fail):
                with self.assertRaises(OSError):
                    relay.supervise(relay.decode_header(self.header()), read, io.BytesIO())
        finally:
            os.close(read)
            os.close(write)
        self.assertFalse(roots[0].exists())


if __name__ == "__main__":
    unittest.main()
