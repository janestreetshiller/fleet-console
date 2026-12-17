"""Verify published archive and local patch checksums, not native UI behavior."""

import hashlib
import json
from pathlib import Path
import unittest

ROOT = Path(__file__).resolve().parents[1]


def source(path):
    return (ROOT / path).read_text(encoding="utf-8")


class PatchContract(unittest.TestCase):
    def test_published_provenance_and_unmodified_files(self):
        receipt = json.loads(source("OUROS-PATCH-PROVENANCE.json"))
        modified_paths = {record["path"] for record in receipt["modified_files"]}
        self.assertEqual(receipt["archive_sha256"], "979b45cfa6ec723b6f42330915a1b3769b930d02b2d505f9697f8ca602bee707")
        self.assertEqual(receipt["archive_size"], 5291873)
        self.assertEqual(len(receipt["upstream_files"]), 183)
        self.assertFalse(receipt["runtime_verified"])
        paths = set()
        for record in receipt["upstream_files"]:
            path = record["path"]
            self.assertNotIn(path, paths)
            paths.add(path)
            self.assertTrue((ROOT / path).is_file(), path)
            if path not in modified_paths:
                self.assertEqual(hashlib.sha256((ROOT / path).read_bytes()).hexdigest(), record["sha256"], path)
        self.assertIn("LICENSE-APACHE", paths)
        self.assertIn("Cargo.toml.orig", paths)
        self.assertEqual(hashlib.sha256((ROOT / "OUROS-PATCH.diff").read_bytes()).hexdigest(), receipt["patch_sha256"])
        for record in receipt["modified_files"]:
            self.assertEqual(hashlib.sha256((ROOT / record["path"]).read_bytes()).hexdigest(), record["patched_sha256"], record["path"])


if __name__ == "__main__":
    unittest.main(verbosity=2)
