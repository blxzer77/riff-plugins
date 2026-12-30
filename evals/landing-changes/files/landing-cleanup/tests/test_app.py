import unittest

from app import export_csv


class AppExportTests(unittest.TestCase):
    def test_export_csv(self) -> None:
        self.assertEqual(export_csv([("a", 1), ("b", 2)]), "name,count\na,1\nb,2\n")
