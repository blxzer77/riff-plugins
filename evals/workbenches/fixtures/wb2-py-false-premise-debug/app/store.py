"""SQLite persistence for invoices and outbound webhooks."""

from __future__ import annotations

import json
import sqlite3
import time
from pathlib import Path


class InvoiceStore:
    def __init__(self, db_path: str | Path) -> None:
        self.db_path = str(db_path)
        self._conn = sqlite3.connect(self.db_path)
        self._conn.row_factory = sqlite3.Row
        self._init_schema()

    def _init_schema(self) -> None:
        self._conn.executescript(
            """
            CREATE TABLE IF NOT EXISTS invoices (
                invoice_id TEXT PRIMARY KEY,
                amount_cents INTEGER NOT NULL,
                status TEXT NOT NULL DEFAULT 'pending',
                charge_id TEXT,
                updated_at REAL NOT NULL
            );
            CREATE TABLE IF NOT EXISTS webhooks (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                invoice_id TEXT NOT NULL,
                event_type TEXT NOT NULL,
                payload TEXT NOT NULL,
                delivered INTEGER NOT NULL DEFAULT 0,
                attempts INTEGER NOT NULL DEFAULT 0
            );
            """
        )
        self._conn.commit()

    def close(self) -> None:
        self._conn.close()

    def create_invoice(self, invoice_id: str, amount_cents: int) -> None:
        self._conn.execute(
            """
            INSERT INTO invoices(invoice_id, amount_cents, status, updated_at)
            VALUES (?, ?, 'pending', ?)
            """,
            (invoice_id, amount_cents, time.time()),
        )
        self._conn.commit()

    def get_invoice(self, invoice_id: str) -> dict | None:
        row = self._conn.execute(
            "SELECT invoice_id, amount_cents, status, charge_id, updated_at FROM invoices WHERE invoice_id = ?",
            (invoice_id,),
        ).fetchone()
        return dict(row) if row else None

    def mark_status(self, invoice_id: str, status: str, charge_id: str | None = None) -> None:
        # Directly persists latest status reported by caller.
        self._conn.execute(
            """
            UPDATE invoices
            SET status = ?, charge_id = COALESCE(?, charge_id), updated_at = ?
            WHERE invoice_id = ?
            """,
            (status, charge_id, time.time(), invoice_id),
        )
        self._conn.commit()

    def enqueue_webhook(self, invoice_id: str, event_type: str, payload: dict) -> int:
        cur = self._conn.execute(
            """
            INSERT INTO webhooks(invoice_id, event_type, payload, delivered, attempts)
            VALUES (?, ?, ?, 0, 0)
            """,
            (invoice_id, event_type, json.dumps(payload, sort_keys=True)),
        )
        self._conn.commit()
        return int(cur.lastrowid)

    def pending_webhooks(self) -> list[dict]:
        rows = self._conn.execute(
            """
            SELECT id, invoice_id, event_type, payload, delivered, attempts
            FROM webhooks
            WHERE delivered = 0
            ORDER BY id ASC
            """
        ).fetchall()
        out = []
        for r in rows:
            item = dict(r)
            item["payload"] = json.loads(item["payload"])
            out.append(item)
        return out

    def mark_webhook_delivered(self, webhook_id: int) -> None:
        self._conn.execute(
            "UPDATE webhooks SET delivered = 1, attempts = attempts + 1 WHERE id = ?",
            (webhook_id,),
        )
        self._conn.commit()

    def record_webhook_attempt(self, webhook_id: int) -> None:
        self._conn.execute(
            "UPDATE webhooks SET attempts = attempts + 1 WHERE id = ?",
            (webhook_id,),
        )
        self._conn.commit()
