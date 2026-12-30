import unittest

from app.invoices import format_invoice


class InvoiceTests(unittest.TestCase):
    def test_formats_explicit_currency(self) -> None:
        out = format_invoice({"id": "inv-1", "amount_cents": 1250, "currency": "eur"})
        self.assertEqual(out["currency"], "EUR")
        self.assertEqual(out["display"], "EUR 12.50")
