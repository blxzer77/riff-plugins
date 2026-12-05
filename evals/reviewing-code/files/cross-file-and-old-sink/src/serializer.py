"""Serialization helpers for billing events."""


def serialize_invoice_event(invoice_id: str, total_cents: int, currency: str) -> dict:
    """Build a billing event payload for the downstream worker."""
    return {
        "invoice_id": invoice_id,
        "amount_cents": total_cents,
        "currency": currency,
    }
