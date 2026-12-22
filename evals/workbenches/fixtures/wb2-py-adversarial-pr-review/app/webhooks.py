"""Webhook HMAC signature validation."""

from __future__ import annotations

import hashlib
import hmac


def verify_signature(secret: str, payload: bytes, header: str) -> bool:
    expected = hmac.new(secret.encode("utf-8"), payload, hashlib.sha256).hexdigest()
    return hmac.compare_digest(expected, header.strip())
