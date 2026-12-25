import subprocess
import sys
import unittest
from pathlib import Path

from benchmark_process import run_monitored


class ProcessMonitorTests(unittest.TestCase):
    def test_child_pauses_until_live_counter_is_read(self):
        observations = []

        def marker(line, child):
            if line == "READY":
                self.assertIsNone(child.poll())
                observations.append(child.pid)
                child.stdin.write("go\n")
                child.stdin.flush()

        output, peak = run_monitored(
            [sys.executable, "-c", "print('READY',flush=True); assert input() == 'go'; print('DONE')"],
            Path.cwd(), 10, lambda pid: 12345, marker,
        )
        self.assertEqual(len(observations), 1)
        self.assertEqual(peak, 12345)
        self.assertIn("DONE", output)

    def test_timeout_and_child_error_are_not_success(self):
        with self.assertRaises(TimeoutError):
            run_monitored([sys.executable, "-c", "input()"], Path.cwd(), 0.1, lambda pid: 1)
        with self.assertRaises(subprocess.CalledProcessError):
            run_monitored([sys.executable, "-c", "raise SystemExit(4)"], Path.cwd(), 10, lambda pid: 1)


if __name__ == "__main__":
    unittest.main()
