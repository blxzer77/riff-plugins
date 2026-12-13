"""Simple events feed module."""

EVENTS = [
    {"id": "ev-1", "topic": "deploy"},
    {"id": "ev-2", "topic": "build"},
    {"id": "ev-3", "topic": "test"},
    {"id": "ev-4", "topic": "alert"},
    {"id": "ev-5", "topic": "release"},
]


def list_events(params: dict | None = None) -> dict:
    """Return all events in legacy shape {"events": [...], "total": N}."""
    return {"events": list(EVENTS), "total": len(EVENTS)}
