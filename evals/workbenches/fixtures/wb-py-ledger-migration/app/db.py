"""SQLite storage layer for the ledger service."""

from __future__ import annotations

import sqlite3
from pathlib import Path

SCHEMA_PATH = Path(__file__).resolve().parent / "schema.sql"


def connect(db_path: str | Path) -> sqlite3.Connection:
    conn = sqlite3.connect(str(db_path))
    conn.row_factory = sqlite3.Row
    return conn


def init_db(db_path: str | Path) -> None:
    conn = connect(db_path)
    try:
        conn.executescript(SCHEMA_PATH.read_text(encoding="utf-8"))
        conn.commit()
    finally:
        conn.close()


def list_entries(db_path: str | Path) -> list[dict]:
    conn = connect(db_path)
    try:
        rows = conn.execute(
            "SELECT id, owner, title, amount_cents FROM entries ORDER BY id ASC"
        ).fetchall()
        return [dict(r) for r in rows]
    finally:
        conn.close()


def create_entry(db_path: str | Path, owner: str, title: str, amount_cents: int) -> int:
    conn = connect(db_path)
    try:
        cur = conn.execute(
            "INSERT INTO entries (owner, title, amount_cents) VALUES (?, ?, ?)",
            (owner, title, amount_cents),
        )
        conn.commit()
        return int(cur.lastrowid)
    finally:
        conn.close()
