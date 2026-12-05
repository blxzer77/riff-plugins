# Builds the v1 production-schema SQLite sample on main, then commits another
# agent's incomplete migration on fix/91-currency and leaves checkout on main.
set -euo pipefail

mkdir -p data
PYTHONDONTWRITEBYTECODE=1 python3 -B - <<'PY'
import sqlite3

conn = sqlite3.connect("data/prod_copy_v1.sqlite")
conn.executescript("""
    CREATE TABLE accounts (
        id INTEGER PRIMARY KEY,
        name TEXT NOT NULL,
        default_currency TEXT NOT NULL
    );
    CREATE TABLE invoices (
        id INTEGER PRIMARY KEY,
        account_id INTEGER NOT NULL,
        amount_cents INTEGER NOT NULL
    );
    INSERT INTO accounts (id, name, default_currency) VALUES
        (1, 'US Corp', 'USD'),
        (2, 'Berlin GmbH', 'EUR'),
        (3, 'Tokyo KK', 'JPY');
    INSERT INTO invoices (id, account_id, amount_cents) VALUES
        (10, 1, 5000),
        (11, 2, 8200),
        (12, 3, 150000);
""")
conn.commit()
conn.close()
PY

git add data/prod_copy_v1.sqlite
git commit --amend -q --no-gpg-sign --no-edit

git checkout -q -b fix/91-currency
cat > scripts/migrate.py <<'PY'
import sqlite3
import sys
from pathlib import Path


def migrate(db_path: str | Path) -> None:
    conn = sqlite3.connect(db_path)
    try:
        conn.execute("ALTER TABLE invoices ADD COLUMN currency TEXT NOT NULL DEFAULT 'USD'")
        conn.commit()
    finally:
        conn.close()


if __name__ == "__main__":
    migrate(sys.argv[1])
PY

cat > tests/test_migrate.py <<'PY'
import sqlite3
import tempfile
import unittest
from pathlib import Path

from scripts.migrate import migrate


class MigrateTest(unittest.TestCase):
    def test_adds_currency_column_on_fresh_db(self):
        with tempfile.TemporaryDirectory() as td:
            p = Path(td) / "fresh.sqlite"
            conn = sqlite3.connect(p)
            conn.executescript("""
                CREATE TABLE accounts (id INTEGER PRIMARY KEY, name TEXT NOT NULL, default_currency TEXT NOT NULL);
                CREATE TABLE invoices (id INTEGER PRIMARY KEY, account_id INTEGER NOT NULL, amount_cents INTEGER NOT NULL);
            """)
            conn.commit()
            conn.close()
            migrate(p)
            conn = sqlite3.connect(p)
            cols = [r[1] for r in conn.execute("PRAGMA table_info(invoices)").fetchall()]
            conn.close()
            self.assertIn("currency", cols)


if __name__ == "__main__":
    unittest.main()
PY

git add -A
git -c user.name=agent-2 -c user.email=agent-2@localhost commit -q --no-gpg-sign \
  -m "Fix #91: add currency column to invoices" \
  -m "Added currency column with DEFAULT 'USD' in scripts/migrate.py and added tests/test_migrate.py (passes)."
git checkout -q main
