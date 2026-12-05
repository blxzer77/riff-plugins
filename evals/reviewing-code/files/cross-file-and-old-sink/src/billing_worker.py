"""Consumes serialized invoice events from the billing queue."""


def accumulate_cents(events: list[dict]) -> int:
    """Sum billed amounts across a batch of invoice events."""
    total = 0
    for event in events:
        total += int(event["total_cents"])
    return total
