import json
import tempfile
import unittest
from pathlib import Path

from logagg.summarize import summarize_log


class SummarizeTest(unittest.TestCase):
    def test_basic_summary(self):
        with tempfile.TemporaryDirectory() as td:
            p = Path(td) / "sample.ndjson"
            p.write_text(
                '{"service": "beta", "status": 200, "latency_ms": 10.5}\n'
                '{"service": "alpha", "status": 503, "latency_ms": 50.0}\n'
                '{"service": "beta", "status": 500, "latency_ms": 20.5}\n',
                encoding="utf-8",
            )
            rows = json.loads(summarize_log(p))
            self.assertEqual([r["service"] for r in rows], ["beta", "alpha"])
            self.assertEqual(rows[0]["count"], 2)
            self.assertEqual(rows[0]["errors"], 1)
            self.assertEqual(rows[0]["avg_ms"], 15.5)
            self.assertEqual(rows[0]["max_ms"], 20.5)


if __name__ == "__main__":
    unittest.main()
