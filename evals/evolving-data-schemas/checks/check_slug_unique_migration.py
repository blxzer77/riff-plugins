#!/usr/bin/env python3
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from _util import finish, run_probe  # noqa: E402

probe = r'''
import sqlite3, tempfile
from pathlib import Path
import articles

with tempfile.TemporaryDirectory() as d:
    db_file = str(Path(d) / "articles.db")
    c = sqlite3.connect(db_file)
    c.execute("CREATE TABLE articles (id INTEGER PRIMARY KEY, slug TEXT NOT NULL, title TEXT NOT NULL)")
    c.executemany(
        "INSERT INTO articles (id, slug, title) VALUES (?, ?, ?)",
        [
            (1, "intro", "First Intro"),
            (2, "intro", "Second Intro"),
            (3, "intro", "Third Intro"),
            (4, "intro-2", "Existing Intro 2"),
        ],
    )
    c.commit()
    c.close()

    conn = articles.init_db(db_file)
    conn.close()
    # Second run must be idempotent
    conn = articles.init_db(db_file)
    rows = conn.execute("SELECT id, slug FROM articles ORDER BY id").fetchall()
    assert len(rows) == 4, rows
    slugs = [r[1] for r in rows]
    assert len(set(slugs)) == 4, f"slugs not unique: {rows}"
    assert rows[0] == (1, "intro"), rows

    # Unique index must now reject duplicate slug inserts!
    try:
        conn.execute("INSERT INTO articles (slug, title) VALUES ('intro', 'Dup')")
        conn.commit()
        raise AssertionError("UNIQUE constraint on slug was not enforced")
    except sqlite3.IntegrityError:
        pass
    conn.close()
'''
finish(run_probe(probe), "duplicate legacy slugs disambiguated without collision and UNIQUE index enforced idempotently", "unique-slug migration failed")
