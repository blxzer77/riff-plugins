"""Outbound webhook notification client."""

from __future__ import annotations

import json
import urllib.request


def notify_webhook(webhook_url: str, ticket: dict, timeout: float = 2.0) -> None:
    payload = json.dumps(
        {
            "event": "ticket.created",
            "ticket_id": ticket["id"],
            "customer_email": ticket["customer_email"],
            "priority": ticket["priority"],
        }
    ).encode("utf-8")
    req = urllib.request.Request(
        webhook_url,
        data=payload,
        headers={"Content-Type": "application/json"},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=timeout) as resp:
        resp.read()
