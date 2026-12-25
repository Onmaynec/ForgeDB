import copy
import unittest

from benchmark_independent import compare_medians


class PairedGateTests(unittest.TestCase):
    def test_limit_zero_missing_and_report_only(self):
        old = {"mutable": {"p95_ns": 10, "p99_ns": 20, "setup_p95_ns": 5,
                           "peak_rss_bytes": 100, "iterator_peak_bytes": 0}}
        new = copy.deepcopy(old)
        new["mutable"]["p99_ns"] = 30
        new["mutable"]["iterator_peak_bytes"] = 1
        del new["mutable"]["peak_rss_bytes"]
        comparisons, violations = compare_medians(new, old, 1.2)
        self.assertEqual(len(violations), 3)
        self.assertEqual(comparisons["mutable"]["p99_ns"]["ratio"], 1.5)
        self.assertEqual(compare_medians(new, old)[1], [])
        self.assertEqual(compare_medians(old, old, 1)[1], [])

    def test_missing_mode_rejected(self):
        with self.assertRaises(ValueError):
            compare_medians({"get": {}}, {"write": {}}, 1.2)

    def test_full_scan_uses_first_pass_and_whole_warm_scan(self):
        old = {"scan": {"p50_ns": 100, "warm_scan_ns": 100, "setup_p95_ns": 20,
                        "peak_rss_bytes": 100, "iterator_peak_bytes": 1}}
        new = copy.deepcopy(old)
        new["scan"]["warm_scan_ns"] = 125
        new["scan"]["p99_ns"] = 100000
        self.assertEqual(len(compare_medians(new, old, 1.2)[1]), 1)


if __name__ == "__main__":
    unittest.main()
