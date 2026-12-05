import unittest

from shop import billing, db, orders, shipping


class FlowTests(unittest.TestCase):
    def setUp(self):
        db.reset()
        orders.init_schema()
        shipping.init_schema()

    def test_place_dispatch_and_invoice(self):
        orders.place_order("ORD-1", 2500, "10 Main St")
        self.assertEqual(orders.get_order("ORD-1")["status"], "pending")
        self.assertEqual(shipping.get_shipment("ORD-1")["dispatched"], 0)
        self.assertEqual(billing.invoice_summary("ORD-1"), "Invoice ORD-1: 2500 (pending)")

        result = shipping.dispatch_shipment("ORD-1")
        self.assertEqual(result["order_status"], "shipped")
        self.assertEqual(orders.get_order("ORD-1")["status"], "shipped")
        self.assertEqual(shipping.get_shipment("ORD-1")["dispatched"], 1)
        self.assertEqual(billing.invoice_summary("ORD-1"), "Invoice ORD-1: 2500 (shipped)")
