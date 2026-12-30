import sqlite3
import unittest

from paginator import paginate
from queries import find_user


class PrTriageTests(unittest.TestCase):
    def test_paginate_pages(self) -> None:
        items = ["a", "b", "c", "d", "e"]
        self.assertEqual(paginate(items, page=1, size=2), ["a", "b"])
        self.assertEqual(paginate(items, page=2, size=2), ["c", "d"])
        self.assertEqual(paginate(items, page=3, size=2), ["e"])

    def test_find_user_parameterized_blocks_injection(self) -> None:
        conn = sqlite3.connect(":memory:")
        conn.execute("CREATE TABLE users (id TEXT PRIMARY KEY, email TEXT)")
        conn.execute("INSERT INTO users VALUES ('u1', 'alice@example.com')")
        self.assertEqual(find_user(conn, "u1"), ("u1", "alice@example.com"))
        self.assertIsNone(find_user(conn, "' OR '1'='1"))
