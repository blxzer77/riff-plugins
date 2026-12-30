"""Unit tests for retention cleanup helpers."""

from __future__ import annotations

import unittest

from app.cleanup import select_expired_records


class CleanupTests(unittest.TestCase):
    def test_empty_records_returns_empty(self) -> None:
        self.assertEqual(select_expired_records([], cutoff_ts=1000), [])


if __name__ == "__main__":
    unittest.main()
