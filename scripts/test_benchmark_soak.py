#!/usr/bin/env python3
"""Unit tests for the long-running churn benchmark report parser."""
import unittest

from benchmark_soak import parse_metrics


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

    def test_rejects_missing_metrics(self):
        with self.assertRaises(RuntimeError):
            parse_metrics("operations=5 p95_batch_ns=10")


if __name__ == "__main__":
    unittest.main()
