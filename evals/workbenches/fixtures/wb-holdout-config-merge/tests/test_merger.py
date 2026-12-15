from __future__ import annotations

import json
import tempfile
import unittest
from pathlib import Path

from cfg.merger import merge_config


class MergerBasicTest(unittest.TestCase):
    def test_creates_new_config(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "settings.json"
            res = merge_config(p, {"mode": "fast"})
            self.assertEqual(res["mode"], "fast")
            self.assertEqual(json.loads(p.read_text(encoding="utf-8"))["mode"], "fast")


if __name__ == "__main__":
    unittest.main()
