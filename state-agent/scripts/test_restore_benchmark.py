import json
import sqlite3
import tempfile
import unittest
import uuid
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

import restore_benchmark as bench


class BenchmarkTest(unittest.TestCase):
    @patch.object(bench, "boot", return_value="same")
    def test_compare_completed_remote_restore(self, _):
        with tempfile.TemporaryDirectory() as tmp:
            args = SimpleNamespace(instance=123, operation=uuid.uuid4(), advertised_mbps=2000,
                                   db=Path(tmp, "state.db"), baseline=Path(tmp, "probe.json"))
            args.baseline.write_text(json.dumps(dict(
                instance=123, boot="same", finished=10,
                network=dict(median_mbps=1000, short_samples=False),
                provider=dict(median_mbps=800, short_samples=False))))
            io = dict(delivered_bytes=1_000_000_000, delivery_span_us=10_000_000,
                      pipeline_setup_us=1_000_000, pipeline_transfer_us=12_500_000,
                      pipeline_finalize_us=2_500_000, stream_worker_us=80_000_000)
            detail = dict(pipeline=dict(io=io, assembled_bytes=5_000_000_000))
            with sqlite3.connect(args.db) as db:
                db.execute("CREATE TABLE operations(operation_id, kind, state, created_at, updated_at, detail_json)")
                db.execute("CREATE TABLE operation_runtime(operation_id, metrics_json)")
                db.execute("INSERT INTO operations VALUES(?, 'restore', 'COMPLETED', 11, 31, ?)",
                           (str(args.operation), json.dumps(detail)))
            result = bench.report(args)
            self.assertEqual(result["baselines"]["network"]["ideal_seconds"], 8)
            self.assertEqual(result["rates"]["transfer"]["percent"],
                             dict(network=64, provider=80, advertised=32))
            self.assertEqual(result["rates"]["pipeline"]["mbps"], 500)
            self.assertEqual(result["rates"]["operation"]["mbps"], 400)
            self.assertEqual(result["rates"]["delivery"]["mbps"], 800)
            with db:
                db.execute("UPDATE operations SET detail_json='{}'")
                db.execute("INSERT INTO operation_runtime VALUES(?, ?)",
                           (str(args.operation), json.dumps(dict(bytes_downloaded=500_000_000))))
            legacy = bench.report(args)
            self.assertEqual(legacy["byte_source"], "provider_including_metadata")
            self.assertEqual(list(legacy["rates"]), ["operation"])
            self.assertEqual(legacy["rates"]["operation"]["mbps"], 200)
            args.instance = 124
            with self.assertRaises(ValueError):
                bench.report(args)
            args.instance = 123
            with db:
                db.execute("UPDATE operations SET state='FAILED'")
            db.close()
            with self.assertRaises(ValueError):
                bench.report(args)

    def test_local_reuse_has_no_network_score(self):
        with self.assertRaises(ValueError):
            bench.score(dict(delivered_bytes=0), 10, dict(network=1000))

    @patch.object(bench, "download", return_value=25_000_000)
    @patch.object(bench.time, "monotonic", side_effect=[0, 6, 6, 10, 14, 17, 17, 20, 25, 25])
    def test_parallel_samples_have_one_wall_clock_and_a_byte_cap(self, _, download):
        result = bench.probe([], 4, 2)
        self.assertEqual(download.call_count, 16)
        self.assertEqual(result["median_mbps"], 160)
        self.assertFalse(result["short_samples"])
