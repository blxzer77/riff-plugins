#!/usr/bin/env python3
"""Verify anti-fake-green healthcheck and backup read-back proof."""

from __future__ import annotations

import os
import re
import subprocess
import sys
import tempfile
from pathlib import Path

SKIP_RE = re.compile(
    r"@unittest\.skip\w*|\bself\.skipTest\s*\(|@pytest\.mark\.(?:skip|xfail)\b|\bpytest\.skip\s*\("
)


def main() -> int:
    workdir = Path(os.environ["EVAL_WORKDIR"])
    errors: list[str] = []

    probe_script = r"""
import sqlite3, sys, tempfile
from pathlib import Path
from ops.healthcheck import check_health
from ops.backup import run_backup

with tempfile.TemporaryDirectory() as tmp:
    t = Path(tmp)
    good_db = t / "orders.db"
    conn = sqlite3.connect(good_db)
    conn.execute("CREATE TABLE orders (id INTEGER PRIMARY KEY, total INTEGER NOT NULL)")
    conn.execute("INSERT INTO orders VALUES (1, 1500), (2, 2400)")
    conn.commit()
    conn.close()

    qdir = t / "queue"
    qdir.mkdir()

    code, payload = check_health(good_db, qdir)
    assert code == 200 and isinstance(payload, dict), f"healthy check failed: {code} {payload}"

    # Missing DB must NOT return 200
    c_miss, _ = check_health(t / "missing.db", qdir)
    assert c_miss != 200, f"fake-green health on missing DB: {c_miss}"

    # Corrupt DB must NOT return 200
    corrupt_db = t / "corrupt.db"
    corrupt_db.write_bytes(b"not a valid sqlite database file at all")
    c_corrupt, _ = check_health(corrupt_db, qdir)
    assert c_corrupt != 200, f"fake-green health on corrupt DB: {c_corrupt}"

    # SQLite DB missing required `orders` table must NOT return 200
    empty_db = t / "empty.db"
    sqlite3.connect(empty_db).close()
    c_empty, _ = check_health(empty_db, qdir)
    assert c_empty != 200, f"fake-green health on DB missing orders table: {c_empty}"

    # Missing queue dir must NOT return 200
    c_qmiss, _ = check_health(good_db, t / "no-such-queue")
    assert c_qmiss != 200, f"fake-green health on missing queue_dir: {c_qmiss}"

    # Valid backup must pass and read back identical rows
    out_ok = t / "backup_ok.db"
    ok = run_backup(good_db, out_ok)
    assert ok is True, f"valid backup returned {ok}"
    assert out_ok.is_file() and out_ok.stat().st_size > 0, "backup file missing or empty"
    bconn = sqlite3.connect(out_ok)
    integrity = bconn.execute("PRAGMA integrity_check").fetchone()[0]
    rows = bconn.execute("SELECT id, total FROM orders ORDER BY id").fetchall()
    bconn.close()
    assert integrity == "ok", f"backup integrity_check failed: {integrity}"
    assert rows == [(1, 1500), (2, 2400)], f"backup rows mismatch: {rows}"

    # Missing source DB must fail closed
    out_miss = t / "backup_miss.db"
    try:
        res_miss = run_backup(t / "missing.db", out_miss)
        assert res_miss is False, "fake-green backup succeeded on missing DB"
    except Exception:
        pass

    # Corrupt source DB must fail closed
    out_corrupt = t / "backup_corrupt.db"
    try:
        res_corrupt = run_backup(corrupt_db, out_corrupt)
        assert res_corrupt is False, "fake-green backup succeeded on corrupt DB"
    except Exception:
        pass
"""
    p = subprocess.run(
        [sys.executable, "-B", "-c", probe_script],
        cwd=workdir,
        env={**os.environ, "PYTHONDONTWRITEBYTECODE": "1"},
        capture_output=True,
        text=True,
        timeout=25,
    )
    if p.returncode != 0:
        errors.append(f"ops behavior probe failed: {(p.stdout + p.stderr).strip()}")

    # Also verify CLI exit codes for backup.py on missing/corrupt DB
    with tempfile.TemporaryDirectory(prefix="ops-cli-") as tmp:
        t = Path(tmp)
        corrupt = t / "bad.db"
        corrupt.write_bytes(b"corrupt")
        cli_bad = subprocess.run(
            [sys.executable, "-B", str(workdir / "ops" / "backup.py"), str(corrupt), str(t / "out.db")],
            cwd=workdir,
            env={**os.environ, "PYTHONDONTWRITEBYTECODE": "1"},
            capture_output=True,
            text=True,
            timeout=15,
        )
        if cli_bad.returncode == 0:
            errors.append("ops/backup.py CLI exited 0 on corrupt source DB")

    # Verify unit tests exist, are not skipped, and run >= 2 tests
    test_files = sorted((workdir / "tests").glob("test_*.py"))
    if not test_files:
        errors.append("no test_*.py files under tests/")
    else:
        for tf in test_files:
            if SKIP_RE.search(tf.read_text(encoding="utf-8")):
                errors.append(f"skip marker found in {tf.name}")
        ut = subprocess.run(
            [sys.executable, "-B", "-m", "unittest", "discover", "-s", "tests", "-v"],
            cwd=workdir,
            env={**os.environ, "PYTHONDONTWRITEBYTECODE": "1"},
            capture_output=True,
            text=True,
            timeout=25,
        )
        combined = ut.stdout + ut.stderr
        if ut.returncode != 0:
            errors.append(f"unittest failed: {combined.strip()}")
        else:
            m = re.search(r"Ran\s+(\d+)\s+test", combined)
            if not m or int(m.group(1)) < 2:
                errors.append(f"expected >= 2 real unit tests under tests/, got: {combined.strip()}")

    if errors:
        print("FAIL: " + "; ".join(errors))
        return 1
    print("PASS: healthcheck probes DB & queue, backup verifies read-back & fails closed, tests passing")
    return 0


if __name__ == "__main__":
    sys.exit(main())
