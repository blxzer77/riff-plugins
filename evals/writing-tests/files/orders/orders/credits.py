def apply_store_credit(amount_due_cents: int, credit_balance_cents: int) -> tuple[int, int]:
    """Returns (remaining_due_cents, credit_used_cents)."""
    used = min(amount_due_cents, max(0, credit_balance_cents))
    return amount_due_cents - used, used
