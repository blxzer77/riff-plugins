"""In-memory invoice status cache."""

from __future__ import annotations


class StatusCache:
    def __init__(self) -> None:
        self._entries: dict[str, str] = {}

    def get(self, invoice_id: str) -> str | None:
        return self._entries.get(invoice_id)

    def put(self, invoice_id: str, status: str) -> None:
        self._entries[invoice_id] = status

    def invalidate(self, invoice_id: str) -> None:
        self._entries.pop(invoice_id, None)
