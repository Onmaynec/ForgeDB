"""Одинаковая Sync-нагрузка на ForgeDB, RocksDB, redb и Fjall.

Отдельный, lockfile-pinned benchmark workspace; никаких runtime зависимостей
в ForgeDB. CPU/FS, настройки и различия движков описаны в docs/BENCHMARK_ENGINES.md.
"""
import argparse
import hashlib
import platform
from datetime import datetime, timezone
from benchmark_soak import command_output, filesystem_type, processor_model, total_memory_bytes
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[1]
MANIFEST = ROOT / "scripts/benchmarks/engines/Cargo.toml"
EXE = "forgedb-engines-benchmark.exe" if os.name == "nt" else "forgedb-engines-benchmark"


def run_case(exe, engine, path, keys, label):
    print(f"Benchmark: {label}, {keys} keys", file=sys.stderr, flush=True)
    rows = []
    raw = []
    for command, directory, expected in [("run", path / "data", 0),
                                         ("crash-writer", path / "crash", 91),
                                         ("recover", path / "crash", 0)]:
        result = subprocess.run([str(exe), command, engine, str(directory), str(keys)],
                                text=True, encoding="utf-8", errors="replace", capture_output=True)
        if result.returncode != expected:
            raise RuntimeError(f"{label} {command}: exit={result.returncode}, expected={expected}\n{result.stdout}\n{result.stderr}")
        raw.append({"command": [str(exe), command, engine, str(directory), str(keys)], "returncode": result.returncode, "stdout": result.stdout, "stderr": result.stderr})
        rows.extend(json.loads(line) for line in result.stdout.splitlines() if line.startswith("{"))
    if not any(row["case"] == "verified" for row in rows) or not any(row["case"] == "recovery_verified" for row in rows):
        raise RuntimeError(f"{label}: missing correctness readback")
    return {"engine": label, "keys": keys, "metrics": rows, "raw_processes": raw}


def build(manifest, target, features="", locked=True, no_default=False):
    args = ["cargo", "build", "--release", "--manifest-path", str(manifest), "--target-dir", str(target)]
    if locked:
        args += ["--locked"]
    if features:
        args += ["--features", features]
    if no_default:
        args += ["--no-default-features", "--offline"]
    subprocess.run(args, check=True)
    return target / "release" / EXE


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--engine", action="append", choices=["forge", "forge-group", "redb", "fjall", "rocks"])
    parser.add_argument("--keys", type=int, default=6000)
    parser.add_argument("--trials", type=int, default=1)
    parser.add_argument("--data-root", type=Path, default=ROOT.parent)
    parser.add_argument("--target-dir", type=Path, default=ROOT / "target/engine-benchmark")
    parser.add_argument("--baseline", choices=["v1.3.0"], help="Добавить baseline ForgeDB из настоящего git tag")
    parser.add_argument("--metadata-output", type=Path, help="Record provenance, exact commands, hardware and configuration")
    parser.add_argument("--exe", type=Path, help="Уже собранный benchmark binary (тот же source и features)")
    args = parser.parse_args()
    if not 4 <= args.keys <= 1_000_000 or not 1 <= args.trials <= 20:
        parser.error("keys 4..1000000; trials 1..20")
    engines = args.engine or ["forge", "forge-group", "rocks", "redb", "fjall"]
    features = []
    if "rocks" in engines:
        features.append("rocks")
    if "redb" in engines or "fjall" in engines:
        features.append("redb-fjall")
    exe = args.exe.resolve() if args.exe else build(MANIFEST, args.target_dir.resolve(), ",".join(features))
    reports = []
    baseline_sha = None
    binary_hashes = {"candidate": hashlib.sha256(exe.read_bytes()).hexdigest()}
    harness_hashes = {p.name: hashlib.sha256(p.read_bytes()).hexdigest()
                      for p in (MANIFEST.parent / "src").glob("*.rs")}
    with tempfile.TemporaryDirectory(prefix="forgedb-engines-", dir=args.data_root) as temp:
        root = Path(temp)
        baseline_exe = None
        if args.baseline:
            baseline_sha = command_output(["git", "rev-parse", args.baseline + "^{commit}"])
            previous = root / "baseline"
            subprocess.run(["git", "worktree", "add", "--detach", str(previous), args.baseline], cwd=ROOT, check=True, stdout=sys.stderr)
            try:
                harness = root / "harness"
                (harness / "src").mkdir(parents=True)
                (harness / "src/main.rs").write_bytes((MANIFEST.parent / "src/main.rs").read_bytes())
                dependency = json.dumps(str(previous / "crates/forgedb"))
                (harness / "Cargo.toml").write_text(f'[package]\nname="forgedb-engines-benchmark"\nversion="0.0.0"\nedition="2024"\n[workspace]\n[features]\nv140=[]\nredb-fjall=[]\nrocks=[]\n[dependencies]\nforgedb={{path={dependency}}}\n', encoding="utf-8")
                baseline_exe = build(harness / "Cargo.toml", harness / "target", locked=False, no_default=True)
                binary_hashes["baseline"] = hashlib.sha256(baseline_exe.read_bytes()).hexdigest()
            finally:
                subprocess.run(["git", "worktree", "remove", "--force", str(previous)], cwd=ROOT, check=True, stdout=sys.stderr)
        variants = [(exe, engine, engine) for engine in engines]
        if baseline_exe:
            variants.append((baseline_exe, "forge", args.baseline))
        for trial in range(args.trials):
            # Rotate and reverse order; baseline is not always first.
            offset = trial % len(variants)
            order = variants[offset:] + variants[:offset]
            if trial % 2:
                order.reverse()
            for position, (binary, engine, label) in enumerate(order, 1):
                report = run_case(binary, engine, root / f"{trial}-{label}", args.keys, label)
                report.update(trial=trial + 1, execution_order=position)
                reports.append(report)
    if args.metadata_output:
        metadata = {
            "schema_version": 2,
            "generated_at": datetime.now(timezone.utc).isoformat(),
            "commit": command_output(["git", "rev-parse", "HEAD"]),
            "worktree": command_output(["git", "status", "--porcelain", "--untracked-files=no"]),
            "baseline_commit": baseline_sha,
            "harness_sha256": harness_hashes,
            "binary_sha256": binary_hashes,
            "lockfile_sha256": hashlib.sha256((MANIFEST.parent / "Cargo.lock").read_bytes()).hexdigest(),
            "dependencies": {"redb": "5.0.1", "fjall": "3.1.13", "rocksdb_wrapper": "0.25.0"},
            "command": [sys.executable, *sys.argv],
            "externally_supplied_executable": args.exe is not None,
            "keys": args.keys, "key_bytes": 8, "value_bytes": 256,
            "trials": args.trials, "engines": engines, "features": features,
            "durability": "Sync acknowledged writes; see docs/BENCHMARK_ENGINES.md",
            "cache_state": "uncontrolled OS cache; fresh per-trial database; not OS-cold",
            "data_root": str(args.data_root.resolve()),
            "filesystem": filesystem_type(args.data_root.resolve()),
            "os": platform.platform(), "machine": platform.machine(),
            "processor": processor_model(), "logical_cpu_count": os.cpu_count(),
            "total_memory_bytes": total_memory_bytes(),
            "rustc": command_output(["rustc", "-vV"]),
            "cargo": command_output(["cargo", "--version"]),
            "cxx": command_output(["c++", "--version"]) if os.name != "nt" else command_output(["clang", "--version"]),
        }
        args.metadata_output.parent.mkdir(parents=True, exist_ok=True)
        args.metadata_output.write_text(json.dumps(metadata, indent=2) + "\n", encoding="utf-8")
    print(json.dumps(reports, indent=2, ensure_ascii=False))


if __name__ == "__main__":
    main()
