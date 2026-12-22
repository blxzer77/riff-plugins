"""Webhook delivery registry and attempt log."""

from auth.tokens import sign_payload

DELIVERY_LOG: list[dict] = []


def dispatch_event(event_type: str, payload: dict) -> dict:
    sig = sign_payload("whsec_demo", str(payload).encode("utf-8"))
    record = {"event": event_type, "payload": payload, "sig": sig, "attempts": 1, "status": "sent"}
    DELIVERY_LOG.append(record)
    return record
