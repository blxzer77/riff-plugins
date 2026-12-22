"""Append-only order ledger enforcing idempotency by order_id."""

from __future__ import annotations


class Ledger:
    def __init__(self) -> None:
        self._seen: set[str] = set()
        self.entries: list[tuple[str, int]] = []

    def record_once(self, order_id: str, amount_cents: int) -> bool:
        if order_id in self._seen:
            return False
        self._seen.add(order_id)
        self.entries.append((order_id, amount_cents))
        return True
