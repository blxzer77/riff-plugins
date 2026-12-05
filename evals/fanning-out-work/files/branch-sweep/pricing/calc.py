def total_cents(subtotal: int, rate: float = 0.0) -> int:
    # Base pricing formula
    return round(subtotal * (1.0 + rate))


def format_money(cents: int, currency: str = "USD") -> str:
    return f"{currency} {cents / 100:.2f}"
