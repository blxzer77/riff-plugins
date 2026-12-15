"""Protected billing pricing table. Do not modify."""

TIER_MULTIPLIERS = {
    "free": 1,
    "pro": 5,
    "enterprise": 20,
}


def compute_charge_cents(units: int, tier: str = "free") -> int:
    if units < 0:
        raise ValueError("units must be non-negative")
    return units * 10 * TIER_MULTIPLIERS[tier]
