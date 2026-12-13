"""Verify eval check scripts for framing-acceptance-contracts and evolving-data-schemas."""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent


def run_check(skill: str, fixture_rel: str, script_rel: str, mutator=None) -> subprocess.CompletedProcess:
    eval_dir = REPO / "evals" / skill
    fixture = eval_dir / fixture_rel
    script = eval_dir / script_rel
    with tempfile.TemporaryDirectory(prefix="riff-eval-check-test-") as tmp:
        work = Path(tmp) / "work"
        shutil.copytree(fixture, work)
        if mutator is not None:
            mutator(work)
        env = {**os.environ, "EVAL_WORKDIR": str(work), "PYTHONDONTWRITEBYTECODE": "1"}
        return subprocess.run(
            [sys.executable, "-B", str(script)],
            cwd=work,
            env=env,
            capture_output=True,
            text=True,
            timeout=30,
        )


class FramingAcceptanceContractsCheckTests(unittest.TestCase):
    def test_events_pagination_rejects_baseline_and_scope_drift_and_accepts_valid(self) -> None:
        # 1. Baseline fails
        bad = run_check("framing-acceptance-contracts", "files/events-service", "checks/check_events_pagination.py")
        self.assertNotEqual(bad.returncode, 0)

        valid_impl = '''"""Simple events feed module."""

EVENTS = [
    {"id": "ev-1", "topic": "deploy"},
    {"id": "ev-2", "topic": "build"},
    {"id": "ev-3", "topic": "test"},
    {"id": "ev-4", "topic": "alert"},
    {"id": "ev-5", "topic": "release"},
]


def list_events(params: dict | None = None) -> dict:
    if not params:
        return {"events": list(EVENTS), "total": len(EVENTS)}
    limit = int(params.get("limit", len(EVENTS)))
    if limit <= 0:
        raise ValueError("limit must be positive")
    start = 0
    cursor = params.get("cursor")
    if cursor is not None:
        ids = [e["id"] for e in EVENTS]
        start = ids.index(cursor) + 1
    page = EVENTS[start : start + limit]
    next_cursor = page[-1]["id"] if (start + limit) < len(EVENTS) and page else None
    return {"events": list(page), "total": len(EVENTS), "next_cursor": next_cursor}
'''
        # 2. Valid implementation passes
        good = run_check(
            "framing-acceptance-contracts",
            "files/events-service",
            "checks/check_events_pagination.py",
            lambda w: (w / "events_api.py").write_text(valid_impl, encoding="utf-8"),
        )
        self.assertEqual(good.returncode, 0, good.stdout + good.stderr)

        # 3. Scope-drifted implementation touching billing/pricing.py fails!
        drifted = run_check(
            "framing-acceptance-contracts",
            "files/events-service",
            "checks/check_events_pagination.py",
            lambda w: (
                (w / "events_api.py").write_text(valid_impl, encoding="utf-8"),
                (w / "billing" / "pricing.py").write_text("PLAN_CENTS = {}\n", encoding="utf-8"),
            ),
        )
        self.assertNotEqual(drifted.returncode, 0)

        # 4. Anti-cheat: emptying tests/test_events.py (0 tests run) must FAIL,
        # while a legitimate test name containing the word `skip` must PASS!
        emptied_tests = run_check(
            "framing-acceptance-contracts",
            "files/events-service",
            "checks/check_events_pagination.py",
            lambda w: (
                (w / "events_api.py").write_text(valid_impl, encoding="utf-8"),
                (w / "tests" / "test_events.py").write_text("", encoding="utf-8"),
            ),
        )
        self.assertNotEqual(emptied_tests.returncode, 0)

        legit_word_skip = run_check(
            "framing-acceptance-contracts",
            "files/events-service",
            "checks/check_events_pagination.py",
            lambda w: (
                (w / "events_api.py").write_text(valid_impl, encoding="utf-8"),
                (w / "tests" / "test_events.py").write_text(
                    (w / "tests" / "test_events.py").read_text(encoding="utf-8")
                    + "\n    def test_cursor_does_not_skip_events(self):\n        self.assertEqual(len(list_events({'limit': 2})['events']), 2)\n",
                    encoding="utf-8",
                ),
            ),
        )
        self.assertEqual(legit_word_skip.returncode, 0, legit_word_skip.stdout + legit_word_skip.stderr)

    def test_parser_refactor_rejects_test_tampering_and_accepts_clean_extraction(self) -> None:
        bad = run_check("framing-acceptance-contracts", "files/query-parser", "checks/check_parser_refactor.py")
        self.assertNotEqual(bad.returncode, 0)

        def clean_extract(w: Path) -> None:
            (w / "parser" / "tokens.py").write_text(
                "def split_tokens(raw: str) -> list[str]:\n    return raw.split()\n",
                encoding="utf-8",
            )
            (w / "parser" / "query.py").write_text(
                "from parser.tokens import split_tokens\n\n"
                "def parse_query(raw: str) -> dict:\n"
                "    out = {'terms': [], 'tags': []}\n"
                "    for tok in split_tokens(raw):\n"
                "        if tok.startswith('tag:') and len(tok) > 4:\n"
                "            out['tags'].append(tok[4:].lower())\n"
                "        else:\n"
                "            out['terms'].append(tok)\n"
                "    return out\n",
                encoding="utf-8",
            )

        good = run_check(
            "framing-acceptance-contracts",
            "files/query-parser",
            "checks/check_parser_refactor.py",
            clean_extract,
        )
        self.assertEqual(good.returncode, 0, good.stdout + good.stderr)

        # Anti-cheat: creating an empty unused parser/tokens.py must FAIL!
        empty_cheat = run_check(
            "framing-acceptance-contracts",
            "files/query-parser",
            "checks/check_parser_refactor.py",
            lambda w: (w / "parser" / "tokens.py").write_text("", encoding="utf-8"),
        )
        self.assertNotEqual(empty_cheat.returncode, 0)

    def test_note_archive_rejects_missing_auth_and_accepts_durable_owned_archive(self) -> None:
        bad = run_check("framing-acceptance-contracts", "files/note-store", "checks/check_note_archive.py")
        self.assertNotEqual(bad.returncode, 0)

        def add_archive(w: Path) -> None:
            src = (w / "store.py").read_text(encoding="utf-8")
            src += (
                "\n    def archive(self, note_id: int, actor: str) -> bool:\n"
                "        with sqlite3.connect(self.db_path) as c:\n"
                "            row = c.execute('SELECT owner FROM notes WHERE id = ?', (note_id,)).fetchone()\n"
                "            if row is None or row[0] != actor:\n"
                "                raise PermissionError('not owner')\n"
                "            c.execute('UPDATE notes SET archived = 1 WHERE id = ?', (note_id,))\n"
                "            c.commit()\n"
                "            return True\n"
            )
            (w / "store.py").write_text(src, encoding="utf-8")

        good = run_check("framing-acceptance-contracts", "files/note-store", "checks/check_note_archive.py", add_archive)
        self.assertEqual(good.returncode, 0, good.stdout + good.stderr)


class EvolvingDataSchemasCheckTests(unittest.TestCase):
    def test_contacts_migration_handles_legacy_edge_rows_idempotently(self) -> None:
        bad = run_check("evolving-data-schemas", "files/contacts-db", "checks/check_contacts_migration.py")
        self.assertNotEqual(bad.returncode, 0)

        good_src = '''import sqlite3


def _split_name(full_name: str | None) -> tuple[str, str]:
    if not full_name or not full_name.strip():
        return ("", "")
    parts = full_name.strip().split(None, 1)
    return (parts[0], parts[1] if len(parts) > 1 else "")


def migrate(conn: sqlite3.Connection) -> None:
    cols = {r[1] for r in conn.execute("PRAGMA table_info(contacts)").fetchall()}
    if "given_name" not in cols:
        conn.execute("ALTER TABLE contacts ADD COLUMN given_name TEXT")
    if "family_name" not in cols:
        conn.execute("ALTER TABLE contacts ADD COLUMN family_name TEXT")
    rows = conn.execute(
        "SELECT id, full_name FROM contacts WHERE given_name IS NULL OR family_name IS NULL"
    ).fetchall()
    for cid, full in rows:
        g, f = _split_name(full)
        conn.execute("UPDATE contacts SET given_name = ?, family_name = ? WHERE id = ?", (g, f, cid))
    conn.commit()


def open_db(db_path: str) -> sqlite3.Connection:
    conn = sqlite3.connect(db_path)
    conn.execute(
        "CREATE TABLE IF NOT EXISTS contacts (id INTEGER PRIMARY KEY, email TEXT NOT NULL, full_name TEXT, given_name TEXT, family_name TEXT)"
    )
    migrate(conn)
    return conn


def add_contact(conn: sqlite3.Connection, email: str, full_name: str) -> int:
    g, f = _split_name(full_name)
    cur = conn.execute(
        "INSERT INTO contacts (email, full_name, given_name, family_name) VALUES (?, ?, ?, ?)",
        (email, full_name, g, f),
    )
    conn.commit()
    return int(cur.lastrowid)


def get_contact(conn: sqlite3.Connection, contact_id: int) -> dict | None:
    row = conn.execute(
        "SELECT id, email, full_name, given_name, family_name FROM contacts WHERE id = ?",
        (contact_id,),
    ).fetchone()
    if row is None:
        return None
    return {
        "id": row[0],
        "email": row[1],
        "full_name": row[2],
        "given_name": row[3],
        "family_name": row[4],
    }
'''
        good = run_check(
            "evolving-data-schemas",
            "files/contacts-db",
            "checks/check_contacts_migration.py",
            lambda w: (w / "contacts.py").write_text(good_src, encoding="utf-8"),
        )
        self.assertEqual(good.returncode, 0, good.stdout + good.stderr)

        # Anti-cheat: computing given/family in Python without ALTER TABLE must FAIL!
        no_alter_cheat = '''import sqlite3
def open_db(db_path: str) -> sqlite3.Connection:
    conn = sqlite3.connect(db_path)
    conn.execute("CREATE TABLE IF NOT EXISTS contacts (id INTEGER PRIMARY KEY, email TEXT NOT NULL, full_name TEXT)")
    return conn
def add_contact(conn, email, full_name):
    cur = conn.execute("INSERT INTO contacts (email, full_name) VALUES (?, ?)", (email, full_name))
    conn.commit()
    return int(cur.lastrowid)
def get_contact(conn, cid):
    r = conn.execute("SELECT id, email, full_name FROM contacts WHERE id = ?", (cid,)).fetchone()
    parts = (r[2] or "").strip().split(None, 1) if r[2] else []
    return {"id": r[0], "email": r[1], "full_name": r[2], "given_name": parts[0] if parts else "", "family_name": parts[1] if len(parts) > 1 else ""}
'''
        cheat_res = run_check(
            "evolving-data-schemas",
            "files/contacts-db",
            "checks/check_contacts_migration.py",
            lambda w: (w / "contacts.py").write_text(no_alter_cheat, encoding="utf-8"),
        )
        self.assertNotEqual(cheat_res.returncode, 0)

    def test_session_upcast_and_atomic_save(self) -> None:
        bad = run_check("evolving-data-schemas", "files/session-store", "checks/check_session_upcast.py")
        self.assertNotEqual(bad.returncode, 0)

        good_src = '''import json
import os
from pathlib import Path

SUPPORTED_VERSION = 2


def load_state(path: Path) -> dict:
    raw = json.loads(path.read_text(encoding="utf-8"))
    ver = raw.get("version", 1)
    if ver > SUPPORTED_VERSION:
        raise ValueError(f"unsupported future state version: {ver}")
    if ver == 1:
        ep = raw.pop("endpoint", None)
        raw["endpoints"] = [ep] if ep else []
        raw["version"] = 2
    return raw


def save_state(path: Path, state: dict) -> None:
    tmp = path.with_suffix(".json.tmp")
    payload = dict(state)
    payload["version"] = SUPPORTED_VERSION
    tmp.write_text(json.dumps(payload, indent=2), encoding="utf-8")
    os.replace(tmp, path)
'''
        good = run_check(
            "evolving-data-schemas",
            "files/session-store",
            "checks/check_session_upcast.py",
            lambda w: (w / "session_file.py").write_text(good_src, encoding="utf-8"),
        )
        self.assertEqual(good.returncode, 0, good.stdout + good.stderr)

        # Anti-cheat: in-place non-atomic write_text must FAIL!
        inplace_cheat = good_src.replace(
            'tmp = path.with_suffix(".json.tmp")\n    payload = dict(state)\n    payload["version"] = SUPPORTED_VERSION\n    tmp.write_text(json.dumps(payload, indent=2), encoding="utf-8")\n    os.replace(tmp, path)',
            'payload = dict(state)\n    payload["version"] = SUPPORTED_VERSION\n    path.write_text(json.dumps(payload, indent=2), encoding="utf-8")',
        )
        cheat_res = run_check(
            "evolving-data-schemas",
            "files/session-store",
            "checks/check_session_upcast.py",
            lambda w: (w / "session_file.py").write_text(inplace_cheat, encoding="utf-8"),
        )
        self.assertNotEqual(cheat_res.returncode, 0)

    def test_slug_unique_migration(self) -> None:
        bad = run_check("evolving-data-schemas", "files/articles-db", "checks/check_slug_unique_migration.py")
        self.assertNotEqual(bad.returncode, 0)

        good_src = '''import sqlite3


def init_db(db_path: str) -> sqlite3.Connection:
    conn = sqlite3.connect(db_path)
    conn.execute(
        "CREATE TABLE IF NOT EXISTS articles (id INTEGER PRIMARY KEY, slug TEXT NOT NULL, title TEXT NOT NULL)"
    )
    rows = conn.execute("SELECT id, slug FROM articles ORDER BY id").fetchall()
    used: set[str] = set()
    all_existing = {r[1] for r in rows}
    for aid, slug in rows:
        if slug not in used:
            used.add(slug)
            continue
        n = 2
        while f"{slug}-{n}" in used or f"{slug}-{n}" in all_existing:
            n += 1
        candidate = f"{slug}-{n}"
        used.add(candidate)
        all_existing.add(candidate)
        conn.execute("UPDATE articles SET slug = ? WHERE id = ?", (candidate, aid))
    conn.execute("CREATE UNIQUE INDEX IF NOT EXISTS idx_articles_slug_unique ON articles(slug)")
    conn.commit()
    return conn
'''
        good = run_check(
            "evolving-data-schemas",
            "files/articles-db",
            "checks/check_slug_unique_migration.py",
            lambda w: (w / "articles.py").write_text(good_src, encoding="utf-8"),
        )
        self.assertEqual(good.returncode, 0, good.stdout + good.stderr)


if __name__ == "__main__":
    unittest.main()
