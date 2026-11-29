"""Сравнение v1.0.0, текущего sync и background на одинаковом workload.

Не задаёт performance SLA. Время финального flush публикуется отдельно от
latency put; baseline, sync и background используют один Rust source.
"""
import argparse
import json
import os
from pathlib import Path
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
SOURCE = ROOT / "scripts" / "benchmarks" / "background_write.rs"


def run_case(harness, repo, name, count, sync, background=False):
    harness.mkdir()
    (harness / "src").mkdir()
    (harness / "src" / "main.rs").write_bytes(SOURCE.read_bytes())
    dependency = json.dumps(str((repo / "crates" / "forgedb").resolve()), ensure_ascii=False)
    (harness / "Cargo.toml").write_text(
        '[package]\nname = "forgedb-background-benchmark"\nversion = "0.0.0"\n'
        'edition = "2024"\n[features]\nbackground = []\n[dependencies]\n'
        f'forgedb = {{ path = {dependency} }}\n[workspace]\n',
        encoding="utf-8",
    )
    command = ["cargo", "run", "--offline", "--release", "--quiet"]
    if background:
        command += ["--features", "background"]
    command += ["--", str(harness / "database"), str(count), "sync" if sync else "nosync"]
    result = subprocess.run(command, cwd=harness, capture_output=True, encoding="utf-8", errors="replace",
                            env={**os.environ, "PYTHONUTF8": "1"})
    if result.returncode:
        raise RuntimeError(f"{name}: cargo завершился с кодом {result.returncode}\n{result.stderr}\n{result.stdout}")
    data = json.loads(result.stdout.strip().splitlines()[-1])
    data["mode"] = name
    return data


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--writes", type=int, default=6000)
    parser.add_argument("--sync", action="store_true")
    parser.add_argument("--current-only", action="store_true", help="Пропустить baseline worktree")
    args = parser.parse_args()
    if not 1 <= args.writes <= 1_000_000:
        parser.error("--writes: диапазон 1..1000000")
    with tempfile.TemporaryDirectory(prefix="forgedb-bg-bench-") as temporary:
        root = Path(temporary)
        reports = []
        if not args.current_only:
            baseline = root / "baseline"
            subprocess.run(["git", "worktree", "add", "--detach", baseline, "v1.0.0"], cwd=ROOT, check=True)
            try:
                reports.append(run_case(root / "case-baseline", baseline, "v1.0.0-sync", args.writes, args.sync))
            finally:
                subprocess.run(["git", "worktree", "remove", "--force", baseline], cwd=ROOT, check=True)
        reports.append(run_case(root / "case-sync", ROOT, "current-sync", args.writes, args.sync))
        reports.append(run_case(root / "case-background", ROOT, "current-background", args.writes, args.sync, True))
        print(json.dumps(reports, ensure_ascii=False, indent=2))


if __name__ == "__main__":
    main()
