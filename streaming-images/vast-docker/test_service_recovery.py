"""Private service recovery; no live accounts, services or remote mutations."""
from contextlib import ExitStack
import importlib.util
from pathlib import Path
import socket
import subprocess
import tempfile
import unittest
from unittest.mock import patch

SPEC = importlib.util.spec_from_file_location(
    "startup", Path(__file__).with_name("startup-sunshine-x11.py"))
startup = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(startup)


def processes(xorg="RUNNING", desktop="RUNNING"):
    return {"xorg": {"statename": xorg}, "desktop": {"statename": desktop}}


class RecoveryTests(unittest.TestCase):
    def test_healthy_play_does_not_restart_or_change_mode(self):
        with patch.object(startup, "control_supervisor", return_value=([], {}, processes())), \
                patch.object(startup, "control_health", return_value=123), \
                patch.object(startup, "command") as command, \
                patch.object(startup, "control_restore_selection") as selection:
            startup.control_recover(None, {})
        command.assert_not_called()
        selection.assert_not_called()

    def test_restart_verifies_idle_and_restarts_only_desktop(self):
        with patch.object(startup, "control_supervisor", return_value=(["ctl"], {}, processes())), \
                patch.object(startup, "control_health", return_value=123), \
                patch.object(startup, "control_idle") as idle, \
                patch.object(startup, "command") as command, \
                patch.object(startup, "control_restore_selection") as selection:
            startup.control_recover(None, {}, restart=True)
        idle.assert_called_once()
        command.assert_called_once_with(["ctl", "restart", "desktop"])
        selection.assert_called_once()

    def test_restart_does_not_interrupt_active_stream(self):
        with patch.object(startup, "control_supervisor", return_value=([], {}, processes())), \
                patch.object(startup, "control_health", return_value=123), \
                patch.object(startup, "control_idle", side_effect=startup.Failure("stream_active")), \
                patch.object(startup, "command") as command:
            with self.assertRaisesRegex(startup.Failure, "stream_active"):
                startup.control_recover(None, {}, restart=True)
        command.assert_not_called()

    def test_stopped_services_start_in_order_and_restore_selection(self):
        with patch.object(startup, "control_supervisor", side_effect=[
                (["ctl"], {}, processes("FATAL", "STOPPED")), (["ctl"], {}, processes())]), \
                patch.object(startup, "control_health", return_value=123), \
                patch.object(startup, "control_idle") as idle, \
                patch.object(startup, "command") as command, \
                patch.object(startup, "control_restore_selection") as selection:
            startup.control_recover(None, {})
        self.assertEqual([c.args[0] for c in command.call_args_list],
                         [["ctl", "start", "xorg"], ["ctl", "start", "desktop"]])
        idle.assert_called_once()
        selection.assert_called_once()

    def test_dead_supervisor_is_recovered_then_health_checked(self):
        with patch.object(startup, "control_supervisor", side_effect=[
                subprocess.CalledProcessError(1, "ctl"), ([], {}, processes())]), \
                patch.object(startup, "control_health", return_value=123), \
                patch.object(startup, "control_restore_selection") as selection, \
                patch.object(startup, "control_start_supervisor") as start:
            startup.control_recover(None, {})
        start.assert_called_once()
        selection.assert_called_once()

    def test_untrusted_supervisor_is_not_replaced(self):
        with patch.object(startup, "control_supervisor",
                          side_effect=startup.Failure("configuration_changed")), \
                patch.object(startup, "control_start_supervisor") as start:
            with self.assertRaisesRegex(startup.Failure, "configuration_changed"):
                startup.control_recover(None, {})
        start.assert_not_called()

    def test_unhealthy_running_worker_times_out_without_killing_it(self):
        with patch.object(startup, "control_supervisor", return_value=([], {}, processes())), \
                patch.object(startup, "control_health", return_value=None), \
                patch.object(startup.time, "monotonic", side_effect=[0, 56]), \
                patch.object(startup, "command") as command:
            with self.assertRaisesRegex(startup.Failure, "session_not_ready"):
                startup.control_recover(None, {})
        command.assert_not_called()


class StaleSupervisorTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        (self.root / "control").mkdir()
        self.proc = self.root / "proc"
        self.proc.mkdir()
        self.pidfile = self.root / "control/supervisord.pid"
        self.pidfile.write_text("12345")
        self.sockpath = self.root / "control/supervisor.sock"
        # Use a short path for macOS sockaddr_un as well as Linux.
        self.socket = socket.socket(socket.AF_UNIX)
        self.socket.bind(str(self.sockpath))
        self.addCleanup(self.socket.close)
        patches = ExitStack()
        self.addCleanup(patches.close)
        patches.enter_context(patch.object(startup, "ROOT", self.root))
        patches.enter_context(patch.object(startup, "Path", side_effect=lambda *p:
            self.proc.joinpath(*p[1:]) if p[0] == "/proc" else Path(*p)))
        patches.enter_context(patch.object(startup, "read_private", side_effect=lambda p: p.read_text()))
        patches.enter_context(patch.object(startup, "session_env", return_value={}))
        patches.enter_context(patch.object(startup, "validate_privileged_paths"))
        patches.enter_context(patch.object(startup, "control_idle"))
        self.command = patches.enter_context(patch.object(startup, "command"))

    def test_stale_socket_and_dead_pid_are_replaced(self):
        self.socket.close()
        startup.control_start_supervisor(None, {})
        self.assertFalse(self.sockpath.exists())
        self.assertFalse(self.pidfile.exists())
        self.assertEqual(self.command.call_args.args[0],
                         ["supervisord", "-c", str(self.root / "supervisord.conf")])

    def test_live_pid_prevents_cleanup(self):
        (self.proc / "12345").mkdir()
        with self.assertRaisesRegex(startup.Failure, "supervisor_unreachable"):
            startup.control_start_supervisor(None, {})
        self.assertTrue(self.sockpath.exists())
        self.command.assert_not_called()

    def test_live_socket_prevents_cleanup_even_with_dead_pid(self):
        self.socket.listen()
        with self.assertRaisesRegex(startup.Failure, "supervisor_unreachable"):
            startup.control_start_supervisor(None, {})
        self.assertTrue(self.pidfile.exists())
        self.command.assert_not_called()

    def test_orphaned_worker_prevents_second_supervisor(self):
        proc = self.proc / "23456"
        proc.mkdir()
        (proc / "cmdline").write_bytes(
            b"python3\0" + str(self.root / "worker.py").encode() + b"\0")
        with self.assertRaisesRegex(startup.Failure, "supervisor_unreachable"):
            startup.control_start_supervisor(None, {})
        self.assertTrue(self.pidfile.exists())
        self.command.assert_not_called()


if __name__ == "__main__":
    unittest.main()
