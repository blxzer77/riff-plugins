from __future__ import annotations

import tempfile
import unittest
from pathlib import Path

from app import db


class LedgerDbTest(unittest.TestCase):
    def test_create_and_list_entries(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "test.sqlite"
            db.init_db(path)
            eid = db.create_entry(path, "alice", "Travel", 5000)
            rows = db.list_entries(path)
            self.assertEqual(len(rows), 1)
            self.assertEqual(rows[0]["id"], eid)
            self.assertEqual(rows[0]["title"], "Travel")
            self.assertEqual(rows[0]["amount_cents"], 5000)


if __name__ == "__main__":
    unittest.main()
