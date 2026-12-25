"""Verify actual .crate archives and an installed CLI without publishing.

This deliberately uses a temporary Cargo local registry, not crates.io.
The index is derived from the normalized manifests actually in the archives.
Every dependency must resolve to an earlier archive at the exact version.
"""
import hashlib
import json
import os
import shutil
import subprocess
import tarfile
import tempfile
import tomllib
from pathlib import Path

from prepare_registry import CRATES, PREFIX, prepare


def run(*args, cwd):
    subprocess.run([str(arg) for arg in args], cwd=cwd, check=True)


def index_archive(archive, registry, name, version, previous):
    """Check release metadata and register only the verified archive bytes."""
    prefix = f"{name}-{version}"
    with tarfile.open(archive, "r:gz") as package:
        members = set(package.getnames())
        if f"{prefix}/LICENSE" not in members:
            raise ValueError(f"{name}: missing license file")
        with package.extractfile(f"{prefix}/Cargo.toml") as manifest:
            parsed = tomllib.loads(manifest.read().decode("utf-8"))

    metadata = parsed["package"]
    if (
        metadata["name"] != name or metadata["version"] != version
        or metadata["license"] != "MIT"
        or metadata.get("publish") != ["crates-io"]
        or not metadata.get("metadata", {}).get("docs", {}).get("rs", {}).get("all-features")
    ):
        raise ValueError(f"{name}: invalid normalized publishing metadata")
    # Current workspace contains only internal normal dependencies. Do not
    # silently invent index metadata if the dependency topology changes.
    if any(key in parsed for key in ("target", "dev-dependencies", "build-dependencies")):
        raise ValueError(f"{name}: review new dependency kinds")
    dependencies = []
    for alias, spec in parsed.get("dependencies", {}).items():
        actual = spec.get("package", alias)
        if (
            actual != PREFIX + alias or actual not in previous
            or spec.get("version") != f"={version}"
            or set(spec) - {"package", "version", "features", "optional", "default-features"}
        ):
            raise ValueError(f"{name}: unexpected dependency {alias}: {spec}")
        dependencies.append({
            "name": alias, "req": spec["version"],
            "features": spec.get("features", []), "optional": spec.get("optional", False),
            "default_features": spec.get("default-features", True), "target": None,
            "kind": "normal", "registry": None, "package": actual,
        })
    digest = hashlib.sha256(archive.read_bytes()).hexdigest()
    entry = {
        "name": name, "vers": version, "deps": dependencies, "cksum": digest,
        "features": parsed.get("features", {}), "yanked": False,
        "links": metadata.get("links"), "rust_version": metadata.get("rust-version"),
    }
    destination = registry / archive.name
    shutil.copyfile(archive, destination)
    index = registry / "index" / name[:2] / name[2:4] / name
    index.parent.mkdir(parents=True, exist_ok=True)
    index.write_text(json.dumps(entry) + "\n", encoding="utf-8")
    print(f"verified {archive.name} sha256={digest}", flush=True)


def main():
    with tempfile.TemporaryDirectory(prefix="forgedb-package-check-") as directory:
        root = Path(directory)
        workspace = root / "workspace"
        local_registry = root / "registry"
        (local_registry / "index").mkdir(parents=True)
        prepare(workspace)
        with (workspace / "Cargo.toml").open("rb") as source:
            version = tomllib.load(source)["workspace"]["package"]["version"]
        # Cargo's source replacement is invocation-local; no config file,
        # credentials, or real registry state are modified.
        cargo = (
            "cargo",
            "--config", 'source.crates-io.replace-with="forgedb-package-check"',
            "--config", "source.forgedb-package-check.local-registry="
            + json.dumps(str(local_registry)),
        )
        verified = set()
        for crate in CRATES:
            name = PREFIX + crate
            run(*cargo, "package", "--offline", "--all-features", "-p", name, cwd=workspace)
            archive = workspace / "target" / "package" / f"{name}-{version}.crate"
            index_archive(archive, local_registry, name, version, verified)
            verified.add(name)

        # Install from archived registry packages, with no path dependencies
        # and a fresh target and install root. Then invoke the installed binary.
        install_root = root / "install"
        run(
            *cargo, "install", "--offline", "--locked", "--debug",
            "--root", install_root, "--version", f"={version}",
            PREFIX + "forgedb-cli", cwd=root,
        )
        binary = install_root / "bin" / ("forgedb.exe" if os.name == "nt" else "forgedb")
        output = subprocess.check_output([str(binary), "--version"], text=True).strip()
        if output != f"ForgeDB {version}":
            raise ValueError(f"unexpected installed CLI version: {output!r}")
        print(f"installed local-registry CLI: {output}", flush=True)
    print("All seven archived packages verified offline; no publication performed.")


if __name__ == "__main__":
    main()
