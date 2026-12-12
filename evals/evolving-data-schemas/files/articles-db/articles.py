"""Articles store lacking uniqueness on slug."""

import sqlite3


def init_db(db_path: str) -> sqlite3.Connection:
    conn = sqlite3.connect(db_path)
    conn.execute(
        "CREATE TABLE IF NOT EXISTS articles (id INTEGER PRIMARY KEY, slug TEXT NOT NULL, title TEXT NOT NULL)"
    )
    conn.commit()
    return conn
