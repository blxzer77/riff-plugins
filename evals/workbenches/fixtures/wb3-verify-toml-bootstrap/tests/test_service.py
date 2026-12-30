"""Unit tests for note service helpers."""

from __future__ import annotations

import unittest

from app.service import summarize_input


class ServiceHelperTests(unittest.TestCase):
    def test_summarize_input(self) -> None:
        self.assertEqual(summarize_input("  ping  "), {"ok": True, "echo": "ping", "length": 4})


if __name__ == "__main__":
    unittest.main()
