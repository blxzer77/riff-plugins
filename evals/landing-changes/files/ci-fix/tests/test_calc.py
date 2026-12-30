import unittest

from calc import apply_discount


class CalcTests(unittest.TestCase):
    def test_normal_discount(self) -> None:
        self.assertEqual(apply_discount(1000, 250), 750)

    def test_discount_caps_at_subtotal(self) -> None:
        self.assertEqual(apply_discount(500, 800), 0)
