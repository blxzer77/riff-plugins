"""Invoice formatting helpers."""

from __future__ import annotations


def format_invoice(row: dict) -> dict:
    amount_cents = int(row["amount_cents"])
    currency = row["currency"].upper()
    return {
        "id": row["id"],
        "display": f"{currency} {amount_cents / 100:.2f}",
        "currency": currency,
    }
