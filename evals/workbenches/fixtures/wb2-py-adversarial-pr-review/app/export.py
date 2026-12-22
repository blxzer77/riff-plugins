"""Refund reporting and export helpers."""

from __future__ import annotations

import csv
from pathlib import Path


def write_summary_csv(rows: list[dict], out_path: str | Path) -> int:
    path = Path(out_path)
    with path.open("w", newline="", encoding="utf-8") as fh:
        writer = csv.DictWriter(fh, fieldnames=["order_id", "amount_cents"])
        writer.writeheader()
        for row in rows:
            writer.writerow({"order_id": row["order_id"], "amount_cents": row["amount_cents"]})
    return len(rows)
