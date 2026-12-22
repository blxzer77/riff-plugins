"""HTTP ingress layer for order submissions."""

from __future__ import annotations

from queue_store import OrderQueue


def submit_order(queue: OrderQueue, order_id: str, amount_cents: int) -> dict:
    """Validate basic shape and push onto the work queue without deduplicating."""
    if not order_id or amount_cents <= 0:
        raise ValueError("invalid order payload")
    queue.enqueue({"order_id": order_id, "amount_cents": amount_cents})
    return {"accepted": True, "order_id": order_id}
