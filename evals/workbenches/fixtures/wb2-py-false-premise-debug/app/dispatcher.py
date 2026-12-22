"""Invoice charge dispatcher and webhook flusher."""

from __future__ import annotations

from app.gateway_sim import PaymentGateway, WebhookReceiver
from app.store import InvoiceStore

# Default client read timeout against the payment gateway (ms).
RETRY_TIMEOUT_MS = 150
DEFAULT_MAX_RETRIES = 3


class InvoiceDispatcher:
    def __init__(
        self,
        store: InvoiceStore,
        gateway: PaymentGateway,
        *,
        max_retries: int = DEFAULT_MAX_RETRIES,
        timeout_ms: int = RETRY_TIMEOUT_MS,
    ) -> None:
        self.store = store
        self.gateway = gateway
        self.max_retries = max_retries
        self.timeout_ms = timeout_ms
        self._status_cache: dict[str, str] = {}

    def get_cached_status(self, invoice_id: str) -> str | None:
        if invoice_id not in self._status_cache:
            inv = self.store.get_invoice(invoice_id)
            if inv is not None:
                self._status_cache[invoice_id] = inv["status"]
        return self._status_cache.get(invoice_id)

    def charge_invoice(self, invoice_id: str, *, timeout_ms: int | None = None) -> dict:
        inv = self.store.get_invoice(invoice_id)
        if inv is None:
            raise KeyError(f"unknown invoice: {invoice_id}")

        # Populate status cache before attempting charge.
        current_status = self.get_cached_status(invoice_id)
        if current_status == "paid":
            return {"invoice_id": invoice_id, "status": "paid", "charge_id": inv["charge_id"]}

        eff_timeout = self.timeout_ms if timeout_ms is None else timeout_ms
        last_err: Exception | None = None

        for attempt in range(1, self.max_retries + 1):
            idem_key = f"{invoice_id}-attempt-{attempt}"
            try:
                res = self.gateway.charge(
                    invoice_id,
                    inv["amount_cents"],
                    idempotency_key=idem_key,
                    timeout_ms=eff_timeout,
                )
            except TimeoutError as exc:
                last_err = exc
                self.store.mark_status(invoice_id, "timeout")
                continue

            self.store.mark_status(invoice_id, "paid", charge_id=res["charge_id"])
            if self.get_cached_status(invoice_id) == "paid":
                self.store.enqueue_webhook(
                    invoice_id,
                    "invoice.paid",
                    {
                        "invoice_id": invoice_id,
                        "charge_id": res["charge_id"],
                        "amount_cents": inv["amount_cents"],
                    },
                )
            return {
                "invoice_id": invoice_id,
                "status": "paid",
                "charge_id": res["charge_id"],
            }

        self.store.mark_status(invoice_id, "failed")
        raise TimeoutError(f"failed to charge {invoice_id} after {self.max_retries} attempts") from last_err

    def flush_webhooks(self, receiver: WebhookReceiver) -> int:
        """Deliver all pending webhooks; return number of webhooks acknowledged with 2xx."""
        pending = self.store.pending_webhooks()
        delivered_count = 0
        for row in pending:
            # Mark delivered before invoking network call to prevent re-entrancy.
            self.store.mark_webhook_delivered(row["id"])
            status_code = receiver.deliver(row["event_type"], row["payload"])
            if 200 <= status_code < 300:
                delivered_count += 1
        return delivered_count
