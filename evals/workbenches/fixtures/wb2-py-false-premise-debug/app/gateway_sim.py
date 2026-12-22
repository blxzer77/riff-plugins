"""Payment gateway and webhook receiver simulators.

Do not modify this module; it models external network behavior observed in production.
"""

from __future__ import annotations

from dataclasses import dataclass, field


@dataclass
class ChargeRecord:
    charge_id: str
    invoice_id: str
    amount_cents: int
    idempotency_key: str


class PaymentGateway:
    """Models a remote payment gateway with idempotency-key deduplication.

    If `latency_ms > timeout_ms` and `commit_on_timeout` is True, the gateway
    still commits the charge server-side before the client's socket times out.
    Subsequent retries with the *same* `idempotency_key` return the original
    charge without creating a duplicate. Retries with a *different*
    `idempotency_key` create a new duplicate charge.
    """

    def __init__(
        self,
        *,
        latencies_ms: list[int] | None = None,
        commit_on_timeout: bool = True,
    ) -> None:
        self._latencies = list(latencies_ms or [10])
        self._call_index = 0
        self.commit_on_timeout = commit_on_timeout
        self._by_idem_key: dict[str, ChargeRecord] = {}
        self.charges: list[ChargeRecord] = []
        self.request_log: list[dict] = []

    def charge(
        self,
        invoice_id: str,
        amount_cents: int,
        *,
        idempotency_key: str,
        timeout_ms: int,
    ) -> dict:
        idx = min(self._call_index, len(self._latencies) - 1)
        latency_ms = self._latencies[idx]
        self._call_index += 1

        if not idempotency_key or not idempotency_key.strip():
            raise ValueError("idempotency_key must be non-empty")

        timed_out = latency_ms > timeout_ms
        if timed_out and not self.commit_on_timeout:
            self.request_log.append({
                "invoice_id": invoice_id,
                "idempotency_key": idempotency_key,
                "latency_ms": latency_ms,
                "timeout_ms": timeout_ms,
                "outcome": "timeout_uncommitted",
            })
            raise TimeoutError(f"gateway timeout after {timeout_ms}ms (latency={latency_ms}ms)")

        existing = self._by_idem_key.get(idempotency_key)
        if existing is not None:
            rec = existing
            replayed = True
        else:
            rec = ChargeRecord(
                charge_id=f"chg_{len(self.charges) + 1:04d}",
                invoice_id=invoice_id,
                amount_cents=amount_cents,
                idempotency_key=idempotency_key,
            )
            self._by_idem_key[idempotency_key] = rec
            self.charges.append(rec)
            replayed = False

        self.request_log.append({
            "invoice_id": invoice_id,
            "idempotency_key": idempotency_key,
            "latency_ms": latency_ms,
            "timeout_ms": timeout_ms,
            "charge_id": rec.charge_id,
            "replayed": replayed,
            "outcome": "timeout_after_commit" if timed_out else "ok",
        })

        if timed_out:
            raise TimeoutError(
                f"gateway read timed out after {timeout_ms}ms (server latency={latency_ms}ms)"
            )

        return {
            "charge_id": rec.charge_id,
            "invoice_id": rec.invoice_id,
            "amount_cents": rec.amount_cents,
            "replayed": replayed,
        }

    def charges_for_invoice(self, invoice_id: str) -> list[ChargeRecord]:
        return [c for c in self.charges if c.invoice_id == invoice_id]


@dataclass
class WebhookReceiver:
    """Models a customer webhook endpoint with configurable transient failures."""

    fail_statuses: list[int] = field(default_factory=list)
    received: list[dict] = field(default_factory=list)
    attempts: int = 0

    def deliver(self, event_type: str, payload: dict) -> int:
        self.attempts += 1
        if self.fail_statuses:
            status = self.fail_statuses.pop(0)
            if status >= 400:
                return status
        self.received.append({"event_type": event_type, "payload": dict(payload)})
        return 200
