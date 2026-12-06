"""Compare identical focused workloads; Linux RSS from getrusage, not allocator estimates."""
import argparse
import json
import re
import shutil
import statistics
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
EXAMPLE = Path("crates/forgedb/examples/scalability_bench.rs")


def run_bench(root, rows, trials):
    subprocess.run(["cargo", "build", "--locked", "--release", "-p", "forgedb",
                    "--example", "scalability_bench"], cwd=root, check=True)
    exe = root / "target/release/examples/scalability_bench"
    result = {}
    for mode in ("mutable", "sst", "txn"):
        samples = []
        for _ in range(trials):
            # One subprocess per measurement keeps maximum RSS per child, not cumulative.
            code = ("import resource,subprocess,sys;"
                    "subprocess.run(sys.argv[1:],check=True);"
                    "print('max_rss_kib='+str(resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss))")
            output = subprocess.check_output(
                ["python3", "-c", code, str(exe), mode, str(rows), "2000" if mode == "txn" else "200"],
                text=True)
            samples.append({key: int(value) for key, value in re.findall(r"(\w+)=(\d+)", output)})
        result[mode] = {key: statistics.median(sample[key] for sample in samples)
                        for key in samples[0]}
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", default="v1.5.0")
    parser.add_argument("--rows", type=int, default=20_000)
    parser.add_argument("--trials", type=int, default=3)
    parser.add_argument("--gate", action="store_true", help="Reject focused latency/memory regressions vs baseline")
    args = parser.parse_args()
    if not 1000 <= args.rows <= 100_000 or not 1 <= args.trials <= 20:
        parser.error("rows 1000..100000 and trials 1..20")
    with tempfile.TemporaryDirectory(prefix="forgedb-bench-baseline-") as temp:
        old = Path(temp) / "old"
        subprocess.run(["git", "worktree", "add", "--detach", str(old), args.baseline], cwd=ROOT, check=True, stdout=sys.stderr)
        try:
            shutil.copyfile(ROOT / EXAMPLE, old / EXAMPLE)
            baseline = run_bench(old, args.rows, args.trials)
        finally:
            subprocess.run(["git", "worktree", "remove", "--force", str(old)], cwd=ROOT, check=True, stdout=sys.stderr)
    current = run_bench(ROOT, args.rows, args.trials)
    print(json.dumps({"baseline_tag": args.baseline, "baseline": baseline, "current": current}, indent=2))
    if args.gate:
        for mode, old in baseline.items():
            new = current[mode]
            # Relative thresholds are deliberately conservative on shared CI runners.
            for metric, ratio in (("p95_ns", 1.15), ("p99_ns", 1.25), ("max_rss_kib", 1.30),
                                  ("iterator_peak_bytes", 1.0)):
                if new[metric] > old[metric] * ratio:
                    raise SystemExit(f"Regression: {mode} {metric}: {new[metric]} vs {old[metric]}")


if __name__ == "__main__":
    main()
