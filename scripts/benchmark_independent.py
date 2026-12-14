#!/usr/bin/env python3
"""Run the same ForgeDB scalability workload on Windows and Linux.

The benchmark executable reports p50/p95/p99 latency and iterator peak bytes.
This runner adds machine/toolchain metadata and preserves every raw trial so
results can be compared without treating shared CI hardware as a release gate.
"""
from __future__ import annotations

import argparse
import ctypes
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

ROOT = Path(__file__).resolve().parents[1]
METRIC_PATTERN = re.compile(r"(p50_ns|p95_ns|p99_ns|iterator_peak_bytes)=(\d+)")


def command_output(command: list[str]) -> str:
    try:
        return subprocess.check_output(
            command, cwd=ROOT, text=True, stderr=subprocess.STDOUT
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
    args = parser.parse_args()
    if not 1_000 <= args.rows <= 100_000:
        parser.error("--rows must be in 1000..100000")
    if not 1 <= args.queries <= 100_000:
        parser.error("--queries must be in 1..100000")
    if not 1 <= args.trials <= 20:
        parser.error("--trials must be in 1..20")

    subprocess.run(
        [
            "cargo",
            "build",
            "--locked",
            "--release",
            "-p",
            "forgedb",
            "--example",
            "scalability_bench",
        ],
        cwd=ROOT,
        check=True,
    )
    executable = ROOT / "target" / "release" / "examples" / (
        "scalability_bench.exe" if os.name == "nt" else "scalability_bench"
    )
    if not executable.is_file():
        raise FileNotFoundError(f"benchmark executable was not produced: {executable}")

    raw_trials: list[dict[str, Any]] = []
    aggregates: dict[str, dict[str, float]] = {}
    modes = (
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
    )
    for mode in modes:
        samples: list[dict[str, int]] = []
        for trial in range(1, args.trials + 1):
            completed = subprocess.run(
                [str(executable), mode, str(args.rows), str(args.queries)],
                cwd=ROOT,
                check=True,
                capture_output=True,
                text=True,
            )
            metrics = parse_metrics(completed.stdout)
            samples.append(metrics)
            raw_trials.append(
                {
                    "mode": mode,
                    "trial": trial,
                    "metrics": metrics,
                    "stdout": completed.stdout.strip(),
                    "stderr": completed.stderr.strip(),
                }
            )
        aggregates[mode] = {
            key: statistics.median(sample[key] for sample in samples)
            for key in samples[0]
        }

    try:
        commit = command_output(["git", "rev-parse", "HEAD"])
    except Exception:  # noqa: BLE001 - metadata must not hide benchmark output
        commit = "unavailable"

    report = {
        "schema_version": 1,
        "generated_at": datetime.now(timezone.utc).isoformat(),
        "commit": commit,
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
            "rustc": command_output(["rustc", "--version"]),
            "cargo": command_output(["cargo", "--version"]),
        },
        "median_metrics": aggregates,
        "trials": raw_trials,
        "notes": [
            "This is a measurement artifact, not a shared-runner performance gate.",
            "iterator_peak_bytes is reported by ForgeDB's ResourceGovernor.",
            "Compare results only with matching workload, durability and host conditions.",
        ],
    }

    output = args.output if args.output.is_absolute() else ROOT / args.output
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
    print(f"benchmark_report={output}")
    for mode, metrics in aggregates.items():
        print(
            f"{mode}: p95_ns={int(metrics['p95_ns'])} "
            f"p99_ns={int(metrics['p99_ns'])} "
            f"iterator_peak_bytes={int(metrics['iterator_peak_bytes'])}"
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
