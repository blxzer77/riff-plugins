import unittest

from ticketsapp import VERSION


class BasicTest(unittest.TestCase):
    def test_version(self):
        self.assertEqual(VERSION, "2.0")


if __name__ == "__main__":
    unittest.main()
