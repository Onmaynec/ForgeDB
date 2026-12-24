#!/usr/bin/env python3
"""Run the same ForgeDB scalability workload on Windows and Linux.

The benchmark executable reports p50/p95/p99 latency and iterator peak bytes.
This runner adds machine/toolchain metadata and preserves every raw trial so
results can be compared without treating shared CI hardware as a release gate.
"""
from __future__ import annotations

import argparse
import ctypes
import hashlib
import json
import os
import platform
import re
import statistics
import subprocess
import sys
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

from benchmark_soak import peak_rss_bytes

ROOT = Path(__file__).resolve().parents[1]
METRIC_PATTERN = re.compile(r"\b(p50_ns|p95_ns|p99_ns|iterator_peak_bytes|setup_p50_ns|setup_p95_ns|setup_p99_ns|warm_setup_ns|warm_scan_ns|warm_iteration_ns)=(\d+)")


MODES = (
    "mutable",
    "sst",
    "txn",
    "get",
    "sst_get",
    "multi",
    "sst_multi",
    "scan",
    "reverse",
    "sst_scan",
    "sst_reverse",
    "range",
    "sst_range",
    "write",
)

def command_output(command: list[str], cwd: Path = ROOT) -> str:
    try:
        return subprocess.check_output(
            command, cwd=cwd, text=True, stderr=subprocess.STDOUT
        ).strip()
    except (OSError, subprocess.CalledProcessError) as error:
        return f"unavailable: {error}"


def total_memory_bytes() -> int | None:
    if os.name == "nt":
        class MemoryStatusEx(ctypes.Structure):
            _fields_ = [
                ("dwLength", ctypes.c_ulong),
                ("dwMemoryLoad", ctypes.c_ulong),
                ("ullTotalPhys", ctypes.c_ulonglong),
                ("ullAvailPhys", ctypes.c_ulonglong),
                ("ullTotalPageFile", ctypes.c_ulonglong),
                ("ullAvailPageFile", ctypes.c_ulonglong),
                ("ullTotalVirtual", ctypes.c_ulonglong),
                ("ullAvailVirtual", ctypes.c_ulonglong),
                ("ullAvailExtendedVirtual", ctypes.c_ulonglong),
            ]

        status = MemoryStatusEx()
        status.dwLength = ctypes.sizeof(status)
        if ctypes.windll.kernel32.GlobalMemoryStatusEx(ctypes.byref(status)):
            return int(status.ullTotalPhys)
        return None

    try:
        for line in Path("/proc/meminfo").read_text(encoding="ascii").splitlines():
            if line.startswith("MemTotal:"):
                return int(line.split()[1]) * 1024
    except (OSError, ValueError, IndexError):
        pass

    try:
        return int(os.sysconf("SC_PAGE_SIZE") * os.sysconf("SC_PHYS_PAGES"))
    except (AttributeError, OSError, ValueError):
        return None


def parse_metrics(output: str) -> dict[str, int]:
    metrics = {key: int(value) for key, value in METRIC_PATTERN.findall(output)}
    required = {"p50_ns", "p95_ns", "p99_ns", "iterator_peak_bytes"}
    missing = required.difference(metrics)
    if missing:
        raise RuntimeError(
            "benchmark output is missing metrics "
            + ", ".join(sorted(missing))
            + f": {output!r}"
        )
    return metrics


def run_trial(command: list[str], cwd: Path = ROOT) -> tuple[str, str, int | None]:
    with subprocess.Popen(command, cwd=cwd, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
                          text=True, encoding="utf-8", errors="replace") as process:
        peak = 0
        while True:
            observed = peak_rss_bytes(process.pid)
            if observed is not None:
                peak = max(peak, observed)
            try:
                stdout, stderr = process.communicate(timeout=0.02)
                break
            except subprocess.TimeoutExpired:
                continue
        if process.returncode != 0:
            raise subprocess.CalledProcessError(process.returncode, command, stdout, stderr)
        return stdout, stderr, peak or None


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rows", type=int, default=20_000)
    parser.add_argument("--queries", type=int, default=500)
    parser.add_argument("--trials", type=int, default=5)
    parser.add_argument(
        "--output",
        type=Path,
        default=Path("target/independent-benchmarks.json"),
    )
    parser.add_argument("--mode", action="append", choices=MODES, help="Run only the selected workload; repeatable")
    parser.add_argument("--baseline-root", type=Path, help="Separate baseline checkout with identical harness")
    parser.add_argument("--baseline-output", type=Path, help="Baseline report path relative to candidate checkout")
    args = parser.parse_args()
    if not 1_000 <= args.rows <= 100_000:
        parser.error("--rows must be in 1000..100000")
    if not 1 <= args.queries <= 100_000:
        parser.error("--queries must be in 1..100000")
    if not 1 <= args.trials <= 20:
        parser.error("--trials must be in 1..20")

    if (args.baseline_root is None) != (args.baseline_output is None):
        parser.error("--baseline-root and --baseline-output must be supplied together")
    roots = [ROOT]
    outputs = [args.output]
    if args.baseline_root is not None:
        baseline = args.baseline_root.resolve()
        if baseline == ROOT:
            parser.error("baseline must be a separate checkout")
        roots.append(baseline)
        outputs.append(args.baseline_output)
    harness = Path("crates/forgedb/examples/scalability_bench.rs")
    harness_hashes = [hashlib.sha256((root / harness).read_bytes()).hexdigest() for root in roots]
    if len(set(harness_hashes)) != 1:
        raise RuntimeError("candidate and baseline benchmark harnesses differ")
    executables = []
    for root in roots:
        subprocess.run(
            ["cargo", "build", "--locked", "--release", "-p", "forgedb", "--example", "scalability_bench"],
            cwd=root, check=True,
        )
        executable = root / "target" / "release" / "examples" / (
            "scalability_bench.exe" if os.name == "nt" else "scalability_bench"
        )
        if not executable.is_file():
            raise FileNotFoundError(f"benchmark executable was not produced: {executable}")
        executables.append(executable)

    raw_by_root: list[list[dict[str, Any]]] = [[] for _ in roots]
    aggregates_by_root: list[dict[str, dict[str, float]]] = [{} for _ in roots]
    modes = tuple(dict.fromkeys(args.mode)) if args.mode else MODES
    for mode in modes:
        samples: list[list[dict[str, int]]] = [[] for _ in roots]
        rss_samples: list[list[int]] = [[] for _ in roots]
        for trial in range(1, args.trials + 1):
            # Run adjacent candidate/baseline trials in alternating order.
            # This avoids confounding a whole variant with changing host load.
            order = range(len(roots)) if trial % 2 else reversed(range(len(roots)))
            for execution_order, index in enumerate(order, start=1):
                stdout, stderr, rss = run_trial(
                    [str(executables[index]), mode, str(args.rows), str(args.queries)],
                    cwd=roots[index],
                )
                metrics = parse_metrics(stdout)
                if rss is not None:
                    rss_samples[index].append(rss)
                samples[index].append(metrics)
                raw_by_root[index].append({
                    "mode": mode, "trial": trial, "execution_order": execution_order,
                    "metrics": metrics, "stdout": stdout.strip(), "stderr": stderr.strip(),
                    "peak_rss_bytes": rss,
                })
        for index, variant_samples in enumerate(samples):
            aggregates_by_root[index][mode] = {
                key: statistics.median(sample[key] for sample in variant_samples)
                for key in variant_samples[0]
            }
            if len(rss_samples[index]) == len(variant_samples):
                aggregates_by_root[index][mode]["peak_rss_bytes"] = statistics.median(rss_samples[index])

    for index, root in enumerate(roots):
        commit = command_output(["git", "rev-parse", "HEAD"], cwd=root)

        report = {
            "schema_version": 1,
            "generated_at": datetime.now(timezone.utc).isoformat(),
            "commit": commit,
            "worktree_dirty": bool(command_output(["git", "status", "--porcelain"], cwd=root)),
            "benchmark_binary_sha256": hashlib.sha256(executables[index].read_bytes()).hexdigest(),
            "harness_sha256": harness_hashes[index],
            "workload": {
                "rows": args.rows,
                "queries_per_trial": args.queries,
                "trials_per_mode": args.trials,
                "modes": list(modes),
            },
            "environment": {
                "os": platform.platform(),
                "system": platform.system(),
                "release": platform.release(),
                "machine": platform.machine(),
                "processor": platform.processor() or "unavailable",
                "logical_cpu_count": os.cpu_count(),
                "total_memory_bytes": total_memory_bytes(),
                "python": sys.version.split()[0],
                "rustc": command_output(["rustc", "--version"], cwd=root),
                "cargo": command_output(["cargo", "--version"], cwd=root),
            },
            "median_metrics": aggregates_by_root[index],
            "trials": raw_by_root[index],
            "notes": [
                "This is a measurement artifact, not a shared-runner performance gate.",
                "Candidate and baseline trials alternate on the same host." if len(roots) == 2 else "Standalone measurements without a paired baseline.",
                "iterator_peak_bytes is reported by ForgeDB's ResourceGovernor.",
                "Peak RSS samples include database construction and workload; missing samples are null.",
                "Setup time measures iterator construction only, before consuming the first row.",
                "Full scans include a second warm pass; warm_scan_ns includes setup, warm_iteration_ns excludes it. OS page cache before the first pass is uncontrolled.",
                "Range workloads scan up to 32 contiguous rows, in alternating directions; write measures NoSync PUT for every row (verification is untimed).",
                "These are not OS-cold scans.",
                "Compare results only with matching workload, durability and host conditions.",
            ],
        }

        output = outputs[index] if outputs[index].is_absolute() else ROOT / outputs[index]
        output.parent.mkdir(parents=True, exist_ok=True)
        output.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
        print(f"benchmark_report={output}")
        for mode, metrics in aggregates_by_root[index].items():
            print(
                f"{mode}: p95_ns={int(metrics['p95_ns'])} "
                f"p99_ns={int(metrics['p99_ns'])} "
                f"iterator_peak_bytes={int(metrics['iterator_peak_bytes'])}"
            )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
