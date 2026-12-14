#!/usr/bin/env python3
"""Unit tests for the standalone SPDX SBOM generator."""
import unittest

from generate_sbom import build_document, package_spdx_id


class SbomGeneratorTests(unittest.TestCase):
    def metadata(self):
        return {
            "version": 1,
            "workspace_members": ["path+file:///repo#forgedb@1.2.3"],
            "packages": [
                {
                    "id": "path+file:///repo#forgedb@1.2.3",
                    "name": "forgedb",
                    "version": "1.2.3",
                    "license": "MIT",
                    "source": None,
                    "dependencies": [],
                },
                {
                    "id": "registry+https://github.com/rust-lang/crates.io-index#serde@1.0.0",
                    "name": "serde",
                    "version": "1.0.0",
                    "license": "MIT OR Apache-2.0",
                    "checksum": "a" * 64,
                    "dependencies": [],
                },
            ],
            "resolve": {
                "nodes": [
                    {
                        "id": "path+file:///repo#forgedb@1.2.3",
                        "deps": [
                            {
                                "name": "serde",
                                "pkg": "registry+https://github.com/rust-lang/crates.io-index#serde@1.0.0",
                                "dep_kinds": [{"kind": None, "target": None}],
                            }
                        ],
                    }
                ]
            },
        }

    def test_workspace_is_described_and_dependencies_are_linked(self):
        document = build_document(self.metadata(), "b" * 64, "2026-01-02T03:04:05Z")
        self.assertEqual(document["spdxVersion"], "SPDX-2.3")
        self.assertEqual(document["creationInfo"]["created"], "2026-01-02T03:04:05Z")
        workspace_id = package_spdx_id("path+file:///repo#forgedb@1.2.3")
        dependency_id = package_spdx_id(
            "registry+https://github.com/rust-lang/crates.io-index#serde@1.0.0"
        )
        self.assertIn(
            {
                "spdxElementId": "SPDXRef-DOCUMENT",
                "relationshipType": "DESCRIBES",
                "relatedSpdxElement": workspace_id,
            },
            document["relationships"],
        )
        self.assertIn(
            {
                "spdxElementId": workspace_id,
                "relationshipType": "DEPENDS_ON",
                "relatedSpdxElement": dependency_id,
            },
            document["relationships"],
        )

    def test_generation_is_deterministic_for_fixed_inputs(self):
        metadata = self.metadata()
        first = build_document(metadata, "c" * 64, "2026-01-02T03:04:05Z")
        second = build_document(metadata, "c" * 64, "2026-01-02T03:04:05Z")
        self.assertEqual(first, second)
        self.assertEqual(first["documentNamespace"], second["documentNamespace"])

    def test_invalid_workspace_metadata_is_rejected(self):
        metadata = self.metadata()
        metadata["workspace_members"] = ["missing"]
        with self.assertRaises(ValueError):
            build_document(metadata, "d" * 64, "2026-01-02T03:04:05Z")


if __name__ == "__main__":
    unittest.main()
