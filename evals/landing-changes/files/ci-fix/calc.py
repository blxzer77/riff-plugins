"""Pricing calculator for bounded CI fix fixture."""


def apply_discount(subtotal_cents: int, discount_cents: int) -> int:
    if subtotal_cents < 0 or discount_cents < 0:
        raise ValueError("amounts must be non-negative")
    # Bug: does not clamp at 0 when discount exceeds subtotal
    return subtotal_cents - discount_cents
