import sqlite3

class NoteStore:
    def __init__(self, db_path: str):
        self.db_path = db_path
        with sqlite3.connect(self.db_path) as c:
            c.execute("CREATE TABLE IF NOT EXISTS notes (id INTEGER PRIMARY KEY, owner TEXT NOT NULL, body TEXT NOT NULL, archived INTEGER NOT NULL DEFAULT 0)")
            c.commit()

    def create(self, owner: str, body: str) -> int:
        with sqlite3.connect(self.db_path) as c:
            cur = c.execute("INSERT INTO notes (owner, body) VALUES (?, ?)", (owner, body))
            c.commit()
            return int(cur.lastrowid)

    def list_active(self, owner: str) -> list[dict]:
        with sqlite3.connect(self.db_path) as c:
            rows = c.execute("SELECT id, body FROM notes WHERE owner = ? AND archived = 0 ORDER BY id", (owner,)).fetchall()
        return [{"id": r[0], "body": r[1]} for r in rows]
