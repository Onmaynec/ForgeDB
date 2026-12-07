"""Проверка файловой совместимости с первым стабильным релизом."""
import os
import argparse
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
EXE = "forgedb.exe" if os.name == "nt" else "forgedb"


def run(*args, cwd=ROOT, capture=False):
    return subprocess.run(
        [str(arg) for arg in args], cwd=cwd, check=True,
        stdout=subprocess.PIPE if capture else None,
    ).stdout


def output(exe, *args):
    return run(exe, *args, capture=True).strip()


def verify(exe, db, expected):
    run(exe, "doctor", db, "--deep")
    for key, value in expected.items():
        if output(exe, "get", db, key) != value:
            raise RuntimeError(f"{exe.name}: неверные данные ключа {key}")
    if output(exe, "cf", "get", db, "1", "shared") != b"family-value":
        raise RuntimeError("Потеря данных именованной family")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--baseline", default="v1.0.0", choices=["v1.0.0", "v1.0.1", "v1.1.0", "v1.2.0", "v1.3.0", "v1.4.0", "v1.4.1", "v1.5.0", "v1.6.0"])
    base = parser.parse_args().baseline
    current_target = ROOT / "target" / "release" / EXE
    run("cargo", "build", "--locked", "--release", "-p", "forgedb-cli")
    with tempfile.TemporaryDirectory(prefix="forgedb-compat-") as temporary:
        root = Path(temporary)
        old = root / "old"
        run("git", "worktree", "add", "--detach", old, base)
        try:
            run("cargo", "build", "--locked", "--release", "-p", "forgedb-cli", cwd=old)
            previous = old / "target" / "release" / EXE
            if output(previous, "version") != f"ForgeDB {base[1:]}".encode():
                raise RuntimeError("Некорректный baseline")
            db = root / "data"
            run(previous, "put", db, "sst", "old-sst")
            run(previous, "put", db, "removed", "old")
            run(previous, "compact", db)
            run(previous, "delete", db, "removed")
            run(previous, "put", db, "wal", "old-wal")
            run(previous, "cf", "create", db, "users")
            run(previous, "cf", "put", db, "1", "shared", "family-value")
            archive = root / "old.fdbk"
            run(previous, "export", db, archive)

            expected = {"sst": b"old-sst", "wal": b"old-wal", "removed": b""}
            verify(current_target, db, expected)
            restored = root / "restored-current"
            run(current_target, "restore", archive, restored)
            verify(current_target, restored, expected)
            run("cargo", "run", "--locked", "--release", "-p", "forgedb", "--example", "background_compat", "--", db)
            expected["after"] = b"new"
            expected["background-wal"] = b"wal-value"
            expected["group-a"] = b"one"
            expected["group-b"] = b"two"
            verify(previous, db, expected)
            run(current_target, "compact", db)
            run(current_target, "checkpoint", db)
            verify(previous, db, expected)

            archive_new = root / "new.fdbk"
            run(current_target, "export", db, archive_new)
            restored_old = root / "restored-old"
            run(previous, "restore", archive_new, restored_old)
            verify(previous, restored_old, expected)
            physical = root / "physical"
            run(current_target, "physical-checkpoint", db, physical)
            verify(previous, physical, expected)
            if base == "v1.6.0":
                # V2 explicitly rejects older readers, with migration via logical export.
                compressed = root / "compressed"
                run("cargo", "run", "--locked", "--release", "-p", "forgedb",
                    "--example", "compressed_compat", "--", compressed)
                rejected = subprocess.run([str(previous), "get", str(compressed), "compressed"],
                                          capture_output=True, check=False)
                if rejected.returncode == 0:
                    raise RuntimeError("v1.6.0 неожиданно приняла SST V2")
                if output(current_target, "get", compressed, "compressed") != b"x" * 4096:
                    raise RuntimeError("Новый reader не читает SST V2")
                compressed_archive = root / "compressed.fdbk"
                run(current_target, "export", compressed, compressed_archive)
                downgraded = root / "downgraded"
                run(previous, "restore", compressed_archive, downgraded)
                if output(previous, "get", downgraded, "compressed") != b"x" * 4096:
                    raise RuntimeError("Логическая миграция V2 → V1 не удалась")
            print(f"Совместимость {base} ↔ текущая версия подтверждена: WAL, SST V1, CF, LOGICAL_ARCHIVE и physical checkpoint.")
        finally:
            # Worktree создан только этим тестом во временном каталоге.
            run("git", "worktree", "remove", "--force", old)


if __name__ == "__main__":
    sys.stdout.reconfigure(encoding="utf-8", errors="backslashreplace")
    sys.stderr.reconfigure(encoding="utf-8", errors="backslashreplace")
    main()
