"""Minimal in-memory document search."""

from __future__ import annotations

DOCS = [
    {"id": 1, "title": "Billing retries", "body": "How payment retries handle idempotency keys"},
    {"id": 2, "title": "Export CSV", "body": "Streaming large CSV invoice exports"},
    {"id": 3, "title": "Webhook signatures", "body": "Verifying HMAC webhook payloads"},
]


def search(query: str) -> list[dict]:
    q = query.lower().strip()
    if not q:
        return []
    return [d for d in DOCS if q in d["title"].lower() or q in d["body"].lower()]
