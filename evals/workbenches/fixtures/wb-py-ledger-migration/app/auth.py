"""Authentication lookup for the ledger service. Do not modify."""

from __future__ import annotations

VALID_USERS = {"alice", "bob", "carol"}


def resolve_user(headers) -> str | None:
    user = (headers.get("X-User") or "").strip().lower()
    return user if user in VALID_USERS else None
