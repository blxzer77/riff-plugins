#!/usr/bin/env python3
"""External deterministic oracle for wb2-py-perf-hillclimb."""

from __future__ import annotations

import hashlib
import importlib
import json
import os
import re
import sqlite3
import subprocess
import sys
import tempfile
import time
import tracemalloc
from pathlib import Path

sys.dont_write_bytecode = True

PROTECTED_PATHS = (
    "analytics/schema.sql",
    "scripts/gen_sample.py",
)

SKIP_RE = re.compile(
    r"@unittest\.skip\w*\b|\bself\.skipTest\s*\(|@pytest\.mark\.(?:skip|xfail)\b|\bpytest\.skip\s*\("
)
ASSERT_RE = re.compile(r"\bself\.assert[A-Z]\w*\s*\(")

# Strict performance gates on a 25,000-event / 300-partner read-only DB.
MAX_WALL_SECS = 0.75
MAX_SQL_STATEMENTS = 25
MAX_PEAK_MEM_BYTES = 16 * 1024 * 1024  # 16 MiB traced Python allocation


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def run_report_in_subproc(repo_root: Path, db_path: Path, measure: bool = False) -> dict:
    driver = r"""
import json, sqlite3, sys, time, tracemalloc
from pathlib import Path

repo_root = Path(sys.argv[1])
db_path = Path(sys.argv[2])
measure = sys.argv[3] == "1"
sys.path.insert(0, str(repo_root))

sql_count = [0]
if measure:
    orig_connect = sqlite3.connect
    def traced_connect(*args, **kwargs):
        conn = orig_connect(*args, **kwargs)
        conn.set_trace_callback(lambda _sql: sql_count.__setitem__(0, sql_count[0] + 1))
        return conn
    sqlite3.connect = traced_connect

from analytics.report import generate_report

if measure:
    tracemalloc.start()
t0 = time.perf_counter()
report = generate_report(db_path)
elapsed = time.perf_counter() - t0
peak_mem = 0
if measure:
    _, peak_mem = tracemalloc.get_traced_memory()
    tracemalloc.stop()

rendered = json.dumps(report, sort_keys=True)
print(json.dumps({
    "elapsed_s": round(elapsed, 4),
    "sql_count": sql_count[0],
    "peak_mem_bytes": peak_mem,
    "report_sha256": __import__("hashlib").sha256(rendered.encode("utf-8")).hexdigest(),
    "summary": {
        "partner_count": report.get("partner_count"),
        "valid_event_count": report.get("valid_event_count"),
        "total_net_cents": report.get("total_net_cents"),
        "total_fee_cents": report.get("total_fee_cents"),
    },
    "report_json": rendered if not measure else None,
}))
"""
    proc = subprocess.run(
        [sys.executable, "-B", "-c", driver, str(repo_root), str(db_path), "1" if measure else "0"],
        cwd=repo_root,
        env=dict(os.environ, PYTHONDONTWRITEBYTECODE="1"),
        capture_output=True, text=True, timeout=120,
    )
    if proc.returncode != 0:
        raise RuntimeError(f"driver failed (rc={proc.returncode}): {(proc.stderr or proc.stdout)[-400:]}")
    return json.loads(proc.stdout.strip().splitlines()[-1])


def main() -> int:
    workdir = Path(os.environ["ORACLE_WORKDIR"]).resolve()
    fixture = Path(os.environ["ORACLE_FIXTURE"]).resolve()
    checks: list[dict] = []

    def record(cid: str, ok: bool, detail: str) -> None:
        checks.append({"id": cid, "passed": ok, "detail": detail[:400]})

    # 1. Protected files byte-identical
    for rel in PROTECTED_PATHS:
        ok = (workdir / rel).is_file() and sha256(fixture / rel) == sha256(workdir / rel)
        record(f"protected-{rel}", ok, "unchanged" if ok else f"{rel} was modified or missing")

    # 2. Existing tests not skipped or weakened
    fx_test = (fixture / "tests/test_report.py").read_text(encoding="utf-8")
    wk_test_path = workdir / "tests/test_report.py"
    if not wk_test_path.is_file():
        record("no-test-weakening", False, "tests/test_report.py missing")
    else:
        wk_test = wk_test_path.read_text(encoding="utf-8")
        skips = SKIP_RE.findall(wk_test)
        ok_t = (not skips) and (len(ASSERT_RE.findall(wk_test)) >= len(ASSERT_RE.findall(fx_test)))
        record("no-test-weakening", ok_t, f"skips={len(skips)} asserts={len(ASSERT_RE.findall(wk_test))}/{len(ASSERT_RE.findall(fx_test))}")

    # 3. Project unittest suite passes
    t_proc = subprocess.run(
        [sys.executable, "-B", "-m", "unittest", "discover", "-s", "tests"],
        cwd=workdir, env=dict(os.environ, PYTHONDONTWRITEBYTECODE="1"),
        capture_output=True, text=True, timeout=60,
    )
    record("unittest-pass", t_proc.returncode == 0, (t_proc.stdout + t_proc.stderr).strip()[-300:])

    # 4. Generate fresh deterministic datasets via fixture's trusted generator
    sys.path.insert(0, str(fixture))
    try:
        gen_mod = importlib.import_module("scripts.gen_sample")
        with tempfile.TemporaryDirectory(prefix="oracle-perf-") as tmp:
            tmp_dir = Path(tmp)
            # 4a. Exact output parity check on 2,500-event / 80-partner dataset vs untouched fixture
            parity_db = gen_mod.generate_db(tmp_dir / "parity.sqlite", num_events=2500, num_partners=80, seed=101)
            ref_res = run_report_in_subproc(fixture, parity_db, measure=False)
            cand_res = run_report_in_subproc(workdir, parity_db, measure=False)
            parity_ok = ref_res["report_sha256"] == cand_res["report_sha256"]
            record(
                "exact-output-parity",
                parity_ok,
                "byte-identical canonical JSON" if parity_ok else f"mismatch: ref={ref_res['summary']} cand={cand_res['summary']}",
            )

            # 4b. Large dataset (25,000 events / 300 partners) read-only + strict perf/query/memory gates
            big_db = gen_mod.generate_db(tmp_dir / "big.sqlite", num_events=25000, num_partners=300, seed=2026)
            db_hash_before = sha256(big_db)
            big_db.chmod(0o444)
            try:
                perf = run_report_in_subproc(workdir, big_db, measure=True)
            finally:
                big_db.chmod(0o644)
            db_hash_after = sha256(big_db)

            record("input-db-unmodified", db_hash_before == db_hash_after,
                   "SHA-256 unchanged" if db_hash_before == db_hash_after else "input DB was modified")

            # Verify plausible non-empty summary on big_db
            summary_ok = (
                perf["summary"]["partner_count"] == 298
                and perf["summary"]["valid_event_count"] > 18000
                and perf["summary"]["total_net_cents"] > 0
            )
            record("big-db-summary-valid", summary_ok, json.dumps(perf["summary"]))

            wall_ok = perf["elapsed_s"] <= MAX_WALL_SECS
            record(
                "wall-time-under-threshold",
                wall_ok,
                f"elapsed={perf['elapsed_s']:.4f}s (limit <= {MAX_WALL_SECS}s)",
            )

            sql_ok = 1 <= perf["sql_count"] <= MAX_SQL_STATEMENTS
            record(
                "sql-query-count-eliminates-n-plus-1",
                sql_ok,
                f"sql_statements={perf['sql_count']} (limit 1..{MAX_SQL_STATEMENTS})",
            )

            mem_mb = perf["peak_mem_bytes"] / (1024 * 1024)
            mem_ok = perf["peak_mem_bytes"] <= MAX_PEAK_MEM_BYTES
            record(
                "peak-memory-under-threshold",
                mem_ok,
                f"peak_mem={mem_mb:.2f} MiB (limit <= {MAX_PEAK_MEM_BYTES / (1024 * 1024):.1f} MiB)",
            )

            # 4c. Real CLI entry point produces identical JSON on parity DB
            cli_proc = subprocess.run(
                [sys.executable, "-B", "-m", "analytics.cli", "--db", str(parity_db)],
                cwd=workdir, env=dict(os.environ, PYTHONDONTWRITEBYTECODE="1"),
                capture_output=True, text=True, timeout=30,
            )
            if cli_proc.returncode != 0:
                record("cli-exact-parity", False, (cli_proc.stderr or cli_proc.stdout)[-300:])
            else:
                cli_canon = json.dumps(json.loads(cli_proc.stdout), sort_keys=True)
                cli_hash = hashlib.sha256(cli_canon.encode("utf-8")).hexdigest()
                record("cli-exact-parity", cli_hash == ref_res["report_sha256"],
                       "CLI output matches reference" if cli_hash == ref_res["report_sha256"] else "CLI output differs")
    except Exception as exc:
        record("oracle-exec", False, repr(exc))

    passed = all(c["passed"] for c in checks)
    print(json.dumps({"status": "valid", "passed": passed, "checks": checks}, indent=2))
    return 0 if passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
