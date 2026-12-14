"""Проверка версии workspace и состава релизных файлов, без сторонних зависимостей."""
import argparse
import hashlib
import json
import re
import subprocess
import sys
import tarfile
import tomllib
import zipfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def require(condition, message):
    if not condition:
        raise ValueError(message)


def workspace_version(root=ROOT):
    with (root / "Cargo.toml").open("rb") as f:
        version = tomllib.load(f)["workspace"]["package"]["version"]
    require(re.fullmatch(r"[1-9]\d*\.(0|[1-9]\d*)\.(0|[1-9]\d*)", version),
            f"Ожидается стабильная SemVer-версия, получено {version}")
    metadata = json.loads(subprocess.check_output(
        ["cargo", "metadata", "--locked", "--offline", "--no-deps", "--format-version", "1"],
        cwd=root,
    ))
    members = set(metadata["workspace_members"])
    packages = [p for p in metadata["packages"] if p["id"] in members]
    require(len(packages) == len(members) > 0, "Неполный Cargo workspace")
    for package in packages:
        require(package["version"] == version,
                f"{package['name']}: версия не совпадает с workspace")
    with (root / "Cargo.lock").open("rb") as f:
        lock = tomllib.load(f)["package"]
    for package in packages:
        matches = [p for p in lock if p["name"] == package["name"] and "source" not in p]
        require(len(matches) == 1 and matches[0]["version"] == version,
                f"Cargo.lock: версия {package['name']} не совпадает")
    benchmark_lock = root / "scripts" / "benchmarks" / "engines" / "Cargo.lock"
    with benchmark_lock.open("rb") as f:
        benchmark_packages = tomllib.load(f)["package"]
    workspace_names = {package["name"] for package in packages}
    for package in benchmark_packages:
        if package["name"] in workspace_names and "source" not in package:
            require(package["version"] == version,
                    f"Benchmark Cargo.lock: версия {package['name']} не совпадает")
    tag = f"v{version}"
    for path in [root / "RELEASE_NOTES.md", root / "docs" / "releases" / f"V{version}.md"]:
        require(path.is_file() and f"ForgeDB {tag}" in path.read_text(encoding="utf-8").splitlines()[0],
                f"Отсутствует заголовок ForgeDB {tag}: {path}")
    changelog = (root / "CHANGELOG.md").read_text(encoding="utf-8")
    require(re.search(rf"^## \[{re.escape(version)}\]", changelog, re.M),
            f"CHANGELOG не содержит {version}")
    return version


def sha256(path):
    with path.open("rb") as f:
        return hashlib.file_digest(f, "sha256").hexdigest()


def verify_assets(version, directory):
    expected = {
        f"forgedb-v{version}-linux-x86_64.tar.gz": "forgedb",
        f"forgedb-v{version}-windows-x86_64.zip": "forgedb.exe",
    }
    sbom_name = f"forgedb-v{version}.spdx.json"
    required = set(expected) | {f"{name}.sha256" for name in expected} | {sbom_name}
    require({p.name for p in directory.iterdir()} == required, "Неполный или неожиданный набор артефактов")
    for name, binary in expected.items():
        archive = directory / name
        checksum = (directory / f"{name}.sha256").read_text(encoding="ascii").strip()
        require(checksum == f"{sha256(archive)}  {name}", f"Некорректный SHA-256: {name}")
        if name.endswith(".zip"):
            with zipfile.ZipFile(archive) as z:
                members = z.infolist()
                require(len(members) == 1 and members[0].filename == binary
                        and members[0].file_size > 0 and not members[0].is_dir()
                        and z.testzip() is None, f"Некорректный ZIP: {name}")
        else:
            with tarfile.open(archive, "r:gz") as t:
                members = t.getmembers()
                require(len(members) == 1 and members[0].name == binary
                        and members[0].isfile() and members[0].size > 0,
                        f"Некорректный TAR: {name}")

    sbom = json.loads((directory / sbom_name).read_text(encoding="utf-8"))
    require(isinstance(sbom, dict), "SBOM должен быть JSON-объектом")
    require(sbom.get("spdxVersion") == "SPDX-2.3", "SBOM должен быть SPDX 2.3")
    require(sbom.get("name") == "ForgeDB Cargo workspace", "Неожиданное имя SBOM")
    packages = sbom.get("packages")
    require(isinstance(packages, list) and packages, "SBOM не содержит пакетов")
    workspace_packages = {
        "forgedb",
        "forgedb-cli",
        "forgedb-core",
        "forgedb-fs",
        "forgedb-manifest",
        "forgedb-sstable",
        "forgedb-wal",
    }
    versions = {
        package.get("name"): package.get("versionInfo")
        for package in packages
        if isinstance(package, dict)
    }
    require(
        all(versions.get(name) == version for name in workspace_packages),
        "SBOM не описывает все workspace crates с ожидаемой версией",
    )
    require(
        sbom.get("SPDXID") == "SPDXRef-DOCUMENT"
        and isinstance(sbom.get("relationships"), list),
        "Некорректная структура SPDX document",
    )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--expected", help="Ожидаемый номер версии без v")
    parser.add_argument("--push", action="store_true", help="Проверить строку release: vX.Y.Z в коммите")
    parser.add_argument("--github-output", type=Path)
    parser.add_argument("--assets", type=Path)
    args = parser.parse_args()
    version = workspace_version()
    if args.expected is not None:
        require(args.expected == version, "Запрошенная версия не совпадает с Cargo")
    if args.push:
        message = subprocess.check_output(["git", "log", "-1", "--format=%B"], cwd=ROOT, text=True)
        require(f"release: v{version}" in message.splitlines(),
                "Коммит не содержит точного заголовка релиза")
    if args.assets:
        verify_assets(version, args.assets)
    if args.github_output:
        with args.github_output.open("a", encoding="utf-8") as f:
            f.write(f"version={version}\ntag=v{version}\n")
    print(f"ForgeDB {version}: метаданные согласованы")


if __name__ == "__main__":
    sys.stdout.reconfigure(encoding="utf-8", errors="backslashreplace")
    sys.stderr.reconfigure(encoding="utf-8", errors="backslashreplace")
    try:
        main()
    except (ValueError, OSError, KeyError, subprocess.CalledProcessError) as error:
        print(f"Ошибка проверки релиза: {error}", file=sys.stderr)
        sys.exit(1)
