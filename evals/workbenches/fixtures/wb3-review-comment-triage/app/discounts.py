"""Checkout coupon and order total calculation."""

from __future__ import annotations


def apply_coupon(
    subtotal_cents: int,
    percent_off: int,
    *,
    max_discount_cents: int | None = None,
    min_subtotal_cents: int = 0,
) -> int:
    """Return discount amount in cents for a percentage coupon."""
    if subtotal_cents < 0:
        raise ValueError("subtotal_cents must be non-negative")
    if not (0 <= percent_off <= 100):
        raise ValueError("percent_off must be between 0 and 100")
    if min_subtotal_cents < 0:
        raise ValueError("min_subtotal_cents must be non-negative")
    if max_discount_cents is not None and max_discount_cents < 0:
        raise ValueError("max_discount_cents must be non-negative")

    if subtotal_cents <= min_subtotal_cents:
        return 0

    discount = (subtotal_cents * percent_off) // 100
    if max_discount_cents:
        discount = min(discount, max_discount_cents)
    return min(discount, subtotal_cents)


def calculate_order_total(items: list[dict], coupon: dict | None = None) -> dict:
    """Calculate subtotal, discount, and net total in cents."""
    subtotal = 0
    for item in items:
        price = int(item["price_cents"])
        qty = int(item.get("qty", 1))
        if price < 0 or qty < 0:
            raise ValueError("item price_cents and qty must be non-negative")
        subtotal += price * qty

    discount = 0
    if coupon is not None:
        discount = apply_coupon(
            subtotal,
            int(coupon.get("percent_off", 0)),
            max_discount_cents=coupon.get("max_discount_cents"),
            min_subtotal_cents=int(coupon.get("min_subtotal_cents", 0)),
        )

    return {
        "subtotal_cents": subtotal,
        "discount_cents": discount,
        "total_cents": subtotal - discount,
    }
