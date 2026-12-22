"""Подготовить отдельный workspace для crates.io, не меняя Git package names."""
import argparse
import re
import shutil
import sys
import tempfile
import tomllib
import urllib.error
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
PREFIX = "onmaynec-"
CRATES = (
    "forgedb-core",
    "forgedb-fs",
    "forgedb-wal",
    "forgedb-sstable",
    "forgedb-manifest",
    "forgedb",
    "forgedb-cli",
)


def check_names():
    for name in (*CRATES, *(PREFIX + name for name in CRATES)):
        url = f"https://index.crates.io/{name[:2]}/{name[2:4]}/{name}"
        try:
            with urllib.request.urlopen(url, timeout=15) as response:
                if response.status != 200:
                    raise RuntimeError(f"{name}: HTTP {response.status}")
            print(f"{name}: занято")
            if name.startswith(PREFIX):
                raise RuntimeError(f"Предлагаемое имя {name} не свободно")
        except urllib.error.HTTPError as error:
            if error.code != 404:
                raise
            print(f"{name}: записи в индексе нет")


def prepare(output):
    output = output.resolve()
    if output.exists() or output.is_relative_to(ROOT):
        raise ValueError("Нужен новый каталог вне исходного репозитория")
    with (ROOT / "Cargo.toml").open("rb") as f:
        workspace = tomllib.load(f)["workspace"]
    version = workspace["package"]["version"]
    expected = {f"crates/{name}" for name in CRATES}
    if set(workspace["members"]) != expected:
        raise ValueError("Изменился workspace: проверьте карту имён и порядок публикации")
    output.parent.mkdir(parents=True, exist_ok=True)
    stage = Path(tempfile.mkdtemp(prefix="forgedb-registry-", dir=output.parent))
    try:
        for name in ("Cargo.toml", "Cargo.lock", "LICENSE", "README.md", "clippy.toml",
                     "rustfmt.toml", "rust-toolchain.toml"):
            shutil.copy2(ROOT / name, stage / name)
        shutil.copytree(ROOT / "crates", stage / "crates",
                        ignore=shutil.ignore_patterns("target", ".git"))
        shutil.copytree(ROOT / "docs", stage / "docs")
        for name in CRATES:
            crate = stage / "crates" / name
            manifest = crate / "Cargo.toml"
            contents = manifest.read_text(encoding="utf-8")
            contents = contents.replace(f'name = "{name}"', f'name = "{PREFIX}{name}"', 1)
            contents = contents.replace("publish = false", 'publish = ["crates-io"]', 1)
            for dependency in CRATES:
                pattern = rf'(?m)^{re.escape(dependency)} = \{{ path = "([^"]+)" \}}$'
                contents = re.sub(
                    pattern,
                    lambda m: f'{dependency} = {{ package = "{PREFIX}{dependency}", path = "{m[1]}", version = "={version}" }}',
                    contents,
                )
            if name != "forgedb-cli":
                contents += f'\n[lib]\nname = "{name.replace("-", "_")}"\n'
            contents += "\n[package.metadata.docs.rs]\nall-features = true\n"
            parsed = tomllib.loads(contents)
            if parsed["package"]["name"] != PREFIX + name or parsed["package"]["publish"] != ["crates-io"]:
                raise ValueError(f"Не удалось подготовить manifest {name}")
            for dep, spec in parsed.get("dependencies", {}).items():
                if dep not in CRATES or spec.get("package") != PREFIX + dep or spec.get("version") != f"={version}":
                    raise ValueError(f"Неизвестная зависимость {name}: {dep}")
            manifest.write_text(contents, encoding="utf-8")
            shutil.copy2(ROOT / "LICENSE", crate / "LICENSE")
        lock = stage / "Cargo.lock"
        contents = lock.read_text(encoding="utf-8")
        contents = re.sub(r'"(forgedb(?:-[a-z]+)?)"',
                          lambda m: f'"{PREFIX}{m[1]}"' if m[1] in CRATES else m[0],
                          contents)
        lock.write_text(contents, encoding="utf-8")
        stage.rename(output)
    finally:
        if stage.exists():
            shutil.rmtree(stage)
    print(f"Подготовлен отдельный workspace {output}, версия {version}")
    print("Публикация не выполнялась.")


if __name__ == "__main__":
    sys.stdout.reconfigure(encoding="utf-8", errors="backslashreplace")
    sys.stderr.reconfigure(encoding="utf-8", errors="backslashreplace")
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--check-names", action="store_true")
    parser.add_argument("--out", type=Path)
    args = parser.parse_args()
    if not args.check_names and args.out is None:
        parser.error("Укажите --check-names или --out")
    try:
        if args.check_names:
            check_names()
        if args.out:
            prepare(args.out)
    except (OSError, ValueError, RuntimeError) as error:
        print(f"Ошибка подготовки: {error}", file=sys.stderr)
        sys.exit(1)
