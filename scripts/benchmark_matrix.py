#!/usr/bin/env python3
"""Run the isolated engines workspace on Linux. See docs/BENCHMARK_MATRIX.md."""

import argparse
import collections
import html
import hashlib
import json
import os
from pathlib import Path
import platform
import shutil
import statistics
import subprocess
import sys
from datetime import datetime, timezone
from benchmark_soak import command_output, total_memory_bytes, processor_model
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parents[1]
WORK = ROOT / "scripts/benchmarks/engines"
NATIVE = {"rocks": "11.14.0", "leveldb": "1.23", "lmdb": "1.0.2"}
ENGINES = {
    "forge",
    "forge-pipeline",
    "forge-group",
    "redb",
    "fjall",
    "pitr-v1",
    "pitr-v2",
    *NATIVE,
}
FULL = {"scan", "reverse", "prefetch"}
CASES = {*"ABCDEF", *FULL, "borrowed", "multi", "write", "restore"}
FIELDS = ("engine", "rows", "case", "threads", "cache", "operations", "seconds")
VERSION = 1


def counters(pid):
    proc = Path("/proc") / str(pid)
    stat = (proc / "stat").read_text().rsplit(")", 1)[1].split()
    io = {
        k: int(v)
        for k, v in (line.split(":") for line in (proc / "io").read_text().splitlines())
    }
    rss = next(
        int(s.split()[1])
        for s in (proc / "status").read_text().splitlines()
        if s.startswith("VmHWM:")
    )
    return int(stat[11]) + int(stat[12]), rss, io


def files(root):
    return (p for p in root.rglob("*") if p.is_file() and not p.is_symlink())


def advise(root):
    # Private files only. Do not write to the system-wide drop_caches knob.
    for p in files(root):
        with p.open("rb") as f:
            os.fsync(f.fileno())
            os.posix_fadvise(f.fileno(), 0, 0, os.POSIX_FADV_DONTNEED)


def measure(binary, path, engine, rows, case, threads, cache, operations, seconds):
    if cache == "cold":
        advise(path.parent)
    args = [
        binary,
        "suite",
        engine,
        path,
        *map(str, (rows, case, threads, operations, seconds, cache)),
    ]
    with subprocess.Popen(
        args, stdin=subprocess.PIPE, stdout=subprocess.PIPE, text=True
    ) as p:
        try:
            if p.stdout.readline().strip() != "READY":
                raise RuntimeError(f"open failed {args}")
            t, _, before = counters(p.pid)
            p.stdin.write("go\n")
            p.stdin.flush()
            line = p.stdout.readline()
            if not line:
                raise RuntimeError(f"workload failed {args}")
            end, peak, after = counters(p.pid)
            m = json.loads(line)
            p.stdin.write("done\n")
            p.stdin.flush()
            if p.wait() != 0:
                raise RuntimeError(f"verification/close failed {args}")
        finally:
            if p.poll() is None:
                p.kill()
    if not m["ops"] or (not seconds and m["ops"] != operations):
        raise RuntimeError("incomplete workload")
    wall = m["ns"] / 1e9
    disk = sum(p.stat().st_blocks * 512 for p in files(path.parent))
    io = {
        k: after[k] - before[k] for k in ("read_bytes", "write_bytes", "rchar", "wchar")
    }

    def amp(op):
        n = m[op + "_rows"]
        return round(io[op + "_bytes"] / (1024 * n), 4) if n else None

    return dict(
        zip(FIELDS, (engine, rows, case, threads, cache, operations, seconds)),
        **m,
        **io,
        peak_kib=peak,
        cpu_pct=round(100 * (end - t) / os.sysconf("SC_CLK_TCK") / wall, 2),
        ops_s=round(m["ops"] / wall, 9),
        disk_bytes=disk,
        space_amp=round(disk / (rows * 1024), 4),
        read_amp=amp("read"),
        write_amp=amp("write"),
    )


def groups(data):
    g = collections.defaultdict(list)
    for row in data["results"]:
        g[tuple(row[k] for k in FIELDS)].append(row)
    return g


def median(rows, key):
    return statistics.median(r[key] for r in rows)


def compare(old, new, tolerance):
    if (
        not old.get("complete")
        or not new.get("complete")
        or old["protocol"] != new["protocol"]
        or old["host"] != new["host"]
        or old["plan"] != new["plan"]
    ):
        raise ValueError("incomplete or incompatible baseline, host or plan")
    a, b = groups(old), groups(new)
    if not a or a.keys() != b.keys():
        raise ValueError("missing cases")
    bad = []
    for key, prev in a.items():
        curr = b[key]
        trials = old["plan"]["trials"]
        expected = list(range(1, trials + 1))
        if trials < 3 or any(
            sorted(r["trial"] for r in rows) != expected for rows in [prev, curr]
        ):
            raise ValueError("gate requires matching >=3 trials")
        for field in ("ops_s", "p99_ns", "peak_kib"):
            x, y = median(prev, field), median(curr, field)
            worse = (
                y < x * (1 - tolerance) if field == "ops_s" else y > x * (1 + tolerance)
            )
            if worse:
                bad.append(f"{key} {field} {x:g} → {y:g}")
    return bad


def report(data, output, html_only=False):
    output.parent.mkdir(exist_ok=True, parents=True)
    if not html_only:
        file = output.with_suffix(".json")
        tmp = file.with_suffix(".tmp")
        tmp.write_text(
            json.dumps(data, ensure_ascii=False, indent=1) + "\n", encoding="utf-8"
        )
        tmp.replace(file)
    by_case = collections.defaultdict(list)
    for (engine, rows, case, threads, cache, _, _), values in groups(data).items():
        by_case[rows, case, cache].append((engine, threads, values))
    parts = [
        """<!doctype html><html lang="ru"><meta charset="utf-8"><title>ForgeDB · Лаборатория</title>
<style>body{font:15px system-ui;background:#101b28;color:#e5edf5;margin:3vw}h2{margin-top:42px}
small,p{color:#a8bed6}table{width:100%;border-collapse:collapse;font-variant-numeric:tabular-nums}
th,td{text-align:right;border-bottom:1px solid #354354;padding:9px;white-space:nowrap}th:first-child,td:first-child{text-align:left}
.bar{background:#30675f;display:block;height:8px;margin-top:4px}section{overflow:auto}b{color:#75ebcc}</style>
<h1>ForgeDB · Производительность</h1>""",
        "<p>" + html.escape(data["revision"] + " · " + str(data["host"])) + "</p>",
        "<p>Медианы по прогонам. Полосы показывают пропускную способность в пределах таблицы. Задержки в мкс. CPU в процентах одного ядра. RSS и физический I/O в МиБ.</p>",
    ]
    if not data["complete"]:
        parts.append("<strong>Прогон не завершён</strong>")
    for err in data.get("regressions", []):
        parts.append("<p>Регрессия · " + html.escape(err) + "</p>")
    for (rows, case, cache), items in by_case.items():
        peak = max(median(g, "ops_s") for _, _, g in items) or 1
        case = html.escape(case)
        cache = html.escape(cache)
        parts.append(
            f"<h2>{case} · {rows*1024/1e6:g} МБ · {cache}</h2><section><table><tr>"
            + "".join(
                f"<th>{v}</th>"
                for v in (
                    "Движок",
                    "Потоки",
                    "N",
                    "Опер./с",
                    "P50",
                    "P95",
                    "P99",
                    "P99.9",
                    "RSS",
                    "CPU",
                    "Чтение",
                    "Запись",
                    "RA",
                    "WA",
                    "SA",
                )
            )
            + "</tr>"
        )
        for name, threads, group in items:
            name = html.escape(name)
            rate = median(group, "ops_s")
            parts.append(
                f'<tr><td><b>{name}</b></td><td>{threads}</td><td>{len(group)}</td><td>{rate:,.2f}<span class="bar" style="width:{100*rate/peak:.2f}%"></span></td>'
            )
            for field, scale in [
                ("p50_ns", 1000),
                ("p95_ns", 1000),
                ("p99_ns", 1000),
                ("p999_ns", 1000),
                ("peak_kib", 1024),
                ("cpu_pct", 1),
                ("read_bytes", 2**20),
                ("write_bytes", 2**20),
                ("read_amp", 1),
                ("write_amp", 1),
                ("space_amp", 1),
            ]:
                value = (
                    "—"
                    if any(r[field] is None for r in group)
                    else f"{median(group,field)/scale:,.2f}"
                )
                parts.append(f"<td>{value}</td>")
            parts.append("</tr>")
        parts.append("</table></section>")
    output.with_suffix(".html").write_text(
        "".join(parts) + "</html>\n", encoding="utf-8"
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--engines", nargs="+", choices=sorted(ENGINES), default=["forge"]
    )
    parser.add_argument("--mb", nargs="+", type=int, default=[100])
    parser.add_argument(
        "--cases", nargs="+", choices=sorted(CASES), default=["C", "scan"]
    )
    parser.add_argument("--threads", nargs="+", type=int, default=[1])
    parser.add_argument(
        "--cache", nargs="+", choices=["cold", "warm"], default=["cold", "warm"]
    )
    parser.add_argument("--ops", type=int, default=2000)
    parser.add_argument("--seconds", type=int, default=0)
    parser.add_argument("--trials", type=int, default=1)
    parser.add_argument("--output", type=Path, default=ROOT / "target/matrix")
    parser.add_argument("--work-dir", type=Path, default=ROOT / "target")
    parser.add_argument("--binary", type=Path)
    parser.add_argument(
        "--native", type=Path, default=ROOT / "target/engine-native/native"
    )
    parser.add_argument("--baseline", type=Path)
    parser.add_argument(
        "--against",
        type=Path,
        help="paired read-only trials on one fixture built by the reference binary",
    )
    parser.add_argument("--tolerance", type=float, default=0.15)
    a = parser.parse_args()
    if platform.system() != "Linux":
        parser.error("Linux /proc and posix_fadvise required")
    if (
        min(a.threads) < 1
        or max(a.threads) > 256
        or min(a.mb) < 1
        or max(a.mb) > 100000
        or a.ops < 1
        or a.trials < 1
        or a.seconds < 0
        or not 0 < a.tolerance < 1
    ):
        parser.error("invalid size, duration, count or tolerance")
    if any(
        len(set(xs)) != len(xs) for xs in (a.cases, a.cache, a.engines, a.mb, a.threads)
    ):
        parser.error("duplicate cases")
    if "restore" in a.cases and (
        any(not e.startswith("pitr") for e in a.engines)
        or a.threads != [1]
        or a.seconds
        or a.cache != ["cold"]
    ):
        parser.error("restore requires PITR only, 1 thread, --cache cold, fixed count")
    if set(a.cases) & {"reverse", "multi", "prefetch", "borrowed"} and any(
        not e.startswith("forge") for e in a.engines
    ):
        parser.error("Forge-only case")
    if a.baseline and a.baseline.resolve() == a.output.with_suffix(".json").resolve():
        parser.error("use a separate baseline")
    if a.against and (
        a.baseline
        or a.engines != ["forge"]
        or set(a.cases) - {"scan", "C", "reverse", "prefetch", "multi"}
        or a.trials < 3
    ):
        parser.error("--against requires ForgeDB reads, >=3 trials and no --baseline")
    old = json.loads(a.baseline.read_text()) if a.baseline else None
    a.work_dir.mkdir(exist_ok=True, parents=True)
    if set(a.engines) & NATIVE.keys() and not a.native.is_file():
        parser.error("run bash scripts/benchmarks/engines/build_native.sh first")
    if not a.binary and set(a.engines) - NATIVE.keys():
        features = (
            ["--features", "redb-fjall"] if {"redb", "fjall"} & set(a.engines) else []
        )
        subprocess.run(
            [
                "cargo",
                "build",
                "--locked",
                "--release",
                "--manifest-path",
                WORK / "Cargo.toml",
                "--target-dir",
                WORK / "target",
                *features,
            ],
            check=True,
        )
    binary = a.binary or WORK / "target/release/forgedb-engines-benchmark"
    version = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"][
        "version"
    ]
    source = subprocess.check_output(
        ["git", "describe", "--always", "--dirty", "--tags"], cwd=ROOT, text=True
    ).strip()
    rev = f"ForgeDB {version} · git {source}" if not a.binary else "External runner"
    host = {
        "cpu": next(
            (
                s.split(":", 1)[1].strip()
                for s in Path("/proc/cpuinfo").read_text().splitlines()
                if s.startswith("model name")
            ),
            platform.machine(),
        ),
        "cpus": len(os.sched_getaffinity(0)),
        "kernel": platform.release(),
        "filesystem": subprocess.check_output(
            ["stat", "-f", "-c", "%T", a.work_dir], text=True
        ).strip(),
    }
    plan = {
        k: vars(a)[k]
        for k in (
            "engines",
            "cases",
            "mb",
            "threads",
            "cache",
            "ops",
            "seconds",
            "trials",
        )
    }
    data = dict(
        protocol=VERSION, revision=rev, host=host, plan=plan, complete=False, results=[]
    )

    def fingerprint(path):
        return hashlib.sha256(path.read_bytes()).hexdigest()

    data["environment"] = {
        "generated_at": datetime.now(timezone.utc).isoformat(),
        "command": [sys.executable, *sys.argv],
        "commit": command_output(["git", "rev-parse", "HEAD"]),
        "rustc": command_output(["rustc", "-vV"]),
        "cargo": command_output(["cargo", "--version"]),
        "cxx": command_output(["c++", "--version"]),
        "os": platform.platform(),
        "cpu": processor_model(),
        "total_memory_bytes": total_memory_bytes(),
        "lockfile_sha256": fingerprint(WORK / "Cargo.lock"),
        "key_bytes": 8, "value_bytes": 1016,
        "durability": "Sync / Immediate / corresponding durable transaction; compression off",
        "cache_policy": "warm: workload-specific warmup; cold: private-file advisory eviction before open, not verified by mincore",
    }
    data["binaries"] = {
        k: fingerprint(a.native if k in NATIVE else binary) for k in a.engines
    }
    data["versions"] = {
        k: v
        for k, v in {**NATIVE, "redb": "5.0.1", "fjall": "3.1.13"}.items()
        if k in a.engines
    }
    if a.against:
        old = dict(
            data,
            revision="reference",
            binaries={"forge": fingerprint(a.against)},
            results=[],
        )
        old_path = a.output.with_name(a.output.stem + "-reference")
    for mb in a.mb:
        rows = (mb * 10**6 + 1023) // 1024
        for trial in range(a.trials):
            engine_order = a.engines if trial % 2 == 0 else list(reversed(a.engines))
            for engine in engine_order:
                factor = 6 if engine.startswith("pitr") else 3
                if engine == "forge" and set(a.cases) <= {
                    "C",
                    "scan",
                    "reverse",
                    "prefetch",
                    "multi",
                    "borrowed",
                }:
                    factor = 1.6
                if shutil.disk_usage(a.work_dir).free < factor * rows * 1024:
                    raise RuntimeError(
                        f"{mb} MB requires at least {mb*factor} MB free on the benchmark volume"
                    )
                with tempfile.TemporaryDirectory(dir=a.work_dir) as root:
                    path = Path(root) / "db"
                    path.mkdir()
                    exe = a.native if engine in NATIVE else binary

                    def record(case, t, cache, n, seconds):
                        row = measure(
                            exe, path, engine, rows, case, t, cache, n, seconds
                        )
                        row["trial"] = trial + 1
                        data["results"].append(row)
                        print(mb, engine, case, t, cache, row["ops_s"], flush=True)
                        report(data, a.output)

                    if a.against:
                        measure(
                            a.against,
                            path,
                            engine,
                            rows,
                            "load",
                            1,
                            "new",
                            (rows + 511) // 512,
                            0,
                        )
                    else:
                        record("load", 1, "new", (rows + 511) // 512, 0)
                    for case in a.cases:
                        for threads in a.threads:
                            for cache in a.cache:
                                if a.against:
                                    pair = [
                                        (a.against, old, old_path),
                                        (binary, data, a.output),
                                    ]
                                    for runner, dataset, out in pair[
                                        :: (-1 if trial % 2 else 1)
                                    ]:
                                        row = measure(
                                            runner,
                                            path,
                                            engine,
                                            rows,
                                            case,
                                            threads,
                                            cache,
                                            1 if case in FULL else a.ops,
                                            a.seconds,
                                        )
                                        row["trial"] = trial + 1
                                        dataset["results"].append(row)
                                        print(
                                            dataset["revision"],
                                            trial,
                                            case,
                                            cache,
                                            row["ops_s"],
                                            flush=True,
                                        )
                                        report(dataset, out)
                                    continue
                                record(
                                    case,
                                    threads,
                                    cache,
                                    1 if case in FULL or case == "restore" else a.ops,
                                    a.seconds,
                                )
    if a.against:
        old["complete"] = True
        report(old, old_path)
    data["complete"] = True
    if old:
        data["regressions"] = compare(old, data, a.tolerance)
        data["tolerance"] = a.tolerance
        # Both datasets remain machine-readable and independently reusable.
        combined = dict(
            data,
            results=[
                dict(row, engine=row["engine"] + " · " + label)
                for label, series in [("baseline", old), ("candidate", data)]
                for row in series["results"]
            ],
        )
        report(
            combined, a.output.with_name(a.output.stem + "-comparison"), html_only=True
        )
    report(data, a.output)
    if data.get("regressions"):
        raise SystemExit("\n".join(data["regressions"]))


if __name__ == "__main__":
    main()
