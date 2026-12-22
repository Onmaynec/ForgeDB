"""Compile the previous tagged public API consumers against registry aliases.

This is an additive source-compatibility regression gate, not a complete
SemVer type-signature diff. It never publishes packages or modifies the
source checkout.
"""
import argparse
import shutil
import subprocess
import tempfile
from pathlib import Path

from prepare_registry import ROOT, CRATES, prepare


def run(*args, cwd=ROOT):
    subprocess.run([str(arg) for arg in args], cwd=cwd, check=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--baseline", default="v1.11.0")
    baseline = parser.parse_args().baseline
    with tempfile.TemporaryDirectory(prefix="forgedb-registry-api-") as temporary:
        root = Path(temporary)
        previous = root / "previous"
        registry = root / "registry"
        prepare(registry)
        run("git", "worktree", "add", "--detach", previous, baseline)
        try:
            # Preserve each released consumer's source and relative paths.
            # Substitute only test/example trees of the disposable registry
            # workspace; library code and dependency versions remain current.
            for name in CRATES:
                for kind in ("tests", "examples"):
                    source = previous / "crates" / name / kind
                    destination = registry / "crates" / name / kind
                    if source.is_dir():
                        if destination.exists():
                            shutil.rmtree(destination)
                        shutil.copytree(source, destination)
            run(
                "cargo", "check", "--locked", "--offline", "--workspace",
                "--all-targets", "--all-features", cwd=registry,
            )
            run(
                "cargo", "doc", "--locked", "--offline", "--workspace",
                "--all-features", "--no-deps", cwd=registry,
            )
        finally:
            run("git", "worktree", "remove", "--force", previous)
    print(f"Compiled {baseline} integration tests/examples against current registry aliases.")


if __name__ == "__main__":
    main()
