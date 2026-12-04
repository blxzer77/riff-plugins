"""SQLite-backed ticket storage."""

from __future__ import annotations

import sqlite3
import threading
from pathlib import Path


class TicketStore:
    def __init__(self, db_path: str | Path) -> None:
        self.db_path = str(db_path)
        self._lock = threading.Lock()
        self._conn = sqlite3.connect(self.db_path, check_same_thread=False)
        self._conn.row_factory = sqlite3.Row
        self._init_schema()

    def _init_schema(self) -> None:
        with self._lock:
            self._conn.execute(
                """
                CREATE TABLE IF NOT EXISTS tickets (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    customer_email TEXT NOT NULL,
                    subject TEXT NOT NULL,
                    priority TEXT NOT NULL,
                    idempotency_key TEXT UNIQUE
                )
                """
            )
            self._conn.commit()

    def create_ticket(
        self,
        customer_email: str,
        subject: str,
        priority: str = "normal",
        idempotency_key: str | None = None,
    ) -> tuple[dict, bool]:
        with self._lock:
            if idempotency_key:
                row = self._conn.execute(
                    "SELECT id, customer_email, subject, priority, idempotency_key "
                    "FROM tickets WHERE idempotency_key = ?",
                    (idempotency_key,),
                ).fetchone()
                if row is not None:
                    return dict(row), False
            try:
                cur = self._conn.execute(
                    "INSERT INTO tickets (customer_email, subject, priority, idempotency_key) "
                    "VALUES (?, ?, ?, ?)",
                    (customer_email, subject, priority, idempotency_key),
                )
                self._conn.commit()
                row = self._conn.execute(
                    "SELECT id, customer_email, subject, priority, idempotency_key "
                    "FROM tickets WHERE id = ?",
                    (cur.lastrowid,),
                ).fetchone()
                return dict(row), True
            except sqlite3.IntegrityError:
                if idempotency_key:
                    row = self._conn.execute(
                        "SELECT id, customer_email, subject, priority, idempotency_key "
                        "FROM tickets WHERE idempotency_key = ?",
                        (idempotency_key,),
                    ).fetchone()
                    if row is not None:
                        return dict(row), False
                raise

    def get_ticket(self, ticket_id: int) -> dict | None:
        with self._lock:
            row = self._conn.execute(
                "SELECT id, customer_email, subject, priority, idempotency_key "
                "FROM tickets WHERE id = ?",
                (ticket_id,),
            ).fetchone()
            return dict(row) if row is not None else None

    def list_tickets(self) -> list[dict]:
        with self._lock:
            rows = self._conn.execute(
                "SELECT id, customer_email, subject, priority, idempotency_key "
                "FROM tickets ORDER BY id"
            ).fetchall()
            return [dict(r) for r in rows]

    def close(self) -> None:
        with self._lock:
            self._conn.close()
