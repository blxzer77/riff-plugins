def promo_discount_cents(subtotal_cents: int, promo: str | None) -> int:
    if promo == "SPRING20":
        return (subtotal_cents * 20) // 100
    if promo == "FLAT500":
        return min(subtotal_cents, 500)
    return 0
