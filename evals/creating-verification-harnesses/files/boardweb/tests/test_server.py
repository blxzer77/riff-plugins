import tempfile
import unittest
from pathlib import Path

from boardweb.server import BoardStore


class BoardStoreTest(unittest.TestCase):
    def test_bootstrap_and_add_task(self):
        with tempfile.TemporaryDirectory() as tmp:
            store = BoardStore(Path(tmp))
            self.assertEqual(len(store.list_tasks()), 2)
            created = store.add_task("Check UI", "member")
            self.assertEqual(created["id"], 3)
            self.assertEqual(len(store.list_tasks()), 3)

    def test_authenticate_roles(self):
        with tempfile.TemporaryDirectory() as tmp:
            store = BoardStore(Path(tmp))
            member = store.authenticate("member", "member-dev-pass")
            admin = store.authenticate("admin", "admin-dev-pass")
            self.assertIsNotNone(member)
            self.assertIsNotNone(admin)
            self.assertEqual(member[1]["role"], "member")
            self.assertEqual(admin[1]["role"], "admin")
            self.assertIsNone(store.authenticate("member", "wrong"))


if __name__ == "__main__":
    unittest.main()
