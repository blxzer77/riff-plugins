"""Shared validation constants for reporting and archival."""

from __future__ import annotations

import re

ALLOWED_SORT_COLS = frozenset({"created_at", "amount_cents", "refund_id"})
ALLOWED_DIRECTIONS = frozenset({"ASC", "DESC"})
ARCHIVE_NAME_RE = re.compile(r"^[a-zA-Z0-9_-]{1,64}\.csv$")
