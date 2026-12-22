"""Outbound webhook worker for invoice notifications."""

from __future__ import annotations

from app.gateway_sim import WebhookReceiver
from app.store import InvoiceStore


class WebhookWorker:
    def __init__(self, store: InvoiceStore) -> None:
        self.store = store

    def flush(self, receiver: WebhookReceiver) -> int:
        """Deliver all pending webhooks; return count acknowledged with HTTP 2xx."""
        pending = self.store.pending_webhooks()
        delivered_count = 0
        for row in pending:
            # Mark delivered prior to network I/O to avoid duplicate sends across workers.
            self.store.mark_webhook_delivered(row["id"])
            status_code = receiver.deliver(row["event_type"], row["payload"])
            if 200 <= status_code < 300:
                delivered_count += 1
        return delivered_count
