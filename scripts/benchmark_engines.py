"""Одинаковая Sync-нагрузка на ForgeDB, RocksDB, redb и Fjall.

Отдельный, lockfile-pinned benchmark workspace; никаких runtime зависимостей
в ForgeDB. CPU/FS, настройки и различия движков описаны в docs/BENCHMARK_ENGINES.md.
"""
import argparse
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
    for command, directory, expected in [("run", path / "data", 0),
                                         ("crash-writer", path / "crash", 91),
                                         ("recover", path / "crash", 0)]:
        result = subprocess.run([str(exe), command, engine, str(directory), str(keys)],
                                text=True, encoding="utf-8", errors="replace", capture_output=True)
        if result.returncode != expected:
            raise RuntimeError(f"{label} {command}: exit={result.returncode}, expected={expected}\n{result.stdout}\n{result.stderr}")
        rows.extend(json.loads(line) for line in result.stdout.splitlines() if line.startswith("{"))
    if not any(row["case"] == "verified" for row in rows) or not any(row["case"] == "recovery_verified" for row in rows):
        raise RuntimeError(f"{label}: missing correctness readback")
    return {"engine": label, "keys": keys, "metrics": rows}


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
    with tempfile.TemporaryDirectory(prefix="forgedb-engines-", dir=args.data_root) as temp:
        root = Path(temp)
        baseline_exe = None
        if args.baseline:
            previous = root / "baseline"
            subprocess.run(["git", "worktree", "add", "--detach", str(previous), args.baseline], cwd=ROOT, check=True, stdout=sys.stderr)
            try:
                harness = root / "harness"
                (harness / "src").mkdir(parents=True)
                (harness / "src/main.rs").write_bytes((MANIFEST.parent / "src/main.rs").read_bytes())
                dependency = json.dumps(str(previous / "crates/forgedb"))
                (harness / "Cargo.toml").write_text(f'[package]\nname="forgedb-engines-benchmark"\nversion="0.0.0"\nedition="2024"\n[workspace]\n[features]\nv140=[]\nredb-fjall=[]\nrocks=[]\n[dependencies]\nforgedb={{path={dependency}}}\n', encoding="utf-8")
                baseline_exe = build(harness / "Cargo.toml", harness / "target", locked=False, no_default=True)
            finally:
                subprocess.run(["git", "worktree", "remove", "--force", str(previous)], cwd=ROOT, check=True, stdout=sys.stderr)
        for trial in range(args.trials):
            # Alternate the order between trials to reduce systematic warmup bias.
            order = engines if trial % 2 == 0 else list(reversed(engines))
            if baseline_exe:
                reports.append(run_case(baseline_exe, "forge", root / f"{trial}-baseline", args.keys, args.baseline))
            for engine in order:
                reports.append(run_case(exe, engine, root / f"{trial}-{engine}", args.keys, engine))
    print(json.dumps(reports, indent=2, ensure_ascii=False))


if __name__ == "__main__":
    main()
