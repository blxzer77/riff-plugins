"""Background worker draining OrderQueue into the idempotent Ledger."""

from __future__ import annotations

from ledger import Ledger
from queue_store import OrderQueue


def process_next(queue: OrderQueue, ledger: Ledger) -> str:
    item = queue.dequeue()
    if item is None:
        return "empty"
    recorded = ledger.record_once(item["order_id"], item["amount_cents"])
    return "recorded" if recorded else "duplicate_skipped"
