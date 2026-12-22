"""Storage deployment admission: never interrupt a live transfer on resume."""
import importlib.util
import os
from pathlib import Path
import subprocess
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch

SPEC = importlib.util.spec_from_file_location(
    "installer", Path(__file__).with_name("install-container-storage.py"))
installer = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(installer)


class DeploymentTests(unittest.TestCase):
    def test_session_renewal_requires_pinned_agent_identity(self):
        spec = importlib.util.spec_from_file_location(
            "bridge", Path(__file__).with_name("call-container-storage.py"))
        bridge = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(bridge)
        request = {"id": "test", "method": "RenewStorageSession", "params": {"session": {}}}

        def call(message):
            if message["method"] == "GetHealth":
                return {"result": self.health()}
            self.assertEqual(message, request)
            return {"result": {"state": "active"}}

        for invalid in ("", "different"):
            with self.assertRaises(RuntimeError):
                bridge.dispatch(call, request, invalid)
        self.assertEqual(bridge.dispatch(call, request, "identity")["result"]["state"], "active")

    def health(self, **updates):
        return dict(instance_id="identity", agent_api_version=24,
                    storage_mode="docker-on-demand", pre_upload_sync_required=True,
                    scoped_restore_supported=True, **updates)

    def test_resume_reuses_exact_healthy_install_even_during_transfer(self):
        self.assertFalse(installer.deployment_needed(
            self.health(active_operations=1), "identity", True, True))

    def test_changed_binary_or_service_cannot_interrupt_work(self):
        for binary, config in ((False, True), (True, False)):
            with self.assertRaisesRegex(RuntimeError, "active Shared Storage"):
                installer.deployment_needed(self.health(active_operations=1),
                                            "identity", binary, config)

    def test_unknown_activity_fails_closed_for_upgrade(self):
        with self.assertRaisesRegex(RuntimeError, "active Shared Storage"):
            installer.deployment_needed(self.health(), "identity", False, True)

    def test_idle_upgrade_and_first_install_are_allowed(self):
        self.assertTrue(installer.deployment_needed(
            self.health(active_operations=0), "identity", False, True))
        self.assertTrue(installer.deployment_needed(None, "identity", False, False))

    def test_incompatible_health_is_not_readiness(self):
        current = self.health(active_operations=0)
        for key, wrong in (("instance_id", "other"), ("agent_api_version", 22),
                           ("storage_mode", "vm"), ("pre_upload_sync_required", False),
                           ("scoped_restore_supported", False)):
            with self.subTest(key=key):
                self.assertFalse(installer.ready({**current, key: wrong}, "identity"))


class ProvisionedDirectoryTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.home = Path(self.tmp.name)
        self.user = SimpleNamespace(pw_uid=os.getuid(), pw_gid=os.getgid(), pw_dir=str(self.home))
        run = subprocess.run

        def as_current_user(args, **kwargs):
            # Exercise the actual child filesystem code without requiring root
            # on development/CI hosts. The fixture already belongs to this uid.
            prefix = "import os\nos.setgroups=lambda _:None\nos.setgid=lambda _:None\nos.setuid=lambda _:None\n"
            return run([*args[:3], prefix + args[3], *args[4:]], **kwargs, capture_output=True)

        run_patch = patch.object(installer.subprocess, "run", side_effect=as_current_user)
        run_patch.start()
        self.addCleanup(run_patch.stop)

    def test_provisioning_creates_owned_games_and_reuses_existing_files(self):
        installer.ensure_games_directory(self.user)
        data = self.home / "Games/save.dat"
        data.write_text("keep")
        installer.ensure_games_directory(self.user)
        self.assertEqual(data.read_text(), "keep")
        self.assertEqual(data.parent.stat().st_uid, os.getuid())

    def test_missing_home_is_not_recreated(self):
        missing = self.home / "missing-home"
        self.user.pw_dir = str(missing)
        with self.assertRaises(subprocess.CalledProcessError):
            installer.ensure_games_directory(self.user)
        self.assertFalse(missing.exists())

    def test_games_symlink_is_not_followed(self):
        outside = self.home / "outside"
        outside.mkdir()
        (self.home / "Games").symlink_to(outside, target_is_directory=True)
        with self.assertRaises(subprocess.CalledProcessError):
            installer.ensure_games_directory(self.user)
        self.assertEqual(list(outside.iterdir()), [])


if __name__ == "__main__":
    unittest.main()
