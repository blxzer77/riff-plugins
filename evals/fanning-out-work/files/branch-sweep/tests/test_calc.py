import unittest

from pricing.calc import format_money, total_cents


class CalcTest(unittest.TestCase):
    def test_base_total(self):
        self.assertEqual(total_cents(1000, 0.1), 1100)

    def test_format_usd(self):
        self.assertEqual(format_money(1250), "USD 12.50")


if __name__ == "__main__":
    unittest.main()
