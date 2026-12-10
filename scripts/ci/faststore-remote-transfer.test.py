import hashlib
import importlib.util
import io
from contextlib import closing
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

script = Path(__file__).resolve().parents[2] / "src-tauri/scripts/faststore-remote-transfer.py"
spec = importlib.util.spec_from_file_location("faststore_remote", script)
remote = importlib.util.module_from_spec(spec)
spec.loader.exec_module(remote)

PAYLOAD = b"disposable rental file"
DIGEST = hashlib.sha256(PAYLOAD).hexdigest()
HOST = "a" * 32 + ".r2.cloudflarestorage.com"
PATH = "/faststore-staging-transfers/faststore-transfer-test/" + "b" * 64 + "/latest"
URL = f"https://{HOST}{PATH}?synthetic-signature"


class Response(io.BytesIO):
    status = 200

    def __init__(self, payload=PAYLOAD):
        super().__init__(payload)
        self.headers = {
            "Content-Length": str(len(PAYLOAD)),
            "Content-Type": "application/octet-stream",
            "x-amz-meta-sha256": DIGEST,
        }

    def getheader(self, name, default=None):
        return self.headers.get(name, default)


class RentalTransferTests(unittest.TestCase):
    def setUp(self):
        temporary = tempfile.TemporaryDirectory()
        self.addCleanup(temporary.cleanup)
        self.home = Path(temporary.name)
        self.downloads = self.home / "Downloads"

    def test_upload_uses_exact_rental_bytes_and_rejects_a_changed_source(self):
        self.downloads.mkdir()
        source = self.downloads / "source.bin"
        source.write_bytes(PAYLOAD)
        details = remote.dispatch(self.home, {"name": source.name, "action": "inspect"})
        args = {"name": source.name, "action": "upload", "url": URL, **details}
        with patch.object(remote.http.client, "HTTPSConnection") as connect:
            connection = connect.return_value
            connection.getresponse.return_value = Response()
            result = remote.dispatch(self.home, args)
            self.assertEqual(result["sha256"], DIGEST)
            connect.assert_called_once_with(HOST, timeout=30)
            connection.request.assert_called_once_with(
                "PUT", PATH + "?synthetic-signature", body=PAYLOAD, headers={
                    "Content-Length": str(len(PAYLOAD)),
                    "Content-Type": "application/octet-stream",
                    "x-amz-content-sha256": DIGEST,
                    "x-amz-meta-sha256": DIGEST,
                },
            )
            source.write_bytes(b"x" * len(PAYLOAD))
            with self.assertRaisesRegex(remote.TransferError, "source_changed"):
                remote.dispatch(self.home, args)
            self.assertEqual(connect.call_count, 1)

    def test_download_verifies_and_never_overwrites_a_rental_file(self):
        args = {"name": "download.bin", "action": "download", "url": URL}
        destination = self.downloads / args["name"]
        with patch.object(remote, "request", return_value=closing(Response())) as request:
            self.assertEqual(remote.dispatch(self.home, args)["sha256"], DIGEST)
            self.assertEqual(destination.read_bytes(), PAYLOAD)
            with self.assertRaisesRegex(remote.TransferError, "destination_exists"):
                remote.dispatch(self.home, args)
            request.assert_called_once_with(URL, "GET", {"Accept-Encoding": "identity"})
        args["name"] = "corrupt.bin"
        with patch.object(remote, "request", return_value=closing(Response(b"x" * len(PAYLOAD)))):
            with self.assertRaisesRegex(remote.TransferError, "integrity"):
                remote.dispatch(self.home, args)
        self.assertEqual(list(self.downloads.iterdir()), [destination])

    def test_upload_does_not_follow_a_downloads_symlink_or_accept_a_path(self):
        outside = self.home / "another-folder"
        outside.mkdir()
        (outside / "source.bin").write_bytes(PAYLOAD)
        self.downloads.symlink_to(outside, target_is_directory=True)
        for name in ("source.bin", "../another-folder/source.bin"):
            with self.assertRaisesRegex(remote.TransferError, "bad_file"):
                remote.dispatch(self.home, {"name": name, "action": "inspect"})


if __name__ == "__main__":
    unittest.main()
