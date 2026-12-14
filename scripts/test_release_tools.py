import tempfile
import unittest
import tarfile
import zipfile
from pathlib import Path

from release_check import sha256, verify_assets, workspace_version


class ReleaseTools(unittest.TestCase):
    def test_workspace_metadata(self):
        self.assertRegex(workspace_version(), r"^\d+\.\d+\.\d+$")

    def test_verify_asset_names_and_checksums(self):
        version = "3.7.11"
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            binary = directory / "source"
            binary.write_bytes(b"test executable")
            linux = directory / f"forgedb-v{version}-linux-x86_64.tar.gz"
            windows = directory / f"forgedb-v{version}-windows-x86_64.zip"
            with tarfile.open(linux, "w:gz") as archive:
                archive.add(binary, arcname="forgedb")
            with zipfile.ZipFile(windows, "w") as archive:
                archive.write(binary, arcname="forgedb.exe")
            binary.unlink()
            for path in (linux, windows):
                path.with_name(path.name + ".sha256").write_text(
                    f"{sha256(path)}  {path.name}\n", encoding="ascii"
                )
            sbom = {
                "spdxVersion": "SPDX-2.3",
                "SPDXID": "SPDXRef-DOCUMENT",
                "name": "ForgeDB Cargo workspace",
                "packages": [
                    {"name": name, "versionInfo": version}
                    for name in (
                        "forgedb",
                        "forgedb-cli",
                        "forgedb-core",
                        "forgedb-fs",
                        "forgedb-manifest",
                        "forgedb-sstable",
                        "forgedb-wal",
                    )
                ],
                "relationships": [],
            }
            (directory / f"forgedb-v{version}.spdx.json").write_text(
                json.dumps(sbom), encoding="utf-8"
            )
            verify_assets(version, directory)
            with self.assertRaises(ValueError):
                verify_assets("3.7.12", directory)
            windows.write_bytes(b"corrupted")
            with self.assertRaises(ValueError):
                verify_assets(version, directory)


if __name__ == "__main__":
    unittest.main()
