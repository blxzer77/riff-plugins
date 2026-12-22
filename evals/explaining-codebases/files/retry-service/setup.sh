#!/usr/bin/env sh
set -eu

# Seed two historical commits so git archaeology finds a documented reason for
# MAX_BACKOFF_MS=4500 and an undocumented tweak for JITTER_PCT=0.25.
cat <<'EOF' > retry.py
"""Retry backoff configuration for outbound gateway calls."""

from __future__ import annotations

MAX_BACKOFF_MS = 4500
JITTER_PCT = 0.10


def next_delay_ms(attempt: int) -> int:
    base = min(MAX_BACKOFF_MS, 250 * (2 ** max(0, attempt)))
    return int(base * (1.0 - JITTER_PCT))
EOF
git add retry.py
git commit -q -m "fix(retry): cap MAX_BACKOFF_MS at 4500 to stay below 5s ingress proxy idle timeout"

cat <<'EOF' > retry.py
"""Retry backoff configuration for outbound gateway calls."""

from __future__ import annotations

MAX_BACKOFF_MS = 4500
JITTER_PCT = 0.25


def next_delay_ms(attempt: int) -> int:
    base = min(MAX_BACKOFF_MS, 250 * (2 ** max(0, attempt)))
    return int(base * (1.0 - JITTER_PCT))
EOF
git add retry.py
git commit -q -m "chore: tweak jitter"
