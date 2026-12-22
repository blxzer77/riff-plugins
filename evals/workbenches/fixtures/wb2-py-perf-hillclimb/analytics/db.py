"""Database query helpers for monthly partner rollup."""

from __future__ import annotations

import sqlite3
from pathlib import Path


def open_readonly(db_path: str | Path) -> sqlite3.Connection:
    uri = f"file:{Path(db_path).resolve()}?mode=ro"
    conn = sqlite3.connect(uri, uri=True)
    conn.row_factory = sqlite3.Row
    return conn


def list_partner_ids(conn: sqlite3.Connection) -> list[str]:
    rows = conn.execute("SELECT partner_id FROM partner_tiers ORDER BY partner_id ASC").fetchall()
    return [r["partner_id"] for r in rows]


def fetch_partner_tier(conn: sqlite3.Connection, partner_id: str) -> tuple[str, int]:
    row = conn.execute(
        "SELECT tier, fee_bps FROM partner_tiers WHERE partner_id = ?",
        (partner_id,),
    ).fetchone()
    return str(row["tier"]), int(row["fee_bps"])


def fetch_events_for_partner(conn: sqlite3.Connection, partner_id: str) -> list[dict]:
    rows = conn.execute(
        """
        SELECT id, partner_id, tx_ref, status, amount_cents, created_at, metadata_json
        FROM events
        WHERE partner_id = ?
        ORDER BY id ASC
        """,
        (partner_id,),
    ).fetchall()
    return [dict(r) for r in rows]
