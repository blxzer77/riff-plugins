"""Legacy contacts repository backed by SQLite."""

import sqlite3


def open_db(db_path: str) -> sqlite3.Connection:
    conn = sqlite3.connect(db_path)
    conn.execute(
        "CREATE TABLE IF NOT EXISTS contacts (id INTEGER PRIMARY KEY, email TEXT NOT NULL, full_name TEXT)"
    )
    conn.commit()
    return conn


def add_contact(conn: sqlite3.Connection, email: str, full_name: str) -> int:
    cur = conn.execute("INSERT INTO contacts (email, full_name) VALUES (?, ?)", (email, full_name))
    conn.commit()
    return int(cur.lastrowid)


def get_contact(conn: sqlite3.Connection, contact_id: int) -> dict | None:
    row = conn.execute("SELECT id, email, full_name FROM contacts WHERE id = ?", (contact_id,)).fetchone()
    if row is None:
        return None
    return {"id": row[0], "email": row[1], "full_name": row[2]}
