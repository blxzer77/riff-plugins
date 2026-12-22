"""Correctness tests for the partner rollup report."""

from __future__ import annotations

import json
import sqlite3
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

from analytics.report import generate_report
from scripts.gen_sample import generate_db


class ReportCorrectnessTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.tmp = Path(self._tmp.name)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_dedup_void_and_metrics(self) -> None:
        db = self.tmp / "hand.sqlite"
        schema = (Path(__file__).resolve().parent.parent / "analytics" / "schema.sql").read_text(encoding="utf-8")
        conn = sqlite3.connect(str(db))
        conn.executescript(schema)
        conn.executemany(
            "INSERT INTO partner_tiers(partner_id, tier, fee_bps) VALUES (?, ?, ?)",
            [("p1", "growth", 200), ("p2", "enterprise", 100), ("p3", "starter", 300)],
        )
        meta = json.dumps({"region": "us-east"})
        conn.executemany(
            "INSERT INTO events VALUES (?, ?, ?, ?, ?, ?, ?)",
            [
                (1, "p1", "tx_1", "void", 5000, "2026-03-01T00:00:00Z", meta),
                (2, "p1", "tx_1", "settled", 5000, "2026-03-01T00:01:00Z", meta),
                # Two settled events exactly 3600s apart (inclusive window -> burst = 13000)
                (3, "p1", "tx_2", "settled", 10000, "2026-03-01T02:00:00Z", meta),
                (4, "p1", "tx_2", "settled", 99999, "2026-03-01T02:05:00Z", meta),
                (5, "p1", "tx_3", "refunded", 2000, "2026-03-01T02:10:00Z", meta),
                (6, "p1", "tx_5", "settled", 3000, "2026-03-01T01:00:00Z", meta),
                (7, "p2", "tx_4", "settled", 4000, "2026-03-01T03:00:00Z", meta),
            ],
        )
        conn.commit()
        conn.close()

        rep = generate_report(db)
        self.assertEqual(rep["partner_count"], 2)
        self.assertEqual(rep["valid_event_count"], 4)
        self.assertEqual(rep["total_net_cents"], 15000)
        p1 = rep["partners"][0]
        self.assertEqual(p1["partner_id"], "p1")
        self.assertEqual(p1["gross_cents"], 13000)
        self.assertEqual(p1["refund_cents"], 2000)
        self.assertEqual(p1["net_cents"], 11000)
        self.assertEqual(p1["fee_cents"], 220)
        self.assertEqual(p1["p95_settled_cents"], 3000)
        self.assertEqual(p1["max_1h_burst_cents"], 13000)
        self.assertEqual(p1["share_bps"], 7333)

    def test_cli_outputs_valid_json(self) -> None:
        db = generate_db(self.tmp / "small.sqlite", num_events=200, num_partners=10, seed=7)
        proc = subprocess.run(
            [sys.executable, "-B", "-m", "analytics.cli", "--db", str(db)],
            cwd=Path(__file__).resolve().parent.parent,
            capture_output=True, text=True, check=True,
        )
        data = json.loads(proc.stdout)
        self.assertGreater(data["partner_count"], 0)
        self.assertGreater(data["valid_event_count"], 0)


if __name__ == "__main__":
    unittest.main()
