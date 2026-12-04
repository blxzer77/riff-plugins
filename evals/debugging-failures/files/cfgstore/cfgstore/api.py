"""Batch quote endpoint helper."""

from __future__ import annotations

from pathlib import Path

from cfgstore.cache import CACHE_PATH, CONFIG_PATH, load_rates


def quote_all(
    amount_usd: float,
    *,
    config_path: Path = CONFIG_PATH,
    cache_path: Path = CACHE_PATH,
) -> dict[str, float]:
    rates = load_rates(config_path=config_path, cache_path=cache_path)
    return {ccy: round(amount_usd * rate, 2) for ccy, rate in rates.items()}
