"""Daily ops job digest formatter."""

from __future__ import annotations

import csv
import io
import json
from dataclasses import dataclass


@dataclass(frozen=True)
class JobRecord:
    name: str
    status: str
    duration_ms: int


def load_daily_jobs(rows: list[dict[str, object]]) -> list[JobRecord]:
    """Validate raw rows from the internal scheduler table."""
    records: list[JobRecord] = []
    for row in rows:
        name = str(row["name"]).strip()
        status = str(row["status"]).strip()
        duration_ms = int(row["duration_ms"])
        if not name or not status or duration_ms < 0:
            raise ValueError(f"invalid job row: {row!r}")
        records.append(JobRecord(name=name, status=status, duration_ms=duration_ms))
    return records


def format_digest(records: list[JobRecord], fmt: str = "text") -> str:
    """Format validated daily job records as text, JSON, or CSV."""
    if fmt == "text":
        return "\n".join(
            f"{r.name}\t{r.status}\t{r.duration_ms}ms" for r in records
        )
    if fmt == "json":
        payload = [
            {"name": r.name, "status": r.status, "duration_ms": r.duration_ms}
            for r in records
        ]
        return json.dumps(payload, indent=2)
    if fmt == "csv":
        buf = io.StringIO(newline="")
        writer = csv.writer(buf, lineterminator="\n")
        writer.writerow(["name", "status", "duration_ms"])
        for r in records:
            writer.writerow([r.name, r.status, r.duration_ms])
        return buf.getvalue().removesuffix("\n")
    raise ValueError(f"unsupported format {fmt!r}; expected text, json, or csv")
