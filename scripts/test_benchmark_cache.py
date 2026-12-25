import os
from pathlib import Path
import tempfile
import unittest

from benchmark_cache import evict_sst_pages


@unittest.skipUnless(os.name == "posix" and hasattr(os, "posix_fadvise"), "requires Linux")
class CacheTests(unittest.TestCase):
    def test_refuses_unowned_target_and_symlinks(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            with self.assertRaises(ValueError):
                evict_sst_pages(root, root)
            child = root / "data"
            child.mkdir()
            outside = root / "outside"
            outside.write_bytes(b"untouched")
            (child / "SST-000001.sst").symlink_to(outside)
            with self.assertRaises(RuntimeError):
                evict_sst_pages(child, root)
            self.assertEqual(outside.read_bytes(), b"untouched")

    def test_verifies_private_file_pages_or_fails_closed(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            child = root / "data"
            child.mkdir()
            (child / "SST-000001.sst").write_bytes(b"x" * 32768)
            try:
                receipt = evict_sst_pages(child, root)
            except RuntimeError as error:
                # The kernel is allowed to ignore advisory eviction, but no
                # unverifiable cache state should be reported as verified.
                self.assertIn("not verified", str(error))
            else:
                self.assertEqual(receipt["resident_after"], 0)
                self.assertGreater(receipt["pages"], 0)


if __name__ == "__main__":
    unittest.main()
