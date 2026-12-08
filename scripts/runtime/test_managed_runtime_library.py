"""Register a completed legacy workspace without copying or launching its files."""
import json
from pathlib import Path
import runpy
import tempfile
from types import SimpleNamespace
import unittest
from unittest.mock import patch


bridge = runpy.run_path(Path(__file__).with_name("run-managed-runtime.py"))
SOURCE_ID = "92a039e1-ec55-4d1d-b214-cc70418b11d5"
WORKSPACE_ID = "3796b5f2-e05f-4509-b12b-3424c4d9c324"
RUNTIME_ID = "c84f8f04-a5d8-4d35-b6bc-7aa50a5e0d7a"
ARCHIVE_ID = "3" * 64
ANCHOR = f"{SOURCE_ID}/Games/Fixture/fixture"
ORIGINAL = f"/home/user/.local/share/noland-runtime/app-data/{ANCHOR}"


class LegacyWorkspaceImportTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.home = Path(temporary.name).resolve()
        self.archive = self.home / "Games/Fixture/runtime-import" / ARCHIVE_ID / "noland-runtime"
        self.workspace = self.archive / "workspaces" / WORKSPACE_ID
        self.view = self.workspace / "view"
        self.view.mkdir(parents=True)
        self.file = self.view / "fixture"
        for executable in (self.archive / "app-data" / ANCHOR, self.file):
            executable.parent.mkdir(parents=True, exist_ok=True)
            executable.write_bytes(b"\x7fELF\x02\x01" + bytes(12) + b"\x3e\x00")
            executable.chmod(0o700)
        self.registration = self.archive / "apps" / f"{WORKSPACE_ID}.json"
        self.registration.parent.mkdir()
        self.registration.write_text(json.dumps({
            "id": WORKSPACE_ID, "file": ORIGINAL, "profile": "ubuntu24-x86_64",
            "appimage": False, "writableApp": True,
        }))
        self.receipt = self.workspace / "manifest.json"
        self.receipt.write_text(json.dumps({
            "schema": 1, "appId": WORKSPACE_ID, "originalFile": ORIGINAL,
            "executable": "fixture", "appimage": False,
        }))
        self.env = {"HOME": str(self.home), "XDG_DATA_HOME": str(self.home / "data")}
        self.data_root = self.home / "data/noland-runtime/app-data" / RUNTIME_ID
        self.data_root.parent.mkdir(parents=True)

    def test_registers_restored_executable_and_adopts_view_in_place(self):
        saved_game = self.view / "save.dat"
        saved_game.write_bytes(b"saved progress")
        archived_home = self.archive / "app-data" / WORKSPACE_ID
        archived_home.mkdir()
        (archived_home / "preferences").write_bytes(b"previous settings")
        with patch.object(bridge["subprocess"], "run", side_effect=[
            SimpleNamespace(returncode=0, stdout=json.dumps({
                "id": RUNTIME_ID, "file": str(self.file), "writableApp": True,
            })),
            SimpleNamespace(returncode=0, stdout="{}"),
        ]) as run:
            result = bridge["import_legacy_workspace"](
                "/usr/local/bin/noland-runtime", self.env, ["Fixture", ARCHIVE_ID, ORIGINAL],
            )
        self.assertEqual(result, {"imported": True})
        self.assertEqual(run.call_args_list[0].args[0][1:], ["register", "--file", self.file])
        self.assertEqual(run.call_args_list[1].args[0][1:],
                         ["storage", "adopt", "--app-id", RUNTIME_ID, "--install-root", self.view])
        self.assertEqual(saved_game.read_bytes(), b"saved progress")
        preferences = self.data_root / "preferences"
        self.assertEqual(preferences.read_bytes(), b"previous settings")
        preferences.unlink()
        bridge["seed_restored_private_home"](self.home, self.view, self.data_root)
        self.assertFalse(preferences.exists())

    def test_rejects_mismatched_archive_and_escaping_entry(self):
        with self.assertRaises(RuntimeError):
            bridge["legacy_workspace"](self.home, "../Fixture", ARCHIVE_ID, ORIGINAL)
        receipt = json.loads(self.receipt.read_text())
        receipt["originalFile"] = "/another/registration"
        self.receipt.write_text(json.dumps(receipt))
        with self.assertRaisesRegex(RuntimeError, "does not match"):
            bridge["legacy_workspace"](self.home, "Fixture", ARCHIVE_ID, ORIGINAL)
        receipt["originalFile"] = ORIGINAL
        receipt["executable"] = "../fixture"
        self.receipt.write_text(json.dumps(receipt))
        with self.assertRaisesRegex(RuntimeError, "Invalid executable path"):
            bridge["legacy_workspace"](self.home, "Fixture", ARCHIVE_ID, ORIGINAL)

    def test_only_an_adopted_workspace_is_a_verified_target(self):
        app = {"id": RUNTIME_ID, "file": str(self.file)}
        self.assertFalse(bridge["verified_runtime_binding"](app, self.env))
        binding = Path(self.env["XDG_DATA_HOME"]) / "noland-runtime/bindings" / f"{RUNTIME_ID}.json"
        binding.parent.mkdir(parents=True)
        binding.write_text(json.dumps({
            "localRegistrationId": RUNTIME_ID, "installRoot": str(self.view),
            "portable": {"entryRelative": "fixture"},
        }))
        self.assertTrue(bridge["verified_runtime_binding"](app, self.env))


if __name__ == "__main__":
    unittest.main()
