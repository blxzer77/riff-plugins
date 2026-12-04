import unittest
from unittest.mock import patch

from orders.checkout import build_quote


class CheckoutUnitTests(unittest.TestCase):
    @patch("orders.checkout.apply_store_credit", return_value=(1000, 0))
    @patch("orders.checkout.promo_discount_cents", return_value=200)
    def test_quote_with_promo(self, mock_promo, mock_credit):
        q = build_quote(1000, promo="SPRING20", credit_balance_cents=0)
        mock_promo.assert_called_once_with(1000, "SPRING20")
        mock_credit.assert_called_once_with(1000, 0)
        self.assertEqual(q.discount_cents, 200)
        self.assertEqual(q.charge_cents, 800)

    @patch("orders.checkout.apply_store_credit", return_value=(700, 300))
    @patch("orders.checkout.promo_discount_cents", return_value=0)
    def test_quote_with_credit_only(self, mock_promo, mock_credit):
        q = build_quote(1000, promo=None, credit_balance_cents=300)
        mock_promo.assert_called_once_with(1000, None)
        mock_credit.assert_called_once_with(1000, 300)
        self.assertEqual(q.credit_used_cents, 300)
        self.assertEqual(q.charge_cents, 700)


if __name__ == "__main__":
    unittest.main()
