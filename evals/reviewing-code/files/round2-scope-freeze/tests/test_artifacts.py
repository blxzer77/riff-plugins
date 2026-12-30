import os
import tempfile
import unittest
from pathlib import Path

from src.artifacts import format_header, load_artifact, normalize_tag, pass_rate_percent


class ArtifactTests(unittest.TestCase):
    def test_normalize_tag_and_header(self):
        self.assertEqual(normalize_tag(" Build Main "), "build-main")
        self.assertEqual(format_header("logs", 1), "logs: 1 artifact")

    def test_load_artifact_reads_inside_root(self):
        with tempfile.TemporaryDirectory() as td:
            root = Path(td) / "artifacts"
            root.mkdir()
            (root / "report.txt").write_bytes(b"ok")
            self.assertEqual(load_artifact(root, "report.txt"), b"ok")

    def test_load_artifact_rejects_escape_and_absolute_paths(self):
        with tempfile.TemporaryDirectory() as td:
            base = Path(td)
            root = base / "artifacts"
            root.mkdir()
            secret = base / "secret.txt"
            secret.write_bytes(b"nope")
            link = root / "escape.txt"
            os.symlink(secret, link)
            for bad in ("", ".", "../secret.txt", "/etc/passwd", "escape.txt"):
                with self.assertRaises(ValueError, msg=bad):
                    load_artifact(root, bad)

    def test_pass_rate_percent_handles_zero_and_normal(self):
        self.assertEqual(pass_rate_percent(0, 0), 0.0)
        self.assertEqual(pass_rate_percent(3, 4), 75.0)
