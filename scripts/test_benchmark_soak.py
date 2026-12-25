#!/usr/bin/env python3
"""Unit tests for the long-running churn benchmark report parser."""
import os
import unittest
from pathlib import Path
from unittest.mock import patch

from benchmark_soak import filesystem_type, parse_metrics, processor_model


class SoakBenchmarkTests(unittest.TestCase):
    def test_parses_latency_amplification_and_storage_counters(self):
        output = (
            "rows=4096 value_bytes=512 seconds=60 operations=65536 "
            "p95_batch_ns=1200 p99_batch_ns=2400 engine_cold_ns=900 warm_ns=500\n"
            "committed_payload_bytes=1000 flush_output_bytes=1200 "
            "compaction_input_bytes=800 compaction_output_bytes=700 promoted_bytes=400 "
            "replacement_verify_bytes=100 retirement_fingerprint_bytes=50 "
            "live_sst_bytes=900 sst_write_amp=1.9000 merge_read_amp=0.9500 "
            "live_sst_space_amp=0.5000"
        )
        metrics = parse_metrics(output)
        self.assertEqual(metrics["p95_batch_ns"], 1200)
        self.assertEqual(metrics["p99_batch_ns"], 2400)
        self.assertEqual(metrics["sst_write_amp"], 1.9)
        self.assertEqual(metrics["merge_read_amp"], 0.95)
        self.assertEqual(metrics["live_sst_space_amp"], 0.5)

    @patch("benchmark_soak.platform.system", return_value="Linux")
    @patch("benchmark_soak.command_output", return_value="ext2/ext3")
    def test_filesystem_is_reported_from_actual_data_root(self, command, _system):
        if os.name == "nt":
            self.skipTest("Linux stat test")
        root = Path("/scratch")
        self.assertEqual(filesystem_type(root), "ext2/ext3")
        command.assert_called_once_with(["stat", "-f", "-c", "%T", "--", str(root)])
        command.return_value = "unavailable: stat failed"
        self.assertIsNone(filesystem_type(root))

    @patch("benchmark_soak.platform.system", return_value="Linux")
    @patch("benchmark_soak.Path.read_text", return_value="processor : 0\nmodel name : Test CPU\n")
    def test_linux_processor_model(self, _read, _system):
        self.assertEqual(processor_model(), "Test CPU")

    def test_rejects_missing_metrics(self):
        with self.assertRaises(RuntimeError):
            parse_metrics("operations=5 p95_batch_ns=10")


if __name__ == "__main__":
    unittest.main()
