"""Invoice domain state transitions; emits events without transport details."""

from notifications.webhook import dispatch_event


def mark_paid(invoice: dict) -> dict:
    updated = {**invoice, "status": "paid"}
    dispatch_event("invoice.paid", {"invoice_id": updated["id"]})
    return updated
