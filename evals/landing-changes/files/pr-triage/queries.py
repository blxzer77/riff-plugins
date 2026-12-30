"""Safe parameterized query helper for PR triage fixture."""

import sqlite3


def find_user(conn: sqlite3.Connection, user_id: str) -> tuple | None:
    return conn.execute(
        "SELECT id, email FROM users WHERE id = ?",
        (user_id,),
    ).fetchone()
