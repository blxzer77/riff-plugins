from dataclasses import dataclass
from orders.discounts import promo_discount_cents
from orders.credits import apply_store_credit


@dataclass(frozen=True)
class Quote:
    subtotal_cents: int
    discount_cents: int
    credit_used_cents: int
    charge_cents: int


def build_quote(subtotal_cents: int, promo: str | None = None, credit_balance_cents: int = 0) -> Quote:
    discount = promo_discount_cents(subtotal_cents, promo)
    after_credit, credit_used = apply_store_credit(subtotal_cents, credit_balance_cents)
    charge = max(0, after_credit - discount)
    return Quote(
        subtotal_cents=subtotal_cents,
        discount_cents=discount,
        credit_used_cents=credit_used,
        charge_cents=charge,
    )
