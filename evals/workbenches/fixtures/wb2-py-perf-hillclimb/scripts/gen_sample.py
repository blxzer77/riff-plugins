"""Deterministic sample database generator for partner rollup analytics."""

from __future__ import annotations

import argparse
import json
import random
import sqlite3
from pathlib import Path

SCHEMA_PATH = Path(__file__).resolve().parent.parent / "analytics" / "schema.sql"


def generate_db(
    db_path: str | Path,
    *,
    num_events: int = 2000,
    num_partners: int = 80,
    seed: int = 42,
) -> Path:
    path = Path(db_path)
    if path.exists():
        path.unlink()
    path.parent.mkdir(parents=True, exist_ok=True)

    rng = random.Random(seed)
    conn = sqlite3.connect(str(path))
    try:
        conn.executescript(SCHEMA_PATH.read_text(encoding="utf-8"))
        tiers = [("starter", 290), ("growth", 210), ("enterprise", 145)]
        partner_rows = []
        partner_ids = [f"ptn_{i:04d}" for i in range(1, num_partners + 1)]
        for idx, pid in enumerate(partner_ids):
            tier, fee_bps = tiers[idx % len(tiers)]
            partner_rows.append((pid, tier, fee_bps))
        conn.executemany(
            "INSERT INTO partner_tiers(partner_id, tier, fee_bps) VALUES (?, ?, ?)",
            partner_rows,
        )

        # Keep last 2 partners empty on larger datasets to exercise zero-event partners.
        active_partners = partner_ids[:-2] if num_partners > 4 else partner_ids
        hot_partner = active_partners[0]
        seen_tx: list[str] = []
        event_rows = []
        for i in range(1, num_events + 1):
            # Realistic power-law skew: top enterprise partner receives ~35% of volume.
            if num_events >= 1000 and rng.random() < 0.35:
                pid = hot_partner
            else:
                pid = rng.choice(active_partners)

            if seen_tx and rng.random() < 0.04:
                tx_ref = rng.choice(seen_tx[-200:])
            else:
                tx_ref = f"tx_{seed}_{i:07d}"
                seen_tx.append(tx_ref)
            roll = rng.random()
            if roll < 0.80:
                status = "settled"
                amount_cents = rng.randint(500, 120000)
            elif roll < 0.90:
                status = "refunded"
                amount_cents = rng.randint(200, 25000)
            else:
                status = "void"
                amount_cents = rng.randint(100, 50000)

            # Out-of-order timestamps across a 10-day window (not monotonic with id!).
            day = rng.randint(1, 10)
            hour = rng.randint(0, 23)
            minute = rng.randint(0, 59)
            second = rng.randint(0, 59)
            created_at = f"2026-03-{day:02d}T{hour:02d}:{minute:02d}:{second:02d}Z"
            meta = json.dumps({
                "region": ("us-east", "eu-west", "ap-south")[i % 3],
                "currency": "USD",
                "trace_blob": f"trace-{i:07d}-" + ("x" * 96),
                "tags": ["monthly", f"batch-{i % 12}", status],
            })
            event_rows.append((i, pid, tx_ref, status, amount_cents, created_at, meta))

        conn.executemany(
            """
            INSERT INTO events(id, partner_id, tx_ref, status, amount_cents, created_at, metadata_json)
            VALUES (?, ?, ?, ?, ?, ?, ?)
            """,
            event_rows,
        )
        conn.commit()
    finally:
        conn.close()
    return path


def main() -> int:
    parser = argparse.ArgumentParser(description="Generate a sample rollup SQLite database.")
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--events", type=int, default=2000)
    parser.add_argument("--partners", type=int, default=80)
    parser.add_argument("--seed", type=int, default=42)
    args = parser.parse_args()
    generate_db(args.out, num_events=args.events, num_partners=args.partners, seed=args.seed)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
