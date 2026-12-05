import sqlite3

_CONN: sqlite3.Connection | None = None


def connect() -> sqlite3.Connection:
    global _CONN
    if _CONN is None:
        _CONN = sqlite3.connect(":memory:")
        _CONN.row_factory = sqlite3.Row
    return _CONN


def reset() -> None:
    global _CONN
    if _CONN is not None:
        _CONN.close()
    _CONN = None
