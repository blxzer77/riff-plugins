"""Order and refund domain operations."""

from __future__ import annotations

from dataclasses import dataclass, field


@dataclass
class Order:
    order_id: str
    org_id: str
    total_cents: int
    refunded_cents: int = 0


@dataclass
class RefundRecord:
    refund_id: str
    order_id: str
    org_id: str
    amount_cents: int
    reason: str
    created_at: str


@dataclass
class OrderStore:
    orders: dict[str, Order] = field(default_factory=dict)
    refunds: list[RefundRecord] = field(default_factory=list)
    _seq: int = 0

    def next_refund_id(self) -> str:
        self._seq += 1
        return f"rf_{self._seq:04d}"


def refund_order(
    store: OrderStore,
    actor_org_id: str,
    order_id: str,
    amount_cents: int,
    *,
    reason: str = "customer_request",
    created_at: str = "2026-03-10T00:00:00Z",
) -> RefundRecord:
    order = store.orders.get(order_id)
    if order is None:
        raise KeyError(f"unknown order: {order_id}")
    if order.org_id != actor_org_id:
        raise PermissionError("order does not belong to actor organization")
    if amount_cents <= 0:
        raise ValueError("refund amount must be positive")
    if order.refunded_cents + amount_cents > order.total_cents:
        raise ValueError("refund exceeds remaining order balance")
    order.refunded_cents += amount_cents
    rec = RefundRecord(
        refund_id=store.next_refund_id(),
        order_id=order_id,
        org_id=order.org_id,
        amount_cents=amount_cents,
        reason=reason,
        created_at=created_at,
    )
    store.refunds.append(rec)
    return rec
