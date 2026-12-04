import json
import tempfile
import unittest
from pathlib import Path

from cfgstore.quote import convert


class QuoteTests(unittest.TestCase):
    def test_fresh_cache_converts(self):
        with tempfile.TemporaryDirectory() as tmp:
            cfg = Path(tmp) / "rates.json"
            cache = Path(tmp) / "cache.json"
            cfg.write_text(json.dumps({"EUR": 0.92}), encoding="utf-8")
            self.assertEqual(convert("EUR", 100.0, config_path=cfg, cache_path=cache), 92.0)
