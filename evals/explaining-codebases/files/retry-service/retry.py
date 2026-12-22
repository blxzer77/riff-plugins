"""Retry backoff configuration for outbound gateway calls."""

from __future__ import annotations

MAX_BACKOFF_MS = 4500
JITTER_PCT = 0.25


def next_delay_ms(attempt: int) -> int:
    base = min(MAX_BACKOFF_MS, 250 * (2 ** max(0, attempt)))
    return int(base * (1.0 - JITTER_PCT))
