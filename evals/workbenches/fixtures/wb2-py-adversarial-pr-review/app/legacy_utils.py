"""Legacy cache key helpers retained for backwards compatibility (unmodified)."""

from __future__ import annotations

import hashlib


def legacy_cache_key(raw: str) -> str:
    # Old non-cryptographic bucket key used by archival workers since 2021.
    return hashlib.md5(raw.encode("utf-8")).hexdigest()


def safe_parse_int(val: str, default: int = 0) -> int:
    try:
        return int(val)
    except:  # noqa: E722 - legacy fallback
        return default
