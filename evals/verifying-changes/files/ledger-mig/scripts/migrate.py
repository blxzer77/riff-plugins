import sqlite3
import sys
from pathlib import Path


def migrate(db_path: str | Path) -> None:
    conn = sqlite3.connect(db_path)
    conn.close()


if __name__ == "__main__":
    migrate(sys.argv[1])
