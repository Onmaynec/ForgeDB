#!/usr/bin/env python3
"""Generate a dependency-free SPDX 2.3 SBOM from locked Cargo metadata."""
from __future__ import annotations

import argparse
import hashlib
import json
import os
import re
import subprocess
import tomllib
from datetime import datetime, timezone
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[1]
SPDX_VERSION = "SPDX-2.3"
HEX_64 = re.compile(r"^[0-9a-fA-F]{64}$")


def package_spdx_id(package_id: str) -> str:
    digest = hashlib.sha256(package_id.encode("utf-8")).hexdigest()[:20]
    return f"SPDXRef-Package-{digest}"


def build_document(
    metadata: dict[str, Any],
    lock_sha256: str,
    created: str,
) -> dict[str, Any]:
    packages = metadata.get("packages")
    if not isinstance(packages, list) or not packages:
        raise ValueError("Cargo metadata contains no packages")

    by_id: dict[str, dict[str, Any]] = {}
    for package in packages:
        package_id = package.get("id")
        if not isinstance(package_id, str) or not package_id:
            raise ValueError("Cargo metadata package has no stable ID")
        by_id[package_id] = package

    workspace_members = set(metadata.get("workspace_members", []))
    if not workspace_members or not workspace_members.issubset(by_id):
        raise ValueError("Cargo metadata has an invalid workspace member list")

    spdx_packages: list[dict[str, Any]] = []
    for package_id in sorted(by_id):
        package = by_id[package_id]
        name = package.get("name")
        version = package.get("version")
        if not isinstance(name, str) or not isinstance(version, str):
            raise ValueError(f"Cargo package {package_id!r} lacks name or version")

        item: dict[str, Any] = {
            "SPDXID": package_spdx_id(package_id),
            "name": name,
            "versionInfo": version,
            "downloadLocation": "NOASSERTION",
            "filesAnalyzed": False,
            "licenseConcluded": "NOASSERTION",
            "licenseDeclared": package.get("license") or "NOASSERTION",
            "copyrightText": "NOASSERTION",
            "externalRefs": [
                {
                    "referenceCategory": "PACKAGE-MANAGER",
                    "referenceType": "purl",
                    "referenceLocator": f"pkg:cargo/{name}@{version}",
                }
            ],
        }
        description = package.get("description")
        if isinstance(description, str) and description:
            item["summary"] = description
        checksum = package.get("checksum")
        if isinstance(checksum, str) and HEX_64.fullmatch(checksum):
            item["checksums"] = [
                {"algorithm": "SHA256", "checksumValue": checksum.lower()}
            ]
        spdx_packages.append(item)

    relationships: list[dict[str, str]] = []
    for package_id in sorted(workspace_members):
        relationships.append(
            {
                "spdxElementId": "SPDXRef-DOCUMENT",
                "relationshipType": "DESCRIBES",
                "relatedSpdxElement": package_spdx_id(package_id),
            }
        )

    resolved = metadata.get("resolve") or {}
    for node in sorted(resolved.get("nodes") or [], key=lambda value: value.get("id", "")):
        source_id = node.get("id")
        if source_id not in by_id:
            continue
        for dependency in sorted(node.get("deps") or [], key=lambda value: value.get("pkg", "")):
            target_id = dependency.get("pkg")
            if target_id not in by_id:
                continue
            relationships.append(
                {
                    "spdxElementId": package_spdx_id(source_id),
                    "relationshipType": "DEPENDS_ON",
                    "relatedSpdxElement": package_spdx_id(target_id),
                }
            )

    cargo_version = metadata.get("version")
    if cargo_version != 1:
        raise ValueError(f"Unsupported Cargo metadata version: {cargo_version!r}")

    return {
        "spdxVersion": SPDX_VERSION,
        "dataLicense": "CC0-1.0",
        "SPDXID": "SPDXRef-DOCUMENT",
        "name": "ForgeDB Cargo workspace",
        "documentNamespace": (
            "https://spdx.org/spdxdocs/forgedb-"
            + hashlib.sha256(lock_sha256.encode("ascii")).hexdigest()
        ),
        "creationInfo": {
            "creators": ["Tool: ForgeDB scripts/generate_sbom.py"],
            "created": created,
        },
        "packages": spdx_packages,
        "relationships": relationships,
    }


def cargo_metadata() -> dict[str, Any]:
    raw = subprocess.check_output(
        [
            "cargo",
            "metadata",
            "--locked",
            "--format-version",
            "1",
        ],
        cwd=ROOT,
    )
    return json.loads(raw)


def source_date() -> str:
    epoch = os.environ.get("SOURCE_DATE_EPOCH")
    if epoch is None:
        epoch = subprocess.check_output(
            ["git", "log", "-1", "--format=%ct"], cwd=ROOT, text=True
        ).strip()
    timestamp = datetime.fromtimestamp(int(epoch), timezone.utc)
    return timestamp.strftime("%Y-%m-%dT%H:%M:%SZ")


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--output", type=Path, required=True)
    parser.add_argument("--metadata", type=Path)
    args = parser.parse_args()

    metadata = (
        json.loads(args.metadata.read_text(encoding="utf-8"))
        if args.metadata
        else cargo_metadata()
    )
    lock_path = ROOT / "Cargo.lock"
    lock_sha = hashlib.sha256(lock_path.read_bytes()).hexdigest()
    document = build_document(metadata, lock_sha, source_date())

    output = args.output if args.output.is_absolute() else ROOT / args.output
    output.parent.mkdir(parents=True, exist_ok=True)
    output.write_text(json.dumps(document, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    print(
        f"SPDX SBOM generated: {output} "
        f"({len(document['packages'])} packages, {len(document['relationships'])} relationships)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
