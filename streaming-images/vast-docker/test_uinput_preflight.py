import contextlib
import errno
import io
import json
import os
import stat
import struct
import time
import unittest
from types import SimpleNamespace
from unittest.mock import call, patch

import uinput_preflight as probe


class UinputPreflightTests(unittest.TestCase):
    def setUp(self):
        patches = contextlib.ExitStack()
        self.addCleanup(patches.close)
        patches.enter_context(patch("sys.platform", "linux"))
        for name, value in {
            "uname": SimpleNamespace(machine="x86_64"),
            "getuid": 1000,
            "geteuid": 1000,
            "fstat": SimpleNamespace(
                st_mode=stat.S_IFCHR, st_rdev=os.makedev(10, 223), st_dev=3, st_ino=1
            ),
            "stat": SimpleNamespace(st_mode=stat.S_IFDIR, st_dev=2, st_ino=42),
            "open": None,
            "close": None,
        }.items():
            setattr(self, name, patches.enter_context(patch.object(os, name, return_value=value)))
        self.open.side_effect = [38, 39]
        self.ioctl = patches.enter_context(patch("fcntl.ioctl", side_effect=self.version))

    @staticmethod
    def version(_fd, _request, buf, _mutate):
        struct.pack_into("=I", buf, 0, 5)
        return 0

    def test_queries_only_the_verified_registration_and_closes_both_fds(self):
        self.assertEqual(probe.check_uinput(), ("pass", "write_open_and_version_query_succeeded", 5))
        self.assertEqual(self.open.call_args_list, [
            call("/dev/uinput", os.O_PATH | os.O_NOFOLLOW | os.O_CLOEXEC),
            call("/proc/self/fd/38", os.O_WRONLY | os.O_NONBLOCK | os.O_CLOEXEC),
        ])
        self.assertEqual(self.stat.call_args_list, [call("/sys/class/misc/uinput"), call("/sys/dev/char/10:223")])
        self.assertEqual(self.fstat.call_args_list, [call(38), call(39)])
        self.ioctl.assert_called_once_with(39, 0x8004552D, bytearray(b"\x05\0\0\0"), True)
        self.assertEqual(self.close.call_args_list, [call(39), call(38)])

    def test_missing_node_is_a_scoped_negative(self):
        self.open.side_effect = OSError(errno.ENOENT, "private path")
        self.assertEqual(probe.check_uinput(), ("unsupported", "node_absent", None))
        self.ioctl.assert_not_called()

    def test_regular_file_is_never_opened_for_io(self):
        self.fstat.return_value = SimpleNamespace(st_mode=stat.S_IFREG)
        self.assertEqual(probe.check_uinput(), ("unsupported", "wrong_device_node", None))
        self.open.assert_called_once()
        self.ioctl.assert_not_called()
        self.close.assert_called_once_with(38)

    def test_other_character_device_is_rejected(self):
        self.fstat.return_value = SimpleNamespace(st_mode=stat.S_IFCHR, st_rdev=os.makedev(1, 3))
        self.assertEqual(probe.check_uinput(), ("unsupported", "wrong_device_node", None))
        self.open.assert_called_once()

    def test_symlink_is_not_followed(self):
        self.fstat.return_value = SimpleNamespace(st_mode=stat.S_IFLNK)
        self.assertEqual(probe.check_uinput(), ("not_tested", "node_is_symlink", None))
        self.open.assert_called_once()
        self.ioctl.assert_not_called()

    def test_hidden_registration_never_opens_static_node_for_write(self):
        self.stat.side_effect = OSError(errno.ENOENT, "hidden system path")
        self.assertEqual(probe.check_uinput(), ("not_tested", "registration_not_visible", None))
        self.open.assert_called_once()
        self.ioctl.assert_not_called()

    def test_different_sysfs_inode_is_inconclusive(self):
        self.stat.side_effect = [self.stat.return_value, SimpleNamespace(st_dev=2, st_ino=43)]
        self.assertEqual(probe.check_uinput(), ("not_tested", "registration_not_verified", None))
        self.open.assert_called_once()

    def test_present_device_can_still_deny_write_open(self):
        self.open.side_effect = [38, OSError(errno.EPERM, "device policy")]
        self.assertEqual(probe.check_uinput(), ("permission_denied", "write_open_denied", None))
        self.ioctl.assert_not_called()
        self.close.assert_called_once_with(38)

    def test_missing_proc_reference_is_not_a_driver_failure(self):
        self.open.side_effect = [38, OSError(errno.ENOENT, "proc is masked")]
        self.assertEqual(probe.check_uinput(), ("not_tested", "pinned_device_reference_unavailable", None))
        self.ioctl.assert_not_called()

    def test_reopened_reference_must_point_to_the_verified_inode(self):
        self.fstat.side_effect = [self.fstat.return_value, SimpleNamespace(st_dev=3, st_ino=2)]
        self.assertEqual(probe.check_uinput(), ("not_tested", "pinned_device_reference_mismatch", None))
        self.ioctl.assert_not_called()
        self.assertEqual(self.close.call_args_list, [call(39), call(38)])

    def test_ioctl_permission_denial_is_not_successful_open(self):
        self.ioctl.side_effect = OSError(errno.EACCES, "ioctl policy")
        self.assertEqual(probe.check_uinput(), ("permission_denied", "version_query_denied", None))
        self.assertEqual(self.close.call_args_list, [call(39), call(38)])

    def test_ioctl_unavailable(self):
        self.ioctl.side_effect = OSError(errno.ENOTTY, "unavailable")
        self.assertEqual(probe.check_uinput(), ("unsupported", "version_query_unavailable", None))

    def test_old_abi_is_not_a_pass(self):
        def old_version(_fd, _request, buf, _mutate):
            struct.pack_into("=I", buf, 0, 4)
            return 0

        self.ioctl.side_effect = old_version
        self.assertEqual(probe.check_uinput(), ("unsupported", "abi_below_probe_minimum", 4))

    def test_root_cannot_supply_desktop_access_evidence(self):
        self.geteuid.return_value = 0
        self.assertEqual(probe.check_uinput(), ("not_tested", "root_caller_out_of_scope", None))
        self.open.assert_not_called()

    def test_other_architecture_is_not_an_abi_failure(self):
        self.uname.return_value = SimpleNamespace(machine="aarch64")
        self.assertEqual(probe.check_uinput(), ("not_tested", "abi_out_of_scope", None))
        self.open.assert_not_called()

    def test_deadline_closes_the_descriptor_during_a_stalled_query(self):
        self.ioctl.side_effect = lambda *_: time.sleep(1)
        with patch.object(probe, "TIMEOUT_SECONDS", 0.02):
            self.assertEqual(probe._bounded_check(), ("transient_error", "deadline_exceeded", None))
        self.assertEqual(self.close.call_args_list, [call(39), call(38)])

    def test_json_pass_is_local_and_contains_no_path(self):
        output = io.StringIO()
        with patch("sys.argv", ["/private/location"]), contextlib.redirect_stdout(output):
            self.assertEqual(probe.main(), 0)
        result = json.loads(output.getvalue())
        self.assertEqual((result["stage"], result["status"]), ("environment_preflight", "pass"))
        self.assertIs(result["admissionEvidence"], False)
        self.assertEqual(result["observedAbi"], 5)
        self.assertGreaterEqual(result["durationMs"], 0)
        self.assertNotIn("/", output.getvalue())
        self.assertLess(len(output.getvalue()), 512)

    def test_interruption_emits_no_partial_result(self):
        self.ioctl.side_effect = KeyboardInterrupt
        output = io.StringIO()
        with patch("sys.argv", ["probe"]), contextlib.redirect_stdout(output):
            self.assertEqual(probe.main(), 130)
        self.assertEqual(output.getvalue(), "")
        self.assertEqual(self.close.call_args_list, [call(39), call(38)])

    def test_bad_args_are_never_used_or_echoed(self):
        output = io.StringIO()
        with patch("sys.argv", ["probe", "/private/secret"]), contextlib.redirect_stdout(output):
            self.assertEqual(probe.main(), 1)
        self.assertEqual(json.loads(output.getvalue())["reason"], "unexpected_arguments")
        self.assertNotIn("secret", output.getvalue())
        self.open.assert_not_called()

    def test_exception_text_is_not_serialized(self):
        self.open.side_effect = OSError(errno.EIO, "token and path", "/private/location")
        output = io.StringIO()
        with patch("sys.argv", ["probe"]), contextlib.redirect_stdout(output):
            self.assertEqual(probe.main(), 1)
        self.assertEqual(json.loads(output.getvalue())["reason"], "node_failed")
        self.assertNotIn("token", output.getvalue())
        self.assertNotIn("/", output.getvalue())


if __name__ == "__main__":
    unittest.main()
