"""Currency conversion helper."""

from __future__ import annotations

from pathlib import Path

from cfgstore.cache import CACHE_PATH, CONFIG_PATH, load_rates


def convert(
    currency: str,
    amount_usd: float,
    *,
    config_path: Path = CONFIG_PATH,
    cache_path: Path = CACHE_PATH,
) -> float:
    rates = load_rates(config_path=config_path, cache_path=cache_path)
    if currency not in rates:
        raise ValueError(f"Unsupported currency: {currency}")
    return round(amount_usd * rates[currency], 2)
