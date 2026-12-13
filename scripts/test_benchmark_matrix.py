"""Protocol and regression guard tests. No databases required."""

import copy
from pathlib import Path
import tempfile
import unittest

from benchmark_matrix import compare, report


def sample():
    values = dict(
        engine="forge",
        rows=100,
        case="C",
        threads=1,
        cache="warm",
        operations=500,
        seconds=0,
        ops_s=500,
        p50_ns=430,
        p95_ns=450,
        p99_ns=500,
        p999_ns=560,
        peak_kib=100,
        read_bytes=0,
        write_bytes=0,
        cpu_pct=90,
        read_amp=0,
        write_amp=None,
        space_amp=1.5,
    )
    return dict(
        complete=True,
        protocol=1,
        revision="test",
        host={"cpu": "test"},
        plan={"trials": 3},
        results=[dict(values, trial=i) for i in [1, 2, 3]],
    )


class MatrixTest(unittest.TestCase):
    def test_median_ignores_outlier_and_detects_regressions(self):
        old = sample()
        new = copy.deepcopy(old)
        new["results"][0].update(ops_s=1, p99_ns=700, peak_kib=120)
        self.assertEqual(compare(old, new, 0.15), [])
        new["results"][1].update(ops_s=1, p99_ns=700, peak_kib=120)
        self.assertEqual(len(compare(old, new, 0.15)), 3)

    def test_incomplete_or_different_data_fails_closed(self):
        for field in ("host", "plan", "complete", "protocol"):
            new = sample()
            new[field] = None
            with self.assertRaises(ValueError):
                compare(sample(), new, 0.15)
        new = sample()
        new["results"].pop()
        with self.assertRaises(ValueError):
            compare(sample(), new, 0.15)
        new = sample()
        new["results"][0]["cache"] = "cold"
        with self.assertRaises(ValueError):
            compare(sample(), new, 0.15)

    def test_html_report(self):
        with tempfile.TemporaryDirectory() as d:
            base = Path(d) / "report"
            report(sample(), base)
            self.assertTrue(base.with_suffix(".json").is_file())
            html = base.with_suffix(".html").read_text(encoding="utf-8")
            self.assertIn("P99.9", html)
            self.assertIn("forge", html)
            self.assertIn('class="bar"', html)


if __name__ == "__main__":
    unittest.main()
