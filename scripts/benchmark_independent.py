#!/usr/bin/env python3
"""Run the same ForgeDB scalability workload on Windows and Linux.

The benchmark executable reports p50/p95/p99 latency and iterator peak bytes.
This runner adds machine/toolchain metadata and preserves every raw trial so
results can be compared without treating shared CI hardware as a release gate.
"""
from __future__ import annotations

import argparse
import hashlib
import json
import math
import os
import platform
import re
import statistics
import subprocess
import sys
import tempfile
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

from benchmark_soak import peak_rss_bytes, total_memory_bytes, processor_model, filesystem_type
from benchmark_process import run_monitored
from benchmark_cache import evict_sst_pages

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


def run_trial(command: list[str], cwd: Path = ROOT, verified_cold=False, data_root=None):
    rss = None
    receipts = []
    private_root = None

    def marker(line, child):
        nonlocal rss
        if line.startswith("COLD_READY="):
            if not verified_cold or receipts:
                raise RuntimeError("unexpected cold marker")
            receipts.append(evict_sst_pages(Path(line.split("=", 1)[1]), private_root))
            child.stdin.write("go\n")
            child.stdin.flush()
        elif line == "RSS_READY":
            if rss is not None:
                raise RuntimeError("duplicate RSS marker")
            rss = peak_rss_bytes(child.pid)
            if rss is None or rss <= 0:
                raise RuntimeError("peak RSS unavailable at workload boundary")
            child.stdin.write("go\n")
            child.stdin.flush()

    with tempfile.TemporaryDirectory(prefix="forgedb-independent-", dir=data_root) as private:
        private_root = Path(private)
        stdout, _ = run_monitored(
            command + ["rss-handshake", private, "verified-cold" if verified_cold else "normal"],
            cwd, 600, peak_rss_bytes, marker,
        )
    if verified_cold and len(receipts) != 1:
        raise RuntimeError("missing verified cold receipt")
    if rss is None:
        raise RuntimeError("benchmark missing RSS handshake")
    return stdout, "", rss, receipts



def compare_medians(candidate, baseline, gate_ratio=None):
    """Report all paired metrics, and optionally fail closed on missing/regressed values."""
    if not candidate or set(candidate) != set(baseline):
        raise ValueError("paired modes differ or are empty")
    comparisons = {}
    violations = []
    for mode, current_metrics in candidate.items():
        previous_metrics = baseline[mode]
        full_scan = mode in {"scan", "reverse", "sst_scan", "sst_reverse"}
        fields = ["p50_ns", "warm_scan_ns", "setup_p95_ns"] if full_scan else ["p95_ns", "p99_ns"]
        if not full_scan and mode in {"mutable", "sst", "range", "sst_range"}:
            fields.append("setup_p95_ns")
        fields.extend(["peak_rss_bytes", "iterator_peak_bytes"])
        comparisons[mode] = {}
        for field in fields:
            current, previous = current_metrics.get(field), previous_metrics.get(field)
            ratio = current / previous if current is not None and previous else None
            comparisons[mode][field] = {"candidate": current, "baseline": previous, "ratio": ratio}
            if gate_ratio is not None:
                if current is None or previous is None:
                    violations.append(f"{mode}/{field}: missing measurable value")
                elif (previous == 0 and current > 0) or (ratio is not None and ratio > gate_ratio):
                    violations.append(f"{mode}/{field}: {current} vs {previous} (limit {gate_ratio}x)")
    return comparisons, violations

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
    parser.add_argument("--data-root", type=Path, help="Existing scratch filesystem (verified cold defaults to target, not tmpfs)")
    parser.add_argument("--gate-ratio", type=float, help="Explicit approved maximum median candidate/baseline ratio; requires paired trials")
    parser.add_argument("--verified-cold", action="store_true", help="Linux SST full scans with mincore-verified first pass")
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

    data_root = (args.data_root or (ROOT / "target" if args.verified_cold else Path(tempfile.gettempdir()))).resolve()
    if not data_root.is_dir():
        parser.error("--data-root must be an existing directory")
    if args.gate_ratio is not None and (len(roots) != 2 or args.trials < 3 or
            not math.isfinite(args.gate_ratio) or args.gate_ratio < 1):
        parser.error("--gate-ratio requires a paired baseline, >=3 trials and a finite ratio >=1")

    raw_by_root: list[list[dict[str, Any]]] = [[] for _ in roots]
    aggregates_by_root: list[dict[str, dict[str, float]]] = [{} for _ in roots]
    modes = tuple(dict.fromkeys(args.mode)) if args.mode else MODES
    if args.verified_cold and (platform.system() != "Linux" or set(modes) - {"sst_scan", "sst_reverse"}):
        parser.error("--verified-cold requires Linux and only sst_scan/sst_reverse")
    for mode in modes:
        samples: list[list[dict[str, int]]] = [[] for _ in roots]
        rss_samples: list[list[int]] = [[] for _ in roots]
        for trial in range(1, args.trials + 1):
            # Run adjacent candidate/baseline trials in alternating order.
            # This avoids confounding a whole variant with changing host load.
            order = range(len(roots)) if trial % 2 else reversed(range(len(roots)))
            for execution_order, index in enumerate(order, start=1):
                stdout, stderr, rss, receipts = run_trial(
                    [str(executables[index]), mode, str(args.rows), str(args.queries)],
                    cwd=roots[index], verified_cold=args.verified_cold, data_root=data_root,
                )
                metrics = parse_metrics(stdout)
                if rss is not None:
                    rss_samples[index].append(rss)
                samples[index].append(metrics)
                raw_by_root[index].append({
                    "mode": mode, "trial": trial, "execution_order": execution_order,
                    "metrics": metrics, "stdout": stdout.strip(), "stderr": stderr.strip(),
                    "peak_rss_bytes": rss, "cold_cache_receipts": receipts,
                })
        for index, variant_samples in enumerate(samples):
            aggregates_by_root[index][mode] = {
                key: statistics.median(sample[key] for sample in variant_samples)
                for key in variant_samples[0]
            }
            if len(rss_samples[index]) == len(variant_samples):
                aggregates_by_root[index][mode]["peak_rss_bytes"] = statistics.median(rss_samples[index])

    comparisons, violations = ({}, [])
    if len(roots) == 2:
        comparisons, violations = compare_medians(aggregates_by_root[0], aggregates_by_root[1], args.gate_ratio)

    for index, root in enumerate(roots):
        commit = command_output(["git", "rev-parse", "HEAD"], cwd=root)

        report = {
            "schema_version": 2,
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
                "cache_state": "verified nonresident private SST pages before first pass" if args.verified_cold else "uncontrolled OS cache",
                "data_root": str(data_root),
                "data_filesystem": filesystem_type(data_root),
            },
            "environment": {
                "os": platform.platform(),
                "system": platform.system(),
                "release": platform.release(),
                "machine": platform.machine(),
                "processor": processor_model() or "unavailable",
                "logical_cpu_count": os.cpu_count(),
                "total_memory_bytes": total_memory_bytes(),
                "python": sys.version.split()[0],
                "rustc": command_output(["rustc", "--version"], cwd=root),
                "cargo": command_output(["cargo", "--version"], cwd=root),
            },
            "median_metrics": aggregates_by_root[index],
            "trials": raw_by_root[index],
            "paired_comparison": comparisons,
            "gate_ratio": args.gate_ratio,
            "gate_violations": violations,
            "notes": [
                "Shared-runner results are report-only unless an explicit approved --gate-ratio is supplied.",
                "Candidate and baseline trials alternate on the same host." if len(roots) == 2 else "Standalone measurements without a paired baseline.",
                "iterator_peak_bytes is reported by ForgeDB's ResourceGovernor.",
                "Peak RSS is read from the live child high-water counter at the workload boundary; cleanup excluded. stdout includes stderr.",
                "Setup time measures iterator construction only, before consuming the first row.",
                "Full scans include a second warm pass; warm_scan_ns includes setup, warm_iteration_ns excludes it. Full-scan p95/p99 are identical single-pass measurements, not tail estimates.",
                "Range workloads scan up to 32 contiguous rows, in alternating directions; write measures NoSync PUT for every row (verification is untimed).",
                "Verified mode checks nonresident SST pages after reopen; other modes do not control OS page cache.",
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
    for violation in violations:
        print(f"BENCHMARK_GATE_FAILED: {violation}", file=sys.stderr)
    return 1 if violations else 0


if __name__ == "__main__":
    raise SystemExit(main())
