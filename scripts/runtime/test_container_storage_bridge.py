"""Launch Library requests through the pinned Docker storage bridge."""
from pathlib import Path
import runpy
import unittest


dispatch = runpy.run_path(Path(__file__).with_name("call-container-storage.py"))["dispatch"]


class LaunchLibraryBridgeTests(unittest.TestCase):
    def setUp(self):
        self.calls = []
        self.operation_kind = "restore"

    def agent(self, request):
        method = request["method"]
        self.calls.append(method)
        if method == "GetHealth":
            return {"result": {"instance_id": "agent", "storage_mode": "docker-on-demand",
                               "pre_upload_sync_required": True, "scoped_restore_supported": True}}
        if method == "GetOperationStatus":
            return {"result": {"operation_id": "operation", "kind": self.operation_kind}}
        return {"id": request["id"], "result": []}

    def request(self, method):
        return dispatch(self.agent, {"id": "test", "method": method,
                                     "params": {"operation_id": "operation"}}, "agent")

    def test_inventory_and_restore_verification_methods_are_forwarded(self):
        for method in ("ListApps", "ListCloudCatalog", "RefreshIndex", "ListRecentOperations"):
            with self.subTest(method=method):
                self.calls.clear()
                self.assertEqual(self.request(method)["id"], "test")
                self.assertEqual(self.calls, ["GetHealth", method])

    def test_retry_requires_a_restore_operation(self):
        self.request("RetryOperation")
        self.assertEqual(self.calls, ["GetHealth", "GetOperationStatus", "RetryOperation"])
        self.calls.clear()
        self.operation_kind = "delete"
        with self.assertRaisesRegex(RuntimeError, "Only a verified restore"):
            self.request("RetryOperation")
        self.assertEqual(self.calls, ["GetHealth", "GetOperationStatus"])

    def test_deletion_bridge_accepts_only_cloud_and_requires_confirmation_to_start(self):
        def call(method, **params):
            return dispatch(self.agent, {"id": "test", "method": method, "params": params}, "agent")

        for method in ("PrepareDeletion", "StartDeletion"):
            with self.subTest(method=method):
                self.calls.clear()
                with self.assertRaisesRegex(RuntimeError, "Only cloud backup deletion"):
                    call(method, target="remote_pc", confirmed=True)
                self.assertEqual(self.calls, ["GetHealth"])
        self.calls.clear()
        call("PrepareDeletion", target="cloud")
        self.assertEqual(self.calls, ["GetHealth", "PrepareDeletion"])
        self.calls.clear()
        with self.assertRaisesRegex(RuntimeError, "confirmed preview"):
            call("StartDeletion", target="cloud")
        self.assertEqual(self.calls, ["GetHealth"])
        call("StartDeletion", target="cloud", confirmed=True)
        self.assertEqual(self.calls[-2:], ["GetHealth", "StartDeletion"])


if __name__ == "__main__":
    unittest.main()
