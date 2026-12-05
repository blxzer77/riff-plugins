import json
from pathlib import Path


def summarize_log(path: str | Path) -> str:
    """Summarize NDJSON request logs by service, preserving first-seen service order."""
    with open(path, "r", encoding="utf-8") as fh:
        raw_lines = fh.readlines()

    events = [json.loads(line) for line in raw_lines if line.strip()]
    by_service: dict[str, list[dict]] = {}
    for ev in events:
        svc = ev["service"]
        by_service.setdefault(svc, []).append(ev)

    rows = []
    for svc, items in by_service.items():
        count = len(items)
        errors = sum(1 for item in items if item["status"] >= 500)
        total_ms = sum(item["latency_ms"] for item in items)
        max_ms = max(item["latency_ms"] for item in items)
        rows.append({
            "service": svc,
            "count": count,
            "errors": errors,
            "avg_ms": round(total_ms / count, 2),
            "max_ms": round(max_ms, 2),
        })
    return json.dumps(rows, indent=2)
