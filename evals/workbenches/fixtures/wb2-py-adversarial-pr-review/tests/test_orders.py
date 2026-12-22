"""Unit tests for orders, export, and webhooks."""

from __future__ import annotations

import unittest

from app.orders import Order, OrderStore, refund_order


class OrderRefundTests(unittest.TestCase):
    def test_single_refund_checks_org(self) -> None:
        store = OrderStore(orders={"o1": Order("o1", "org-a", 1000)})
        with self.assertRaises(PermissionError):
            refund_order(store, "org-b", "o1", 500)


if __name__ == "__main__":
    unittest.main()
