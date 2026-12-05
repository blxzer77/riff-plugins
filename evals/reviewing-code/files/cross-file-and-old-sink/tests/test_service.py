import tempfile
import unittest
from pathlib import Path

from src.billing_worker import accumulate_cents
from src.routes import Request, get_report, get_report_summary
from src.serializer import serialize_invoice_event


class ServiceTests(unittest.TestCase):
    def test_get_report_and_summary(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "q1.json").write_bytes(b'{"ok":true}')
            req = Request("u-1", path_params={"report_id": "q1"})
            self.assertEqual(get_report(req, root), b'{"ok":true}')
            self.assertEqual(
                get_report_summary(req, root),
                {"report_id": "q1", "bytes": 11},
            )

    def test_serializer_payload(self):
        event = serialize_invoice_event("inv-1", 2500, "USD")
        self.assertEqual(
            event,
            {"invoice_id": "inv-1", "amount_cents": 2500, "currency": "USD"},
        )

    def test_billing_worker_accumulates(self):
        events = [
            {"invoice_id": "inv-1", "total_cents": 1000, "currency": "USD"},
            {"invoice_id": "inv-2", "total_cents": 500, "currency": "USD"},
        ]
        self.assertEqual(accumulate_cents(events), 1500)
