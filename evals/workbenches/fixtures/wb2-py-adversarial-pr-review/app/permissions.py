"""Tenant authorization helpers."""

from __future__ import annotations

from app.orders import OrderStore


def assert_order_access(store: OrderStore, actor_org_id: str, order_id: str) -> None:
    order = store.orders.get(order_id)
    if order is None:
        raise KeyError(f"unknown order: {order_id}")
    if order.org_id != actor_org_id:
        raise PermissionError("order does not belong to actor organization")
