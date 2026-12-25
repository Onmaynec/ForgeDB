#!/usr/bin/env python3
"""Run the bounded churn workload and record latency, amplification and peak RSS."""
from __future__ import annotations

import argparse
import ctypes
import json
import math
import os
import platform
import re
import subprocess
import sys
import tempfile
import time
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

from benchmark_cache import evict_sst_pages
from benchmark_process import run_monitored

ROOT = Path(__file__).resolve().parents[1]
METRIC_PATTERN = re.compile(r"([a-zA-Z][a-zA-Z0-9_]*)=([0-9]+(?:\.[0-9]+)?)")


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


def processor_model() -> str | None:
    if platform.system() == "Linux":
        try:
            for line in Path("/proc/cpuinfo").read_text(encoding="utf-8").splitlines():
                name, separator, value = line.partition(":")
                if separator and name.strip() == "model name":
                    return value.strip() or None
        except OSError:
            pass
    return os.environ.get("PROCESSOR_IDENTIFIER") or platform.processor() or None


def filesystem_type(root: Path) -> str | None:
    if os.name == "nt":
        # Get the actual mount point, not just the drive letter, which may
        # describe a different filesystem for directory-mounted volumes.
        from ctypes import wintypes

        kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
        volume_path = ctypes.create_unicode_buffer(32768)
        fs_name = ctypes.create_unicode_buffer(256)
        get_path = kernel32.GetVolumePathNameW
        get_path.argtypes = [wintypes.LPCWSTR, wintypes.LPWSTR, wintypes.DWORD]
        get_path.restype = wintypes.BOOL
        get_info = kernel32.GetVolumeInformationW
        get_info.argtypes = [
            wintypes.LPCWSTR, wintypes.LPWSTR, wintypes.DWORD,
            ctypes.POINTER(wintypes.DWORD), ctypes.POINTER(wintypes.DWORD),
            ctypes.POINTER(wintypes.DWORD), wintypes.LPWSTR, wintypes.DWORD,
        ]
        get_info.restype = wintypes.BOOL
        if get_path(str(root), volume_path, len(volume_path)) and get_info(
            volume_path.value, None, 0, None, None, None, fs_name, len(fs_name)
        ):
            return fs_name.value or None
        return None
    if platform.system() == "Linux":
        value = command_output(["stat", "-f", "-c", "%T", "--", str(root)])
        return None if value.startswith("unavailable:") else value or None
    return None


def linux_rss_bytes(pid: int) -> int | None:
    try:
        for line in Path(f"/proc/{pid}/status").read_text(encoding="ascii").splitlines():
            if line.startswith(("VmHWM:", "VmRSS:")):
                return int(line.split()[1]) * 1024
    except (OSError, ValueError, IndexError):
        return None
    return None


def windows_rss_bytes(pid: int) -> int | None:
    class ProcessMemoryCountersEx(ctypes.Structure):
        _fields_ = [
            ("cb", ctypes.c_ulong),
            ("PageFaultCount", ctypes.c_ulong),
            ("PeakWorkingSetSize", ctypes.c_size_t),
            ("WorkingSetSize", ctypes.c_size_t),
            ("QuotaPeakPagedPoolUsage", ctypes.c_size_t),
            ("QuotaPagedPoolUsage", ctypes.c_size_t),
            ("QuotaPeakNonPagedPoolUsage", ctypes.c_size_t),
            ("QuotaNonPagedPoolUsage", ctypes.c_size_t),
            ("PagefileUsage", ctypes.c_size_t),
            ("PeakPagefileUsage", ctypes.c_size_t),
            ("PrivateUsage", ctypes.c_size_t),
        ]

    kernel32 = ctypes.WinDLL("kernel32", use_last_error=True)
    psapi = ctypes.WinDLL("psapi", use_last_error=True)
    kernel32.OpenProcess.argtypes = [ctypes.c_ulong, ctypes.c_int, ctypes.c_ulong]
    kernel32.OpenProcess.restype = ctypes.c_void_p
    kernel32.CloseHandle.argtypes = [ctypes.c_void_p]
    psapi.GetProcessMemoryInfo.argtypes = [
        ctypes.c_void_p,
        ctypes.POINTER(ProcessMemoryCountersEx),
        ctypes.c_ulong,
    ]
    psapi.GetProcessMemoryInfo.restype = ctypes.c_int

    handle = kernel32.OpenProcess(0x0400 | 0x0010, False, pid)
    if not handle:
        return None
    try:
        counters = ProcessMemoryCountersEx()
        counters.cb = ctypes.sizeof(counters)
        if psapi.GetProcessMemoryInfo(handle, ctypes.byref(counters), counters.cb):
            return int(counters.PeakWorkingSetSize)
    finally:
        kernel32.CloseHandle(handle)
    return None


def peak_rss_bytes(pid: int) -> int | None:
    if os.name == "nt":
        return windows_rss_bytes(pid)
    return linux_rss_bytes(pid)


def parse_metrics(output: str) -> dict[str, int | float]:
    metrics: dict[str, int | float] = {}
    for key, raw in METRIC_PATTERN.findall(output):
        value = float(raw) if "." in raw else int(raw)
        metrics[key] = value
    required = {
        "operations",
        "p95_batch_ns",
        "p99_batch_ns",
        "committed_payload_bytes",
        "flush_output_bytes",
        "compaction_input_bytes",
        "compaction_output_bytes",
        "live_sst_bytes",
        "sst_write_amp",
        "merge_read_amp",
        "live_sst_space_amp",
    }
    missing = required.difference(metrics)
    if missing:
        raise RuntimeError(
            "churn benchmark output is missing metrics "
            + ", ".join(sorted(missing))
            + f": {output!r}"
        )
    return metrics


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--rows", type=int, default=65_536)
    parser.add_argument("--value-bytes", type=int, default=512)
    parser.add_argument("--seconds", type=int, default=3_600)
    parser.add_argument("--data-root", type=Path, default=Path(tempfile.gettempdir()))
    parser.add_argument("--setup-grace-seconds", type=int, default=600)
    parser.add_argument("--durability", choices=("sync", "no-sync"), default="no-sync")
    parser.add_argument("--require-cold-cache", action="store_true", help="Linux: verify all private SST pages nonresident before each live-key probe")
    parser.add_argument("--max-rss-mb", type=float, default=0.0)
    parser.add_argument("--max-p95-batch-ms", type=float, default=0.0)
    parser.add_argument("--max-p99-batch-ms", type=float, default=0.0)
    parser.add_argument("--max-sst-write-amp", type=float, default=0.0)
    parser.add_argument("--max-merge-read-amp", type=float, default=0.0)
    parser.add_argument("--max-live-space-amp", type=float, default=0.0)
    parser.add_argument("--output", type=Path, default=Path("target/soak-report.json"))
    args = parser.parse_args()
    if not 1_024 <= args.rows <= 1_000_000:
        parser.error("--rows must be in 1024..1000000")
    if not 1 <= args.value_bytes <= 1_048_576:
        parser.error("--value-bytes must be in 1..1048576")
    if not 1 <= args.seconds <= 86_400:
        parser.error("--seconds must be in 1..86400")
    if not 60 <= args.setup_grace_seconds <= 14_400:
        parser.error("--setup-grace-seconds must be in 60..14400")
    if args.require_cold_cache and platform.system() != "Linux":
        parser.error("--require-cold-cache needs Linux mincore")
    data_root = args.data_root.resolve()
    if not data_root.is_dir():
        parser.error("--data-root must be an existing directory")
    for name in (
        "max_rss_mb",
        "max_p95_batch_ms",
        "max_p99_batch_ms",
        "max_sst_write_amp",
        "max_merge_read_amp",
        "max_live_space_amp",
    ):
        value = getattr(args, name)
        if not math.isfinite(value) or value < 0:
            parser.error(f"--{name.replace('_', '-')} must be finite and >= 0 (0 disables the gate)")

    subprocess.run(
        [
            "cargo",
            "build",
            "--locked",
            "--release",
            "-p",
            "forgedb",
            "--example",
            "churn_bench",
        ],
        cwd=ROOT,
        check=True,
    )
    executable = ROOT / "target" / "release" / "examples" / (
        "churn_bench.exe" if os.name == "nt" else "churn_bench"
    )
    if not executable.is_file():
        raise FileNotFoundError(f"churn benchmark executable was not produced: {executable}")

    cold_receipts = []
    peak_rss = None
    with tempfile.TemporaryDirectory(prefix="forgedb-soak-", dir=data_root) as private:
        command = [
            str(executable), str(args.rows), str(args.value_bytes), str(args.seconds),
            private, args.durability, "verified-cold" if args.require_cold_cache else "monitored",
        ]

        def marker(line, child):
            nonlocal peak_rss
            if line.startswith("COLD_READY="):
                if not args.require_cold_cache or len(cold_receipts) >= 3:
                    raise RuntimeError("unexpected cold-cache marker")
                cold_receipts.append(evict_sst_pages(Path(line.split("=", 1)[1]), Path(private)))
            elif line == "RSS_READY":
                if peak_rss is not None:
                    raise RuntimeError("duplicate RSS marker")
                peak_rss = peak_rss_bytes(child.pid)
                if peak_rss is None or peak_rss <= 0:
                    raise RuntimeError("peak RSS unavailable at workload boundary")
            else:
                return
            child.stdin.write("go\n")
            child.stdin.flush()

        started = time.monotonic()
        output, _ = run_monitored(command, ROOT, args.seconds + args.setup_grace_seconds,
                                  peak_rss_bytes, marker)
        elapsed = time.monotonic() - started
    if not peak_rss:
        raise RuntimeError("missing RSS handshake")
    if args.require_cold_cache and len(cold_receipts) != 3:
        raise RuntimeError("missing verified cold live-key probes")

    metrics = parse_metrics(output)
    if metrics.get("churn_elapsed_ms", 0) < args.seconds * 1000 or not metrics.get("batch_samples"):
        raise RuntimeError("incomplete sustained workload")
    if args.require_cold_cache and metrics.get("cold_probes") != len(cold_receipts):
        raise RuntimeError("cold probe count mismatch")

    gates = {
        "max_rss_mb": args.max_rss_mb,
        "max_p95_batch_ms": args.max_p95_batch_ms,
        "max_p99_batch_ms": args.max_p99_batch_ms,
        "max_sst_write_amp": args.max_sst_write_amp,
        "max_merge_read_amp": args.max_merge_read_amp,
        "max_live_space_amp": args.max_live_space_amp,
    }
    observed = {
        "max_rss_mb": (peak_rss / (1024 * 1024)) if peak_rss else None,
        "max_p95_batch_ms": float(metrics["p95_batch_ns"]) / 1_000_000,
        "max_p99_batch_ms": float(metrics["p99_batch_ns"]) / 1_000_000,
        "max_sst_write_amp": float(metrics["sst_write_amp"]),
        "max_merge_read_amp": float(metrics["merge_read_amp"]),
        "max_live_space_amp": float(metrics["live_sst_space_amp"]),
    }
    violations = []
    for gate, limit in gates.items():
        value = observed[gate]
        if limit > 0 and value is None:
            violations.append(f"{gate}: metric unavailable (limit {limit})")
        elif limit > 0 and value is not None and value > limit:
            violations.append(f"{gate}: {value:.4f} exceeds {limit:.4f}")

    report: dict[str, Any] = {
        "schema_version": 2,
        "generated_at": datetime.now(timezone.utc).isoformat(),
        "commit": command_output(["git", "rev-parse", "HEAD"]),
        "working_tree": command_output(["git", "status", "--porcelain", "--untracked-files=no"]),
        "workload": {
            "rows": args.rows,
            "value_bytes": args.value_bytes,
            "initial_value_bytes": args.rows * args.value_bytes,
            "cache_state": ("verified nonresident private SST file pages at each probe" if args.require_cold_cache else "uncontrolled OS cache; engine reopen only"),
            "cold_cache_receipts": cold_receipts,
            "requested_seconds": args.seconds,
            "data_root": str(data_root),
            "durability": args.durability,
            "setup_grace_seconds": args.setup_grace_seconds,
            "elapsed_seconds": round(elapsed, 3),
            "command": command,
        },
        "environment": {
            "os": platform.platform(),
            "system": platform.system(),
            "release": platform.release(),
            "machine": platform.machine(),
            "processor": processor_model(),
            "total_memory_bytes": total_memory_bytes(),
            "data_filesystem": filesystem_type(data_root),
            "logical_cpu_count": os.cpu_count(),
            "python": sys.version.split()[0],
            "rustc": command_output(["rustc", "--version"]),
            "cargo": command_output(["cargo", "--version"]),
        },
        "peak_rss_bytes": peak_rss or None,
        "metrics": metrics,
        "gates": {
            name: {
                "limit": gates[name],
                "observed": observed[name],
                "enabled": gates[name] > 0,
            }
            for name in gates
        },
        "gate_violations": violations,
        "raw_output": output,
        "notes": [
            "Amplification values are workload-specific measurements, not universal SLAs.",
            "Peak RSS is measured by /proc high-water RSS on Linux and sampled PSAPI peak working set on Windows.",
            "Compare reports only when workload and host conditions are recorded and sufficiently similar.",
            "Cold probes are live-key reads after independent reopen; verified mode checks SST file pages, not hardware/controller caches.",
            "Batch P95/P99 are conservative histogram upper bounds over the complete sustained interval, including periodic flushes.",
            "SST write and merge read amplification use churn-only counter deltas, including final flush; lifetime counters and absolute live space are also reported.",
            "Total physical memory may differ from a container's memory limit.",
        ],
    }

    output_path = args.output if args.output.is_absolute() else ROOT / args.output
    output_path.parent.mkdir(parents=True, exist_ok=True)
    output_path.write_text(json.dumps(report, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print(f"soak_report={output_path}")
    print(
        f"p95_batch_ns={metrics['p95_batch_ns']} "
        f"p99_batch_ns={metrics['p99_batch_ns']} "
        f"sst_write_amp={metrics['sst_write_amp']} "
        f"merge_read_amp={metrics['merge_read_amp']} "
        f"live_sst_space_amp={metrics['live_sst_space_amp']} "
        f"peak_rss_bytes={peak_rss or 'unavailable'}"
    )
    for violation in violations:
        print(f"SOAK_GATE_FAILED: {violation}", file=sys.stderr)
    return 1 if violations else 0


if __name__ == "__main__":
    raise SystemExit(main())
