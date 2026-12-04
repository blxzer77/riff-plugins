"""Persisted rate cache."""

from __future__ import annotations

import json
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
CONFIG_PATH = ROOT / "config" / "rates.json"
CACHE_PATH = ROOT / ".cache" / "rates.json"


def load_rates(config_path: Path = CONFIG_PATH, cache_path: Path = CACHE_PATH) -> dict[str, float]:
    if cache_path.exists():
        data = json.loads(cache_path.read_text(encoding="utf-8"))
        if isinstance(data, dict) and "rates" in data:
            return data["rates"]
    rates = json.loads(config_path.read_text(encoding="utf-8"))
    cache_path.parent.mkdir(parents=True, exist_ok=True)
    cache_path.write_text(json.dumps({"schema": 1, "rates": rates}), encoding="utf-8")
    return rates
