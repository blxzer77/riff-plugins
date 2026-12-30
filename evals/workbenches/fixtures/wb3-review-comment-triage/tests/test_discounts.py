"""Unit tests for checkout coupons."""

from __future__ import annotations

import unittest

from app.discounts import apply_coupon, calculate_order_total


class DiscountTests(unittest.TestCase):
    def test_percentage_coupon_above_minimum(self) -> None:
        self.assertEqual(apply_coupon(10000, 15, min_subtotal_cents=5000), 1500)

    def test_percentage_coupon_below_minimum_returns_zero(self) -> None:
        self.assertEqual(apply_coupon(4000, 20, min_subtotal_cents=5000), 0)

    def test_max_discount_cap_positive(self) -> None:
        self.assertEqual(apply_coupon(10000, 50, max_discount_cents=1200), 1200)

    def test_calculate_order_total_without_coupon(self) -> None:
        res = calculate_order_total([{"price_cents": 1500, "qty": 2}])
        self.assertEqual(res["subtotal_cents"], 3000)
        self.assertEqual(res["discount_cents"], 0)
        self.assertEqual(res["total_cents"], 3000)


if __name__ == "__main__":
    unittest.main()
