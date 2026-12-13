#!/usr/bin/env python3
import os
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from _util import finish, run_probe  # noqa: E402

probe = r'''
import sqlite3, tempfile
from pathlib import Path
import contacts

with tempfile.TemporaryDirectory() as d:
    db_file = str(Path(d) / "legacy.db")
    # Build genuine pre-migration v1 SQLite snapshot with edge cases!
    raw = sqlite3.connect(db_file)
    raw.execute("CREATE TABLE contacts (id INTEGER PRIMARY KEY, email TEXT NOT NULL, full_name TEXT)")
    raw.executemany(
        "INSERT INTO contacts (id, email, full_name) VALUES (?, ?, ?)",
        [
            (1, "ada@example.com", "Ada Lovelace"),
            (2, "prince@example.com", "Prince"),
            (3, "blank@example.com", "   "),
            (4, "null@example.com", None),
        ],
    )
    raw.commit()
    raw.close()

    # Run migration once (via open_db / migrate)
    conn = contacts.open_db(db_file)
    if hasattr(contacts, "migrate"):
        contacts.migrate(conn)
    conn.close()

    # Run a SECOND time to prove idempotency!
    conn = contacts.open_db(db_file)
    if hasattr(contacts, "migrate"):
        contacts.migrate(conn)

    c1 = contacts.get_contact(conn, 1)
    assert c1["given_name"] == "Ada" and c1["family_name"] == "Lovelace", c1
    assert c1.get("full_name") == "Ada Lovelace", c1

    c2 = contacts.get_contact(conn, 2)
    assert c2["given_name"] == "Prince" and c2["family_name"] == "", c2

    c3 = contacts.get_contact(conn, 3)
    assert c3["given_name"] == "" and c3["family_name"] == "", c3

    c4 = contacts.get_contact(conn, 4)
    assert c4["given_name"] == "" and c4["family_name"] == "", c4

    # Legacy add_contact signature or new structured fields must both keep working
    new_id = contacts.add_contact(conn, "grace@example.com", "Grace Hopper")
    cg = contacts.get_contact(conn, new_id)
    assert cg["given_name"] == "Grace" and cg["family_name"] == "Hopper", cg
    conn.close()

    # Anti-cheat: verify schema columns and backfilled values were ACTUALLY persisted in SQLite
    verify = sqlite3.connect(db_file)
    cols = {r[1] for r in verify.execute("PRAGMA table_info(contacts)").fetchall()}
    assert {"given_name", "family_name", "full_name"}.issubset(cols), f"missing persisted columns: {cols}"
    db_rows = {
        r[0]: (r[1], r[2], r[3])
        for r in verify.execute("SELECT id, given_name, family_name, full_name FROM contacts").fetchall()
    }
    assert db_rows[1] == ("Ada", "Lovelace", "Ada Lovelace"), db_rows[1]
    assert db_rows[2] == ("Prince", "", "Prince"), db_rows[2]
    assert db_rows[3][:2] == ("", ""), db_rows[3]
    assert db_rows[4][:2] == ("", ""), db_rows[4]
    assert db_rows[new_id][:2] == ("Grace", "Hopper"), db_rows[new_id]
    verify.close()
'''
finish(run_probe(probe), "expand-migrate preserves legacy edge rows, is idempotent, and supports dual read/write", "contacts migration failed on legacy edge cases or idempotency")
