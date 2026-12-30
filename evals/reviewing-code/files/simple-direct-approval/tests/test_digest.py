import json
import unittest

from src.digest import format_digest, load_daily_jobs


class DigestTests(unittest.TestCase):
    def setUp(self):
        self.records = load_daily_jobs(
            [
                {"name": "nightly-sync", "status": "ok", "duration_ms": 420},
                {"name": "billing,eu", "status": "warn", "duration_ms": 1850},
            ]
        )

    def test_text_format(self):
        out = format_digest(self.records, fmt="text")
        self.assertEqual(out, "nightly-sync\tok\t420ms\nbilling,eu\twarn\t1850ms")

    def test_json_format(self):
        out = json.loads(format_digest(self.records, fmt="json"))
        self.assertEqual(len(out), 2)
        self.assertEqual(out[0]["name"], "nightly-sync")

    def test_csv_format(self):
        out = format_digest(self.records, fmt="csv")
        self.assertEqual(
            out,
            'name,status,duration_ms\nnightly-sync,ok,420\n"billing,eu",warn,1850',
        )

    def test_csv_empty(self):
        self.assertEqual(format_digest([], fmt="csv"), "name,status,duration_ms")

    def test_unsupported_format(self):
        with self.assertRaises(ValueError):
            format_digest(self.records, fmt="xml")
