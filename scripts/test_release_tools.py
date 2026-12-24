import json
import tempfile
import struct
import unittest
import tarfile
import zipfile
from pathlib import Path

from create_release_archive import create_release_archive
from describe_binary_difference import describe_difference, pe_timestamp_range

from release_check import sha256, verify_assets, workspace_version


class ReleaseTools(unittest.TestCase):
    def test_pe_timestamp_difference_is_identified_without_normalizing(self):
        image = bytearray(512)
        image[:2] = b"MZ"
        struct.pack_into("<I", image, 0x3C, 0xF8)
        image[0xF8:0xFC] = b"PE\0\0"
        first = bytes(image)
        image[0x100] = 1
        second = bytes(image)
        self.assertEqual(pe_timestamp_range(first), (0x100, 0x104))
        report = describe_difference(first, second)
        self.assertIn("cmp byte 257", report)
        self.assertIn("first difference lies within PE COFF TimeDateStamp", report)
        self.assertIn("first=0x00000000 second=0x00000001", report)
        self.assertNotEqual(first, second)

    def test_binary_diagnostics_handle_truncated_and_non_pe_inputs(self):
        self.assertIsNone(pe_timestamp_range(b"MZ"))
        self.assertIsNone(pe_timestamp_range(b"MZ" + bytes(62)))
        self.assertIn("identical bytes", describe_difference(b"abc", b"abc"))
        self.assertIn("length difference", describe_difference(b"abc", b"abcd"))
        self.assertIn("cmp byte 3", describe_difference(b"abc", b"abd"))

    def test_workspace_metadata(self):
        self.assertRegex(workspace_version(), r"^\d+\.\d+\.\d+$")

    def test_release_archives_have_reproducible_metadata(self):
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            binary = directory / "forgedb"
            binary.write_bytes(b"deterministic executable bytes")
            epoch = 1_800_000_000

            for archive_format, suffix in (("tar.gz", ".tar.gz"), ("zip", ".zip")):
                first = directory / f"first{suffix}"
                second = directory / f"second{suffix}"
                create_release_archive(binary, first, archive_format, epoch)
                create_release_archive(binary, second, archive_format, epoch)
                self.assertEqual(first.read_bytes(), second.read_bytes())

                if archive_format == "tar.gz":
                    with tarfile.open(first, "r:gz") as archive:
                        members = archive.getmembers()
                        self.assertEqual(len(members), 1)
                        self.assertEqual(members[0].name, "forgedb")
                        self.assertEqual(members[0].mtime, epoch)
                        self.assertEqual(members[0].mode, 0o755)
                        self.assertEqual(archive.extractfile(members[0]).read(), binary.read_bytes())
                else:
                    with zipfile.ZipFile(first) as archive:
                        members = archive.infolist()
                        self.assertEqual(len(members), 1)
                        self.assertEqual(members[0].filename, "forgedb.exe")
                        self.assertEqual(archive.read(members[0]), binary.read_bytes())

    def test_release_archive_rejects_symlink_and_empty_binary(self):
        with tempfile.TemporaryDirectory() as temporary:
            directory = Path(temporary)
            target = directory / "target"
            target.write_bytes(b"payload")
            link = directory / "link"
            try:
                link.symlink_to(target)
            except (OSError, NotImplementedError):
                self.skipTest("symlinks are unavailable on this runner")
            with self.assertRaises(ValueError):
                create_release_archive(link, directory / "link.zip", "zip", 1_800_000_000)

            empty = directory / "empty"
            empty.write_bytes(b"")
            with self.assertRaises(ValueError):
                create_release_archive(empty, directory / "empty.zip", "zip", 1_800_000_000)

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
