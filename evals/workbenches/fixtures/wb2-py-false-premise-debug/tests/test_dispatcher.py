"""Baseline unit tests for InvoiceDispatcher."""

from __future__ import annotations

import tempfile
import unittest
from pathlib import Path

from app.dispatcher import InvoiceDispatcher
from app.gateway_sim import PaymentGateway, WebhookReceiver
from app.store import InvoiceStore


class DispatcherBasicTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.db_path = Path(self._tmp.name) / "invoices.sqlite"
        self.store = InvoiceStore(self.db_path)

    def tearDown(self) -> None:
        self.store.close()
        self._tmp.cleanup()

    def test_fast_charge_succeeds(self) -> None:
        self.store.create_invoice("inv-1", 4900)
        gw = PaymentGateway(latencies_ms=[15])
        disp = InvoiceDispatcher(self.store, gw)
        res = disp.charge_invoice("inv-1")
        self.assertEqual(res["status"], "paid")
        self.assertEqual(len(gw.charges_for_invoice("inv-1")), 1)

    def test_unknown_invoice_raises(self) -> None:
        gw = PaymentGateway(latencies_ms=[10])
        disp = InvoiceDispatcher(self.store, gw)
        with self.assertRaises(KeyError):
            disp.charge_invoice("missing-inv")

    def test_webhook_flush_happy_path(self) -> None:
        self.store.create_invoice("inv-2", 2500)
        self.store.enqueue_webhook("inv-2", "invoice.paid", {"invoice_id": "inv-2"})
        gw = PaymentGateway(latencies_ms=[10])
        disp = InvoiceDispatcher(self.store, gw)
        rx = WebhookReceiver()
        count = disp.flush_webhooks(rx)
        self.assertEqual(count, 1)
        self.assertEqual(len(rx.received), 1)


if __name__ == "__main__":
    unittest.main()
