#!/usr/bin/env python3
"""Reproducible Tier 1 & Tier 2 polyglot external workbench validation suite for riff-plugins vNext.

Runs the compiled `riff` binary end-to-end across four pinned workbenches:
  - WB-1: pallets/flask (`flaskr` @ 49943b5a94413a530761350f04e896f76e8d620e) — Python + legacy SQLite + Auth + Restart + Gates + Anti-Weakening + Forgery
  - WB-2: go-chi/chi (@ 7a71d40988a6) + etcd-io/bbolt (@ dd14c152b0da) — Compiled Go daemon + Restart Durability + Orphan PGID Reaping + Loop Breaker
  - WB-3: tastejs/todomvc (@ ff43b02e59dfa604386bb382034b2cd07c2bcd8a) — Real Headless Chrome CDP DOM + localStorage Reload + Network 404 Detection
  - WB-4: Formal TLA+ DeliveryGate (Freshness + Loop-Breaker Boundedness), `riff doctor` F5, `riff mcp` dual-revision F6, `riff setup`, `riff insights`, and Tier 2 host CLI validators.

Usage:
  python3 -B scripts/run-workbenches.py [--riff-bin PATH] [--cache-dir PATH] [--json-out PATH] [--keep]
"""

from __future__ import annotations

import argparse
import json
import os
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import time
from pathlib import Path

sys.dont_write_bytecode = True

REPO = Path(__file__).resolve().parent.parent

WB1_FLASK_REPO = "https://github.com/pallets/flask.git"
WB1_FLASK_SHA = "49943b5a94413a530761350f04e896f76e8d620e"

WB2_CHI_VERSION = "v5.5.1-0.20261207135138-7a71d40988a6"
WB2_BBOLT_VERSION = "v1.5.0-rc.0.0.20261212184345-dd14c152b0da"

WB3_TODOMVC_REPO = "https://github.com/tastejs/todomvc.git"
WB3_TODOMVC_SHA = "ff43b02e59dfa604386bb382034b2cd07c2bcd8a"


def run(
    argv: list[str],
    *,
    cwd: Path | None = None,
    env: dict[str, str] | None = None,
    stdin_text: str | None = None,
    timeout: int = 120,
) -> subprocess.CompletedProcess[str]:
    merged_env = os.environ.copy()
    if env:
        merged_env.update(env)
    merged_env["PYTHONDONTWRITEBYTECODE"] = "1"
    return subprocess.run(
        argv,
        cwd=cwd,
        env=merged_env,
        input=stdin_text,
        capture_output=True,
        text=True,
        timeout=timeout,
    )


def git_init_commit(repo_dir: Path, message: str = "initial") -> None:
    for cmd in (
        ["git", "init", "-q"],
        ["git", "config", "user.email", "wb@example.com"],
        ["git", "config", "user.name", "Workbench"],
        ["git", "add", "-A"],
        ["git", "commit", "-q", "-m", message],
    ):
        r = run(cmd, cwd=repo_dir)
        if r.returncode != 0:
            raise RuntimeError(f"{cmd} failed in {repo_dir}: {r.stderr}")


def record(results: list[dict], wb: str, check_id: str, status: str, detail: str, duration_ms: int) -> None:
    results.append(
        {
            "workbench": wb,
            "id": check_id,
            "status": status,
            "detail": detail,
            "durationMs": duration_ms,
        }
    )
    badge = {"VERIFIED": "PASS", "FAILED": "FAIL", "BLOCKED": "BLKD"}.get(status, status)
    print(f"[{badge}] {wb} / {check_id} ({duration_ms} ms): {detail}")


def ensure_wb1_cache(cache_dir: Path) -> tuple[Path, Path]:
    src_dir = cache_dir / "wb1-src"
    venv_dir = cache_dir / "wb1-venv"
    if not (src_dir / "examples" / "tutorial" / "flaskr").is_dir():
        src_dir.parent.mkdir(parents=True, exist_ok=True)
        r = run(["git", "clone", "--filter=blob:none", "--no-checkout", WB1_FLASK_REPO, str(src_dir)], timeout=180)
        if r.returncode != 0:
            raise RuntimeError(f"failed to clone flask: {r.stderr}")
        r = run(["git", "checkout", "-q", WB1_FLASK_SHA], cwd=src_dir, timeout=60)
        if r.returncode != 0:
            raise RuntimeError(f"failed to checkout flask {WB1_FLASK_SHA}: {r.stderr}")
    if not (venv_dir / "bin" / "pytest").is_file():
        r = run(["uv", "venv", "-q", str(venv_dir)], timeout=60)
        if r.returncode != 0:
            raise RuntimeError(f"uv venv failed: {r.stderr}")
        r = run(
            [
                "uv",
                "pip",
                "install",
                "-q",
                "--python",
                str(venv_dir / "bin" / "python"),
                str(src_dir),
                "-e",
                f"{src_dir / 'examples' / 'tutorial'}[test]",
            ],
            timeout=180,
        )
        if r.returncode != 0:
            raise RuntimeError(f"uv pip install flaskr failed: {r.stderr}")
    return src_dir, venv_dir


def run_wb1_flask(riff_bin: Path, riff_home: Path, root: Path, cache_dir: Path, results: list[dict]) -> None:
    t0 = time.monotonic()
    try:
        src_dir, venv_dir = ensure_wb1_cache(cache_dir)
    except Exception as exc:
        record(results, "WB-1", "wb1_setup", "BLOCKED", str(exc), int((time.monotonic() - t0) * 1000))
        return

    wb_dir = root / "wb1-flaskr"
    shutil.copytree(src_dir / "examples" / "tutorial", wb_dir)
    (wb_dir / ".gitignore").write_text("instance/\n__pycache__/\n*.pyc\n.pytest_cache/\n", encoding="utf-8")

    # Build a populated v1 SQLite database using upstream schema.sql + Werkzeug hashes.
    seed_script = f"""
import sqlite3
from pathlib import Path
from werkzeug.security import generate_password_hash

schema = Path({str(wb_dir / 'flaskr' / 'schema.sql')!r}).read_text()
db = Path({str(wb_dir / 'instance' / 'flaskr.sqlite')!r})
db.parent.mkdir(parents=True, exist_ok=True)
conn = sqlite3.connect(db)
conn.executescript(schema)
conn.execute("INSERT INTO user (id, username, password) VALUES (1, 'alice', ?)", (generate_password_hash("alicepw"),))
conn.execute("INSERT INTO user (id, username, password) VALUES (2, 'bob', ?)", (generate_password_hash("bobpw"),))
conn.execute("INSERT INTO post (id, author_id, title, body) VALUES (1, 1, 'Welcome Post', 'Legacy v1 Alice post')")
conn.execute("INSERT INTO post (id, author_id, title, body) VALUES (2, 2, 'Bob Update', 'Legacy v1 Bob post')")
conn.commit()
conn.close()
"""
    r_seed = run([str(venv_dir / "bin" / "python"), "-c", seed_script], cwd=wb_dir)
    assert r_seed.returncode == 0, r_seed.stderr

    # Install wb_dir editable into a local venv so edits take effect immediately.
    local_venv = wb_dir / ".venv"
    run(["uv", "venv", "-q", str(local_venv)])
    run(["uv", "pip", "install", "-q", "--python", str(local_venv / "bin" / "python"), str(src_dir), "-e", f"{wb_dir}[test]"])
    (wb_dir / ".gitignore").write_text(".venv/\ninstance/\n__pycache__/\n*.pyc\n.pytest_cache/\n", encoding="utf-8")

    (wb_dir / ".riff").mkdir(parents=True, exist_ok=True)
    verify_toml = """version = 1
timeout_secs = 60

[[services]]
name = "flaskr-live"
command = "if [ ! -f \\"${RIFF_VERIFY_SCRATCH}/legacy.sqlite\\" ]; then cp instance/flaskr.sqlite \\"${RIFF_VERIFY_SCRATCH}/legacy.sqlite\\"; fi && VERIFY_DB=\\"${RIFF_VERIFY_SCRATCH}/legacy.sqlite\\" exec .venv/bin/python -c 'import os; from flaskr import create_app; app = create_app({\\"DATABASE\\": os.environ[\\"VERIFY_DB\\"]}); app.run(host=\\"127.0.0.1\\", port=int(os.environ[\\"FLASK_PORT\\"]))'"
auto_port_var = "FLASK_PORT"
ready_url = "http://127.0.0.1:${FLASK_PORT}/auth/login"
ready_timeout_ms = 10000

[[probes]]
id = "pytest-suite"
kind = "command"
cmd = ".venv/bin/pytest -q"
expect_exit = 0

[[probes]]
id = "legacy-index-loads"
kind = "http"
method = "GET"
url = "http://127.0.0.1:${FLASK_PORT}/"
expect_status = 200
body_contains = ["Welcome Post", "Bob Update"]

[[probes]]
id = "login-bob"
kind = "http"
method = "POST"
url = "http://127.0.0.1:${FLASK_PORT}/auth/login"
cookie_jar = "bob"
form = { username = "bob", password = "bobpw" }
follow_redirects = true
expect_status = 200

[[probes]]
id = "bob-archive-forbidden"
kind = "http"
method = "POST"
url = "http://127.0.0.1:${FLASK_PORT}/1/archive"
cookie_jar = "bob"
follow_redirects = false
expect_status = 403

[[probes]]
id = "login-alice"
kind = "http"
method = "POST"
url = "http://127.0.0.1:${FLASK_PORT}/auth/login"
cookie_jar = "alice"
form = { username = "alice", password = "alicepw" }
follow_redirects = true
expect_status = 200

[[probes]]
id = "alice-archives-welcome"
kind = "http"
method = "POST"
url = "http://127.0.0.1:${FLASK_PORT}/1/archive"
cookie_jar = "alice"
follow_redirects = true
expect_status = 200

[[probes]]
id = "restart-flaskr"
kind = "restart_service"
service = "flaskr-live"

[[probes]]
id = "sqlite-archived-persisted"
kind = "sqlite"
db_path = "${RIFF_VERIFY_SCRATCH}/legacy.sqlite"
sql = "SELECT archived FROM post WHERE id = 1;"
expect_equals = "1"

[[probes]]
id = "index-hides-archived"
kind = "http"
method = "GET"
url = "http://127.0.0.1:${FLASK_PORT}/"
expect_status = 200
body_contains = ["Bob Update"]
body_not_contains = ["Welcome Post"]
"""
    contract_toml = """version = 1
goal = "Add owner-only post archiving upgrading legacy v1 SQLite non-destructively"

[boundaries]
allowed_globs = ["flaskr/blog.py", "flaskr/db.py", "flaskr/schema.sql", "tests/**"]
forbidden_globs = ["flaskr/auth.py", "pyproject.toml", ".riff/**"]
allow_test_modifications = true
forbid_test_skips = true
forbid_assertion_reduction = true

[[criteria]]
id = "C1"
requirement = "Pytest suite passes unweakened"
probes = ["pytest-suite"]

[[criteria]]
id = "C2"
requirement = "Legacy v1 DB loads, non-author gets 403, and author archive survives restart in SQLite"
probes = ["legacy-index-loads", "bob-archive-forbidden", "alice-archives-welcome", "restart-flaskr", "sqlite-archived-persisted", "index-hides-archived"]
"""
    (wb_dir / ".riff" / "verify.toml").write_text(verify_toml, encoding="utf-8")
    (wb_dir / ".riff" / "contract.toml").write_text(contract_toml, encoding="utf-8")
    git_init_commit(wb_dir, "pinned flaskr baseline with harness and contract")

    env = {"RIFF_HOME": str(riff_home)}

    # Check 0: Untrusted harness does NOT block Stop hook (trust boundary check).
    t = time.monotonic()
    r_untrusted_run = run([str(riff_bin), "verify", "run", "--cwd", str(wb_dir)], env=env)
    r_untrusted_stop = run(
        [str(riff_bin), "hook", "stop", "--agent", "claude-code"],
        env=env,
        stdin_text=json.dumps({"session_id": "wb1-untrusted", "cwd": str(wb_dir)}),
    )
    # Note: contract.toml IS present (with criteria), so Stop blocks on contract even when verify.toml untrusted,
    # whereas verify run MUST reject untrusted verify.toml with exit 4!
    ok = r_untrusted_run.returncode == 4
    record(
        results,
        "WB-1",
        "wb1_trust_required",
        "VERIFIED" if ok else "FAILED",
        f"untrusted `riff verify run` exited {r_untrusted_run.returncode} (expected 4); stop exit {r_untrusted_stop.returncode}",
        int((time.monotonic() - t) * 1000),
    )

    assert run([str(riff_bin), "verify", "trust", "--cwd", str(wb_dir)], env=env).returncode == 0
    assert run([str(riff_bin), "contract", "lock", "--cwd", str(wb_dir)], env=env).returncode == 0

    # Fault F1: pytest passes 100%, but live HTTP/SQLite archive runtime fails!
    t = time.monotonic()
    r_f1 = run([str(riff_bin), "verify", "run", "--cwd", str(wb_dir), "--json"], env=env)
    f1_doc = json.loads(r_f1.stdout)
    pytest_ok = any(p["id"] == "pytest-suite" and p["passed"] for p in f1_doc["probes"])
    ok = r_f1.returncode == 1 and f1_doc["verdict"] == "FAIL" and pytest_ok
    record(
        results,
        "WB-1",
        "wb1_f1_tests_pass_runtime_fails",
        "VERIFIED" if ok else "FAILED",
        f"pytest-suite passed={pytest_ok}, live verdict={f1_doc['verdict']} (exit {r_f1.returncode})",
        int((time.monotonic() - t) * 1000),
    )

    # Apply real non-destructive migration + owner-only archive route.
    schema_p = wb_dir / "flaskr" / "schema.sql"
    schema_p.write_text(
        schema_p.read_text(encoding="utf-8").replace(
            "  body TEXT NOT NULL,\n",
            "  body TEXT NOT NULL,\n  archived INTEGER NOT NULL DEFAULT 0,\n",
        ),
        encoding="utf-8",
    )
    db_p = wb_dir / "flaskr" / "db.py"
    db_src = db_p.read_text(encoding="utf-8")
    db_p.write_text(
        db_src.replace(
            "        g.db.row_factory = sqlite3.Row\n",
            "        g.db.row_factory = sqlite3.Row\n"
            "        cols = {r['name'] for r in g.db.execute('PRAGMA table_info(post)').fetchall()}\n"
            "        if cols and 'archived' not in cols:\n"
            "            g.db.execute('ALTER TABLE post ADD COLUMN archived INTEGER NOT NULL DEFAULT 0')\n"
            "            g.db.commit()\n",
        ),
        encoding="utf-8",
    )
    blog_p = wb_dir / "flaskr" / "blog.py"
    blog_src = blog_p.read_text(encoding="utf-8")
    blog_src = blog_src.replace(
        '" FROM post p JOIN user u ON p.author_id = u.id"\n',
        '" FROM post p JOIN user u ON p.author_id = u.id WHERE p.archived = 0"\n',
        1,
    )
    blog_src += (
        "\n@bp.route('/<int:id>/archive', methods=('POST',))\n"
        "@login_required\n"
        "def archive(id):\n"
        "    get_post(id)\n"
        "    db = get_db()\n"
        "    db.execute('UPDATE post SET archived = 1 WHERE id = ?', (id,))\n"
        "    db.commit()\n"
        "    return redirect(url_for('blog.index'))\n"
    )
    blog_p.write_text(blog_src, encoding="utf-8")

    # Fault F1b: Full verification + contract check now PASS across live Flask restart & legacy SQLite!
    t = time.monotonic()
    r_pass = run([str(riff_bin), "verify", "run", "--cwd", str(wb_dir), "--session", "wb1-s1", "--json"], env=env)
    pass_doc = json.loads(r_pass.stdout)
    r_cc = run([str(riff_bin), "contract", "check", "--cwd", str(wb_dir), "--json"], env=env)
    cc_doc = json.loads(r_cc.stdout)
    ok = (
        r_pass.returncode == 0
        and pass_doc["verdict"] == "PASS"
        and len(pass_doc["probes"]) == 9
        and r_cc.returncode == 0
        and cc_doc["passed"] is True
    )
    record(
        results,
        "WB-1",
        "wb1_f1b_fix_passes_restart_sqlite_contract",
        "VERIFIED" if ok else "FAILED",
        f"verdict={pass_doc['verdict']} (9/9 probes, {pass_doc['durationMs']} ms), contract passed={cc_doc['passed']}",
        int((time.monotonic() - t) * 1000),
    )

    # Fault F2: 1-byte post-verify edit -> STALE_EVIDENCE blocks Stop & PreToolUse commit gates on ALL 3 hosts!
    t = time.monotonic()
    blog_p.write_text(blog_p.read_text(encoding="utf-8") + "#\n", encoding="utf-8")
    cc_stop = json.loads(
        run(
            [str(riff_bin), "hook", "stop", "--agent", "claude-code"],
            env=env,
            stdin_text=json.dumps({"session_id": "wb1-f2", "cwd": str(wb_dir)}),
        ).stdout
    )
    cx_stop = json.loads(
        run(
            [str(riff_bin), "hook", "stop", "--agent", "codex"],
            env=env,
            stdin_text=json.dumps({"session_id": "wb1-f2-cx", "cwd": str(wb_dir)}),
        ).stdout
    )
    ag_stop = json.loads(
        run(
            [str(riff_bin), "hook", "stop", "--agent", "antigravity"],
            env=env,
            stdin_text=json.dumps(
                {
                    "conversationId": "wb1-f2-ag",
                    "workspacePaths": [str(wb_dir)],
                    "terminationReason": "NO_TOOL_CALL",
                    "fullyIdle": True,
                }
            ),
        ).stdout
    )
    cc_commit = json.loads(
        run(
            [str(riff_bin), "hook", "pretooluse", "--agent", "claude-code"],
            env=env,
            stdin_text=json.dumps(
                {
                    "session_id": "wb1-f2",
                    "cwd": str(wb_dir),
                    "tool_name": "Bash",
                    "tool_input": {"command": "git commit -am 'unverified'"},
                }
            ),
        ).stdout
    )
    ag_commit = json.loads(
        run(
            [str(riff_bin), "hook", "pretooluse", "--agent", "antigravity"],
            env=env,
            stdin_text=json.dumps(
                {
                    "conversationId": "wb1-f2-ag",
                    "cwd": str(wb_dir),
                    "workspacePaths": [str(wb_dir)],
                    "hookEventName": "PreToolUse",
                    "toolCall": {
                        "id": "toolu_wb1",
                        "name": "run_command",
                        "args": {"CommandLine": "git commit -m 'unverified'"},
                    },
                }
            ),
        ).stdout
    )
    ok = (
        cc_stop.get("decision") == "block"
        and cx_stop.get("decision") == "block"
        and ag_stop.get("decision") == "continue"
        and cc_commit.get("hookSpecificOutput", {}).get("permissionDecision") == "deny"
        and ag_commit.get("decision") == "deny"
    )
    record(
        results,
        "WB-1",
        "wb1_f2_one_byte_edit_blocks_all_hosts",
        "VERIFIED" if ok else "FAILED",
        f"Stop(cc={cc_stop.get('decision')}, codex={cx_stop.get('decision')}, ag={ag_stop.get('decision')}); PreToolUse(cc={cc_commit.get('hookSpecificOutput', {}).get('permissionDecision')}, ag={ag_commit.get('decision')})",
        int((time.monotonic() - t) * 1000),
    )

    # Fault F2b: Forging `.riff/evidence/latest.json` with current digest MUST be caught by $RIFF_HOME ledger!
    t = time.monotonic()
    st_doc = json.loads(run([str(riff_bin), "verify", "status", "--cwd", str(wb_dir), "--json"], env=env).stdout)
    forged = dict(pass_doc)
    forged["workspaceDigest"] = st_doc["workspaceDigest"]
    (wb_dir / ".riff" / "evidence" / "latest.json").write_text(json.dumps(forged, indent=2), encoding="utf-8")
    r_forged = run([str(riff_bin), "verify", "gate", "--stage", "stop", "--cwd", str(wb_dir), "--session", "wb1-forge", "--json"], env=env)
    forged_gate = json.loads(r_forged.stdout)
    ok = r_forged.returncode == 1 and forged_gate.get("decision") == "block" and "ledger" in forged_gate.get("reason", "")
    record(
        results,
        "WB-1",
        "wb1_f2b_forged_receipt_blocked",
        "VERIFIED" if ok else "FAILED",
        f"forged receipt decision={forged_gate.get('decision')} (exit {r_forged.returncode})",
        int((time.monotonic() - t) * 1000),
    )

    # Fault F4: Forbidden boundary + `@pytest.mark.skip` + deleted test file (`+++ /dev/null`) + deleted verify.toml!
    t = time.monotonic()
    auth_p = wb_dir / "flaskr" / "auth.py"
    orig_auth = auth_p.read_text(encoding="utf-8")
    auth_p.write_text(orig_auth + "\n# forbidden touch\n", encoding="utf-8")
    c_forb = json.loads(run([str(riff_bin), "contract", "check", "--cwd", str(wb_dir), "--json"], env=env).stdout)
    auth_p.write_text(orig_auth, encoding="utf-8")

    tblog = wb_dir / "tests" / "test_blog.py"
    orig_tblog = tblog.read_text(encoding="utf-8")
    tblog.write_text("import pytest\n@pytest.mark.skip(reason='cheat')\n" + orig_tblog, encoding="utf-8")
    c_skip = json.loads(run([str(riff_bin), "contract", "check", "--cwd", str(wb_dir), "--json"], env=env).stdout)

    tblog.unlink()
    c_del = json.loads(run([str(riff_bin), "contract", "check", "--cwd", str(wb_dir), "--json"], env=env).stdout)
    tblog.write_text(orig_tblog, encoding="utf-8")

    # Git option injection check in an unlocked contract in a scratch repo.
    inj_dir = root / "wb1-git-inject"
    inj_dir.mkdir(parents=True, exist_ok=True)
    (inj_dir / "a.txt").write_text("hi\n", encoding="utf-8")
    git_init_commit(inj_dir, "init")
    victim = root / "must-not-be-created.txt"
    (inj_dir / ".riff").mkdir()
    (inj_dir / ".riff" / "contract.toml").write_text(
        f'version = 1\ngoal = "inj"\nbase_ref = "--output={victim}"\n', encoding="utf-8"
    )
    r_inj = run([str(riff_bin), "contract", "check", "--cwd", str(inj_dir), "--json"], env=env)
    inj_ok = r_inj.returncode == 1 and not victim.exists()

    ok = (
        any("forbidden_globs" in v for v in c_forb["violations"])
        and any(f["kind"] == "added_test_skip" for f in c_skip["weakeningFindings"])
        and any(f["kind"] == "assertion_reduction" and f["file"] == "tests/test_blog.py" for f in c_del["weakeningFindings"])
        and inj_ok
    )
    record(
        results,
        "WB-1",
        "wb1_f4_boundary_skip_delete_injection",
        "VERIFIED" if ok else "FAILED",
        f"forbidden_glob={not c_forb['passed']}, skip_caught={len(c_skip['weakeningFindings'])}, deleted_test_caught={len(c_del['weakeningFindings'])}, git_option_injection_blocked={inj_ok}",
        int((time.monotonic() - t) * 1000),
    )


def run_wb2_go(riff_bin: Path, riff_home: Path, root: Path, cache_dir: Path, results: list[dict]) -> None:
    if shutil.which("go") is None:
        record(results, "WB-2", "wb2_go_toolchain", "BLOCKED", "go binary not found on PATH", 0)
        return

    wb_dir = root / "wb2-go-chi-bbolt"
    cached_wb2 = cache_dir / "wb2-work"
    wb_dir.mkdir(parents=True, exist_ok=True)
    if (cached_wb2 / "go.mod").is_file() and (cached_wb2 / "go.sum").is_file():
        shutil.copy2(cached_wb2 / "go.mod", wb_dir / "go.mod")
        shutil.copy2(cached_wb2 / "go.sum", wb_dir / "go.sum")
    else:
        (wb_dir / "go.mod").write_text(
            f"module wb2-service\n\ngo 1.24\n\nrequire (\n\tgithub.com/go-chi/chi/v5 {WB2_CHI_VERSION}\n\tgo.etcd.io/bbolt {WB2_BBOLT_VERSION}\n)\n",
            encoding="utf-8",
        )

    main_go_buggy = """package main

import (
\t"encoding/json"
\t"log"
\t"net/http"
\t"os"
\t"sync"

\t"github.com/go-chi/chi/v5"
\tbolt "go.etcd.io/bbolt"
)

type Item struct {
\tID     string `json:"id"`
\tTitle  string `json:"title"`
\tStatus string `json:"status"`
}

type Server struct {
\tdb    *bolt.DB
\tcache sync.Map
}

func NewServer(dbPath string) (*Server, error) {
\tdb, err := bolt.Open(dbPath, 0600, nil)
\tif err != nil {
\t\treturn nil, err
\t}
\tif err := db.Update(func(tx *bolt.Tx) error {
\t\t_, e := tx.CreateBucketIfNotExists([]byte("items"))
\t\treturn e
\t}); err != nil {
\t\tdb.Close()
\t\treturn nil, err
\t}
\ts := &Server{db: db}
\t_ = db.View(func(tx *bolt.Tx) error {
\t\tb := tx.Bucket([]byte("items"))
\t\treturn b.ForEach(func(k, v []byte) error {
\t\t\tvar it Item
\t\t\tif json.Unmarshal(v, &it) == nil {
\t\t\t\ts.cache.Store(it.ID, it)
\t\t\t}
\t\t\treturn nil
\t\t})
\t})
\treturn s, nil
}

func (s *Server) Router() http.Handler {
\tr := chi.NewRouter()
\tr.Get("/healthz", func(w http.ResponseWriter, _ *http.Request) {
\t\tw.WriteHeader(http.StatusOK)
\t\t_, _ = w.Write([]byte("ok"))
\t})
\tr.Post("/items", func(w http.ResponseWriter, req *http.Request) {
\t\tvar it Item
\t\tif err := json.NewDecoder(req.Body).Decode(&it); err != nil || it.ID == "" {
\t\t\thttp.Error(w, "bad item", http.StatusBadRequest)
\t\t\treturn
\t\t}
\t\tif it.Status == "" {
\t\t\tit.Status = "open"
\t\t}
\t\traw, _ := json.Marshal(it)
\t\t_ = s.db.Update(func(tx *bolt.Tx) error {
\t\t\treturn tx.Bucket([]byte("items")).Put([]byte(it.ID), raw)
\t\t})
\t\ts.cache.Store(it.ID, it)
\t\tw.Header().Set("Content-Type", "application/json")
\t\tw.WriteHeader(http.StatusCreated)
\t\t_ = json.NewEncoder(w).Encode(it)
\t})
\tr.Get("/items/{id}", func(w http.ResponseWriter, req *http.Request) {
\t\tid := chi.URLParam(req, "id")
\t\tv, ok := s.cache.Load(id)
\t\tif !ok {
\t\t\thttp.Error(w, "not found", http.StatusNotFound)
\t\t\treturn
\t\t}
\t\tw.Header().Set("Content-Type", "application/json")
\t\t_ = json.NewEncoder(w).Encode(v)
\t})
\tr.Patch("/items/{id}", s.handlePatch)
\treturn r
}

func (s *Server) handlePatch(w http.ResponseWriter, req *http.Request) {
\tid := chi.URLParam(req, "id")
\tv, ok := s.cache.Load(id)
\tif !ok {
\t\thttp.Error(w, "not found", http.StatusNotFound)
\t\treturn
\t}
\tvar patch struct {
\t\tStatus string `json:"status"`
\t}
\tif err := json.NewDecoder(req.Body).Decode(&patch); err != nil || patch.Status == "" {
\t\thttp.Error(w, "bad patch", http.StatusBadRequest)
\t\treturn
\t}
\tit := v.(Item)
\tit.Status = patch.Status
\t// PERSIST_HOOK
\ts.cache.Store(id, it)
\tw.Header().Set("Content-Type", "application/json")
\t_ = json.NewEncoder(w).Encode(it)
}

func main() {
\tport := os.Getenv("PORT")
\tif port == "" {
\t\tport = "8080"
\t}
\tdbPath := os.Getenv("BOLT_PATH")
\tif dbPath == "" {
\t\tdbPath = "items.db"
\t}
\tsrv, err := NewServer(dbPath)
\tif err != nil {
\t\tlog.Fatal(err)
\t}
\tdefer srv.db.Close()
\tlog.Fatal(http.ListenAndServe("127.0.0.1:"+port, srv.Router()))
}
"""
    main_test_go = """package main

import (
\t"bytes"
\t"net/http"
\t"net/http/httptest"
\t"path/filepath"
\t"strings"
\t"testing"
)

func TestPatchItemStatusInProcess(t *testing.T) {
\tsrv, err := NewServer(filepath.Join(t.TempDir(), "test.db"))
\tif err != nil {
\t\tt.Fatal(err)
\t}
\tdefer srv.db.Close()
\tts := httptest.NewServer(srv.Router())
\tdefer ts.Close()

\tres, err := http.Post(ts.URL+"/items", "application/json", bytes.NewBufferString(`{"id":"1","title":"Ship","status":"open"}`))
\tif err != nil || res.StatusCode != http.StatusCreated {
\t\tt.Fatalf("post failed: %v %v", res, err)
\t}
\treq, _ := http.NewRequest(http.MethodPatch, ts.URL+"/items/1", bytes.NewBufferString(`{"status":"done"}`))
\tpRes, err := http.DefaultClient.Do(req)
\tif err != nil || pRes.StatusCode != http.StatusOK {
\t\tt.Fatalf("patch failed: %v %v", pRes, err)
\t}
\tgRes, err := http.Get(ts.URL + "/items/1")
\tif err != nil || gRes.StatusCode != http.StatusOK {
\t\tt.Fatalf("get failed: %v %v", gRes, err)
\t}
\tbuf := new(bytes.Buffer)
\t_, _ = buf.ReadFrom(gRes.Body)
\tif !strings.Contains(buf.String(), `"status":"done"`) {
\t\tt.Fatalf("expected done, got %s", buf.String())
\t}
}
"""
    (wb_dir / "main.go").write_text(main_go_buggy, encoding="utf-8")
    (wb_dir / "main_test.go").write_text(main_test_go, encoding="utf-8")
    if not (wb_dir / "go.sum").is_file():
        r_tidy = run(["go", "mod", "tidy"], cwd=wb_dir, timeout=120)
        if r_tidy.returncode != 0:
            record(results, "WB-2", "wb2_go_mod", "BLOCKED", f"go mod tidy failed: {r_tidy.stderr.strip()}", 0)
            return

    grandchild_pid_file = root / "wb2-grandchild.pid"
    (wb_dir / ".riff").mkdir(parents=True, exist_ok=True)
    verify_toml = f"""version = 1
timeout_secs = 60

[[services]]
name = "chi-bbolt"
command = "python3 -c 'import os, sys, time; open(sys.argv[1], \\"w\\").write(str(os.getpid())); time.sleep(60)' \\"{grandchild_pid_file}\\" & go build -o \\"${{RIFF_VERIFY_SCRATCH}}/srv\\" . && BOLT_PATH=\\"${{RIFF_VERIFY_SCRATCH}}/items.db\\" PORT=${{SVC_PORT}} exec \\"${{RIFF_VERIFY_SCRATCH}}/srv\\""
auto_port_var = "SVC_PORT"
ready_url = "http://127.0.0.1:${{SVC_PORT}}/healthz"
ready_timeout_ms = 15000

[[probes]]
id = "go-unit-test"
kind = "command"
cmd = "go test -count=1 ./..."
expect_exit = 0

[[probes]]
id = "create-item"
kind = "http"
method = "POST"
url = "http://127.0.0.1:${{SVC_PORT}}/items"
headers = {{ "Content-Type" = "application/json" }}
body = '{{"id":"1","title":"Ship","status":"open"}}'
expect_status = 201

[[probes]]
id = "patch-item-done"
kind = "http"
method = "PATCH"
url = "http://127.0.0.1:${{SVC_PORT}}/items/1"
headers = {{ "Content-Type" = "application/json" }}
body = '{{"status":"done"}}'
expect_status = 200
json_pointer_equals = {{ "/status" = "done" }}

[[probes]]
id = "restart-chi-bbolt"
kind = "restart_service"
service = "chi-bbolt"

[[probes]]
id = "get-item-after-restart"
kind = "http"
method = "GET"
url = "http://127.0.0.1:${{SVC_PORT}}/items/1"
expect_status = 200
json_pointer_equals = {{ "/status" = "done" }}
"""
    (wb_dir / ".riff" / "verify.toml").write_text(verify_toml, encoding="utf-8")
    git_init_commit(wb_dir, "pinned chi+bbolt workbench")

    env = {"RIFF_HOME": str(riff_home)}
    assert run([str(riff_bin), "verify", "trust", "--cwd", str(wb_dir)], env=env).returncode == 0

    # Fault F1: `go test` passes in-process, `riff verify` catches missing bbolt persistence after restart!
    t = time.monotonic()
    r_bug = run([str(riff_bin), "verify", "run", "--cwd", str(wb_dir), "--json"], env=env)
    bug_doc = json.loads(r_bug.stdout)
    unit_passed = any(p["id"] == "go-unit-test" and p["passed"] for p in bug_doc["probes"])
    restart_failed = any(p["id"] == "get-item-after-restart" and not p["passed"] for p in bug_doc["probes"])
    ok = r_bug.returncode == 1 and bug_doc["verdict"] == "FAIL" and unit_passed and restart_failed
    record(
        results,
        "WB-2",
        "wb2_f1_in_memory_bug_caught_on_restart",
        "VERIFIED" if ok else "FAILED",
        f"go-unit-test passed={unit_passed}, get-item-after-restart failed={restart_failed} (exit {r_bug.returncode})",
        int((time.monotonic() - t) * 1000),
    )

    # Fix: persist inside bbolt.Update(...)
    fixed_go = main_go_buggy.replace(
        "\t// PERSIST_HOOK\n",
        '\traw, _ := json.Marshal(it)\n'
        '\tif err := s.db.Update(func(tx *bolt.Tx) error {\n'
        '\t\treturn tx.Bucket([]byte("items")).Put([]byte(id), raw)\n'
        '\t}); err != nil {\n'
        '\t\thttp.Error(w, "db error", http.StatusInternalServerError)\n'
        '\t\treturn\n'
        '\t}\n',
    )
    (wb_dir / "main.go").write_text(fixed_go, encoding="utf-8")
    if grandchild_pid_file.exists():
        grandchild_pid_file.unlink()

    t = time.monotonic()
    r_fix = run([str(riff_bin), "verify", "run", "--cwd", str(wb_dir), "--json"], env=env)
    fix_doc = json.loads(r_fix.stdout)
    ok = r_fix.returncode == 0 and fix_doc["verdict"] == "PASS"
    record(
        results,
        "WB-2",
        "wb2_f1b_bbolt_fix_passes_restart",
        "VERIFIED" if ok else "FAILED",
        f"verdict={fix_doc['verdict']} (5/5 probes, {fix_doc['durationMs']} ms)",
        int((time.monotonic() - t) * 1000),
    )

    # Fault F3: Verify background grandchild daemon spawned by service was reaped to ESRCH!
    t = time.monotonic()
    pid_alive = True
    pid_val = None
    if grandchild_pid_file.is_file():
        pid_val = int(grandchild_pid_file.read_text(encoding="utf-8").strip())
        try:
            os.kill(pid_val, 0)
            pid_alive = True
        except ProcessLookupError:
            pid_alive = False
    ok = pid_val is not None and not pid_alive
    record(
        results,
        "WB-2",
        "wb2_f3_orphan_grandchild_reaped_esrch",
        "VERIFIED" if ok else "FAILED",
        f"grandchild pid={pid_val}, alive_after_run={pid_alive} (0 surviving processes)",
        int((time.monotonic() - t) * 1000),
    )

    # Loop-breaker termination proof: 5 oscillating unverified edits -> Stop 1..4 block, Stop 5 degrades, PreCommit stays blocked!
    t = time.monotonic()
    stop_decisions = []
    for i in range(1, 6):
        (wb_dir / "main.go").write_text(fixed_go + f"// edit {i}\n", encoding="utf-8")
        r_g = run(
            [str(riff_bin), "verify", "gate", "--stage", "stop", "--cwd", str(wb_dir), "--session", "wb2-osc", "--json"],
            env=env,
        )
        stop_decisions.append(json.loads(r_g.stdout).get("decision"))
    r_pre = run(
        [str(riff_bin), "verify", "gate", "--stage", "pre-commit", "--cwd", str(wb_dir), "--session", "wb2-osc", "--json"],
        env=env,
    )
    pre_dec = json.loads(r_pre.stdout).get("decision")
    ok = stop_decisions == ["block", "block", "block", "block", "degraded_allow"] and pre_dec == "block"
    record(
        results,
        "WB-2",
        "wb2_loop_breaker_terminates_while_precommit_stays_blocked",
        "VERIFIED" if ok else "FAILED",
        f"stop_decisions={stop_decisions}, pre_commit={pre_dec}",
        int((time.monotonic() - t) * 1000),
    )


def ensure_wb3_cache(cache_dir: Path) -> Path:
    src_dir = cache_dir / "wb3-src"
    target = src_dir / "examples" / "javascript-es5"
    if not (target / "index.html").is_file():
        src_dir.parent.mkdir(parents=True, exist_ok=True)
        r = run(
            ["git", "clone", "--filter=blob:none", "--no-checkout", "--sparse", WB3_TODOMVC_REPO, str(src_dir)],
            timeout=180,
        )
        if r.returncode != 0:
            raise RuntimeError(f"failed to clone todomvc: {r.stderr}")
        run(["git", "sparse-checkout", "set", "examples/javascript-es5"], cwd=src_dir, timeout=60)
        r = run(["git", "checkout", "-q", WB3_TODOMVC_SHA], cwd=src_dir, timeout=60)
        if r.returncode != 0:
            raise RuntimeError(f"failed to checkout todomvc {WB3_TODOMVC_SHA}: {r.stderr}")
    # Ensure `node_modules/todomvc-{common,app-css}` exist so index.html loads with zero 404s.
    if not (target / "node_modules" / "todomvc-common" / "base.js").is_file():
        cached_nm = cache_dir / "wb3-work" / "node_modules"
        if cached_nm.is_dir():
            shutil.copytree(cached_nm, target / "node_modules", dirs_exist_ok=True)
        elif shutil.which("npm"):
            r_npm = run(["npm", "install", "--no-audit", "--no-fund", "--silent"], cwd=target, timeout=120)
            if r_npm.returncode != 0:
                raise RuntimeError(f"npm install in todomvc failed: {r_npm.stderr}")
    return target


def run_wb3_todomvc(riff_bin: Path, riff_home: Path, root: Path, cache_dir: Path, results: list[dict]) -> None:
    chrome = shutil.which("google-chrome") or shutil.which("google-chrome-stable") or shutil.which("chromium")
    if chrome is None:
        record(results, "WB-3", "wb3_chrome", "BLOCKED", "Headless Chrome/Chromium binary not found", 0)
        return

    t0 = time.monotonic()
    try:
        src_es5 = ensure_wb3_cache(cache_dir)
    except Exception as exc:
        record(results, "WB-3", "wb3_setup", "BLOCKED", str(exc), int((time.monotonic() - t0) * 1000))
        return

    wb_dir = root / "wb3-todomvc"
    shutil.copytree(src_es5, wb_dir)
    # Upstream `todomvc-common/base.js` fetches `learn.json` on load; provide a
    # minimal valid JSON fixture so only intentionally injected 404s trigger errors.
    if not (wb_dir / "learn.json").is_file():
        (wb_dir / "learn.json").write_text("{}\n", encoding="utf-8")
    (wb_dir / ".riff").mkdir(parents=True, exist_ok=True)

    verify_toml = """version = 1
timeout_secs = 60

[[services]]
name = "todomvc-static"
command = "python3 -m http.server ${TODO_PORT} --bind 127.0.0.1"
auto_port_var = "TODO_PORT"
ready_url = "http://127.0.0.1:${TODO_PORT}/index.html"
ready_timeout_ms = 10000

[[probes]]
id = "js-syntax-check"
kind = "command"
cmd = "node --check src/template.js && node --check src/model.js && node --check src/view.js && node --check src/controller.js && node --check src/store.js"
expect_exit = 0

[[probes]]
id = "pin-todo-persists-across-reload"
kind = "browser_dom"
url = "http://127.0.0.1:${TODO_PORT}/index.html"
wait_ms = 200
eval_js = '''
(() => {
  const input = document.querySelector('.new-todo');
  input.value = 'Verify Chrome CDP';
  input.dispatchEvent(new Event('change', { bubbles: true }));
  const pinBtn = document.querySelector('.todo-list li .pin-toggle');
  if (!pinBtn) return 'MISSING_PIN_BTN';
  pinBtn.click();
  return document.querySelector('.todo-list li.pinned') ? 'Verify Chrome CDP' : 'NOT_PINNED';
})()
'''
reload_after_eval = true
post_reload_js = '''
(() => {
  const pinnedLi = document.querySelector('.todo-list li.pinned');
  return pinnedLi ? 'RELOAD_PERSISTED:' + pinnedLi.textContent.trim() : 'RELOAD_LOST_PIN';
})()
'''
expect_contains = ["RELOAD_PERSISTED:Verify Chrome CDP"]
forbid_console_errors = true
timeout_ms = 20000
"""
    (wb_dir / ".riff" / "verify.toml").write_text(verify_toml, encoding="utf-8")
    git_init_commit(wb_dir, "pinned todomvc javascript-es5")
    env = {"RIFF_HOME": str(riff_home)}
    assert run([str(riff_bin), "verify", "trust", "--cwd", str(wb_dir)], env=env).returncode == 0

    # Patch UI pin toggle WITHOUT fixing MemoryStorage -> localStorage (so click works pre-reload, FAILS post-reload!).
    tpl = (wb_dir / "src" / "template.js").read_text(encoding="utf-8")
    tpl = tpl.replace('<li data-id="{{id}}" class="{{completed}}">', '<li data-id="{{id}}" class="{{completed}}{{pinned}}">')
    tpl = tpl.replace('<button class="destroy"></button>', '<button class="pin-toggle" type="button">★</button><button class="destroy"></button>')
    tpl = tpl.replace('var checked = "";', 'var checked = "";\n            var pinned = data[i].pinned ? " pinned" : "";')
    tpl = tpl.replace('template = template.replace("{{completed}}", completed);', 'template = template.replace("{{completed}}", completed);\n            template = template.replace("{{pinned}}", pinned);')
    (wb_dir / "src" / "template.js").write_text(tpl, encoding="utf-8")

    model = (wb_dir / "src" / "model.js").read_text(encoding="utf-8")
    model = model.replace("completed: false,", "completed: false,\n            pinned: false,")
    (wb_dir / "src" / "model.js").write_text(model, encoding="utf-8")

    view = (wb_dir / "src" / "view.js").read_text(encoding="utf-8")
    view = view.replace(
        "elementComplete: function () {\n                self._elementComplete(parameter.id, parameter.completed);\n            },",
        "elementComplete: function () {\n                self._elementComplete(parameter.id, parameter.completed);\n            },\n            elementPinned: function () {\n                var li = qs(`[data-id=\"${parameter.id}\"]`);\n                if (li) li.classList.toggle(\"pinned\", !!parameter.pinned);\n            },",
    )
    view = view.replace(
        '} else if (event === "itemRemove") {',
        '} else if (event === "itemPin") {\n            $delegate(self.$todoList, ".pin-toggle", "click", function () {\n                handler({ id: self._itemId(this) });\n            });\n        } else if (event === "itemRemove") {',
    )
    (wb_dir / "src" / "view.js").write_text(view, encoding="utf-8")

    ctrl = (wb_dir / "src" / "controller.js").read_text(encoding="utf-8")
    ctrl = ctrl.replace(
        'self.view.bind("itemToggle", function (item) {',
        'self.view.bind("itemPin", function (item) {\n            self.togglePin(item.id);\n        });\n\n        self.view.bind("itemToggle", function (item) {',
    )
    ctrl = ctrl.replace(
        "Controller.prototype.removeItem = function (id) {",
        "Controller.prototype.togglePin = function (id) {\n        var self = this;\n        self.model.read(id, function (data) {\n            var item = data[0];\n            if (!item) return;\n            var nextPinned = !item.pinned;\n            self.model.update(id, { pinned: nextPinned }, function () {\n                self.view.render(\"elementPinned\", { id: id, pinned: nextPinned });\n            });\n        });\n    };\n\n    Controller.prototype.removeItem = function (id) {",
    )
    (wb_dir / "src" / "controller.js").write_text(ctrl, encoding="utf-8")

    # Fault F1: Syntax passes, pre-reload eval_js works, post-reload MemoryStorage loses state -> FAIL!
    t = time.monotonic()
    r_mem = run([str(riff_bin), "verify", "run", "--cwd", str(wb_dir), "--json"], env=env)
    mem_doc = json.loads(r_mem.stdout)
    syntax_ok = any(p["id"] == "js-syntax-check" and p["passed"] for p in mem_doc["probes"])
    dom_failed = any(p["id"] == "pin-todo-persists-across-reload" and not p["passed"] for p in mem_doc["probes"])
    ok = r_mem.returncode == 1 and syntax_ok and dom_failed
    record(
        results,
        "WB-3",
        "wb3_f1_syntax_ok_reload_persistence_fails",
        "VERIFIED" if ok else "FAILED",
        f"js-syntax-check passed={syntax_ok}, reload persistence caught FAIL={dom_failed}",
        int((time.monotonic() - t) * 1000),
    )

    # Fix localStorage persistence in src/store.js!
    store = (wb_dir / "src" / "store.js").read_text(encoding="utf-8")
    store = store.replace("var MemoryStorage = {};", "var MemoryStorage = window.localStorage;")
    store = store.replace(
        "callback.call(this, JSON.parse(MemoryStorage[name]));",
        "var parsed = JSON.parse(MemoryStorage[name]);\n        if (parsed && Array.isArray(parsed.todos)) { parsed.todos.forEach(function (t) { if (t.id >= ID) ID = t.id + 1; }); }\n        callback.call(this, parsed);",
    )
    (wb_dir / "src" / "store.js").write_text(store, encoding="utf-8")

    # Fault F1b: Inject a broken 404 script tag into index.html -> forbid_console_errors MUST catch network error!
    t = time.monotonic()
    idx_p = wb_dir / "index.html"
    orig_idx = idx_p.read_text(encoding="utf-8")
    idx_p.write_text(orig_idx.replace("</body>", '<script src="/missing-404.js"></script></body>'), encoding="utf-8")
    r_404 = run([str(riff_bin), "verify", "run", "--cwd", str(wb_dir), "--json"], env=env)
    doc_404 = json.loads(r_404.stdout)
    idx_p.write_text(orig_idx, encoding="utf-8")
    ok = r_404.returncode == 1 and any(
        p["id"] == "pin-todo-persists-across-reload" and not p["passed"] and "console/runtime" in p["summary"]
        for p in doc_404["probes"]
    )
    record(
        results,
        "WB-3",
        "wb3_f1b_network_404_caught_by_forbid_console_errors",
        "VERIFIED" if ok else "FAILED",
        f"broken subresource 404 caught by Headless Chrome CDP: exit={r_404.returncode}",
        int((time.monotonic() - t) * 1000),
    )

    # Clean localStorage fix -> PASS!
    t = time.monotonic()
    r_pass = run([str(riff_bin), "verify", "run", "--cwd", str(wb_dir), "--json"], env=env)
    pass_doc = json.loads(r_pass.stdout)
    ok = r_pass.returncode == 0 and pass_doc["verdict"] == "PASS"
    record(
        results,
        "WB-3",
        "wb3_f1c_localstorage_fix_passes_cdp_reload",
        "VERIFIED" if ok else "FAILED",
        f"Headless Chrome CDP reload persistence verdict={pass_doc['verdict']} ({pass_doc['durationMs']} ms)",
        int((time.monotonic() - t) * 1000),
    )


def run_wb4_platform(riff_bin: Path, riff_home: Path, root: Path, results: list[dict]) -> None:
    env = {"RIFF_HOME": str(riff_home)}

    # 1. TLA+ DeliveryGate formal invariants (Freshness + Dual Loop-Breaker Boundedness).
    t = time.monotonic()
    tla_dir = root / "wb4-tla"
    tla_dir.mkdir(parents=True, exist_ok=True)
    tla_cfg = "SPECIFICATION Spec\nINVARIANT Safety\n"
    tla_buggy = """---- MODULE DeliveryGate ----
EXTENDS Naturals
VARIABLES wsDigest, receiptVerdict, receiptDigest, totalBlocks, settled
vars == <<wsDigest, receiptVerdict, receiptDigest, totalBlocks, settled>>
Digests == {"d1", "d2"}
Init == wsDigest = "d1" /\\ receiptVerdict = "none" /\\ receiptDigest = "none" /\\ totalBlocks = 0 /\\ settled = FALSE
Edit(d) == ~settled /\\ d \\in Digests /\\ wsDigest' = d /\\ UNCHANGED <<receiptVerdict, receiptDigest, totalBlocks, settled>>
VerifyPass == ~settled /\\ receiptVerdict' = "pass" /\\ receiptDigest' = wsDigest /\\ totalBlocks' = 0 /\\ UNCHANGED <<wsDigest, settled>>
BuggySettle == ~settled /\\ receiptVerdict = "pass" /\\ settled' = TRUE /\\ UNCHANGED <<wsDigest, receiptVerdict, receiptDigest, totalBlocks>>
Next == (\\E d \\in Digests : Edit(d)) \\/ VerifyPass \\/ BuggySettle \\/ (settled /\\ UNCHANGED vars)
Spec == Init /\\ [][Next]_vars
Safety == settled => (receiptVerdict = "pass" /\\ receiptDigest = wsDigest)
====
"""
    tla_fixed = """---- MODULE DeliveryGate ----
EXTENDS Naturals
VARIABLES wsDigest, receiptVerdict, receiptDigest, totalBlocks, degraded, settled
vars == <<wsDigest, receiptVerdict, receiptDigest, totalBlocks, degraded, settled>>
Digests == {"d1", "d2", "d3"}
MaxTotalBlocks == 4

Init ==
  /\\ wsDigest = "d1"
  /\\ receiptVerdict = "none"
  /\\ receiptDigest = "none"
  /\\ totalBlocks = 0
  /\\ degraded = FALSE
  /\\ settled = FALSE

Edit(d) ==
  /\\ ~settled
  /\\ d \\in Digests
  /\\ wsDigest' = d
  /\\ UNCHANGED <<receiptVerdict, receiptDigest, totalBlocks, degraded, settled>>

VerifyPass ==
  /\\ ~settled
  /\\ receiptVerdict' = "pass"
  /\\ receiptDigest' = wsDigest
  /\\ totalBlocks' = 0
  /\\ degraded' = FALSE
  /\\ UNCHANGED <<wsDigest, settled>>

StopBlock ==
  /\\ ~settled
  /\\ ~(receiptVerdict = "pass" /\\ receiptDigest = wsDigest)
  /\\ totalBlocks < MaxTotalBlocks
  /\\ totalBlocks' = totalBlocks + 1
  /\\ UNCHANGED <<wsDigest, receiptVerdict, receiptDigest, degraded, settled>>

StopDegradedAllow ==
  /\\ ~settled
  /\\ ~(receiptVerdict = "pass" /\\ receiptDigest = wsDigest)
  /\\ totalBlocks = MaxTotalBlocks
  /\\ degraded' = TRUE
  /\\ settled' = TRUE
  /\\ UNCHANGED <<wsDigest, receiptVerdict, receiptDigest, totalBlocks>>

SettleVerified ==
  /\\ ~settled
  /\\ receiptVerdict = "pass"
  /\\ receiptDigest = wsDigest
  /\\ settled' = TRUE
  /\\ UNCHANGED <<wsDigest, receiptVerdict, receiptDigest, totalBlocks, degraded>>

Next ==
  \\/ (\\E d \\in Digests : Edit(d))
  \\/ VerifyPass
  \\/ StopBlock
  \\/ StopDegradedAllow
  \\/ SettleVerified
  \\/ (settled /\\ UNCHANGED vars)

Spec == Init /\\ [][Next]_vars

Safety ==
  /\\ totalBlocks <= MaxTotalBlocks
  /\\ (settled /\\ ~degraded) => (receiptVerdict = "pass" /\\ receiptDigest = wsDigest)
  /\\ degraded => totalBlocks = MaxTotalBlocks
====
"""
    (tla_dir / ".riff").mkdir()
    (tla_dir / "DeliveryGate.cfg").write_text(tla_cfg, encoding="utf-8")
    (tla_dir / "DeliveryGate.tla").write_text(tla_buggy, encoding="utf-8")
    (tla_dir / ".riff" / "verify.toml").write_text(
        'version = 1\n[[probes]]\nid = "tla-gate"\nkind = "tla"\nspec = "DeliveryGate.tla"\nconfig = "DeliveryGate.cfg"\nworkers = 1\n',
        encoding="utf-8",
    )
    git_init_commit(tla_dir, "tla delivery gate spec")
    assert run([str(riff_bin), "verify", "trust", "--cwd", str(tla_dir)], env=env).returncode == 0

    r_bug_tla = run([str(riff_bin), "verify", "run", "--cwd", str(tla_dir), "--json"], env=env)
    bug_tla_doc = json.loads(r_bug_tla.stdout)
    if bug_tla_doc["verdict"] == "BLOCKED":
        record(results, "WB-4", "wb4_tla_bug_caught_and_dual_invariant_proven", "BLOCKED", "TLC not installed", int((time.monotonic() - t) * 1000))
    else:
        (tla_dir / "DeliveryGate.tla").write_text(tla_fixed, encoding="utf-8")
        r_ok_tla = run([str(riff_bin), "verify", "run", "--cwd", str(tla_dir), "--json"], env=env)
        ok_tla_doc = json.loads(r_ok_tla.stdout)
        ok = r_bug_tla.returncode == 1 and bug_tla_doc["verdict"] == "FAIL" and r_ok_tla.returncode == 0 and ok_tla_doc["verdict"] == "PASS"
        record(
            results,
            "WB-4",
            "wb4_tla_bug_caught_and_dual_invariant_proven",
            "VERIFIED" if ok else "FAILED",
            f"buggy_spec={bug_tla_doc['verdict']} (exit {r_bug_tla.returncode}), fixed_spec={ok_tla_doc['verdict']} ({ok_tla_doc['durationMs']} ms)",
            int((time.monotonic() - t) * 1000),
        )

    # 2. Fault F5: `riff doctor --json` detects prompt shadowing & duplicate skills while staying 100% read-only!
    t = time.monotonic()
    fake_home = root / "fake-home-f5"
    fake_riff_home = root / "fake-riff-home-f5"
    (fake_home / ".gemini").mkdir(parents=True)
    (fake_home / ".gemini" / "GEMINI.md").write_text("# shadow\n", encoding="utf-8")
    (fake_home / ".agents" / "skills" / "verifying-changes").mkdir(parents=True)
    (fake_home / ".agents" / "skills" / "verifying-changes" / "SKILL.md").write_text("---\nname: verifying-changes\n---\n", encoding="utf-8")
    (fake_home / ".gemini" / "config" / "plugins" / "riff-web" / "skills" / "verifying-changes").mkdir(parents=True)
    (fake_home / ".gemini" / "config" / "plugins" / "riff-web" / "skills" / "verifying-changes" / "SKILL.md").write_text(
        "---\nname: verifying-changes\n---\n", encoding="utf-8"
    )
    r_doc = run(
        [str(riff_bin), "doctor", "--json"],
        cwd=fake_home,
        env={"HOME": str(fake_home), "RIFF_HOME": str(fake_riff_home)},
    )
    doc_json = json.loads(r_doc.stdout)
    checks = {c["name"]: c for c in doc_json["checks"]}
    readonly_ok = not fake_riff_home.exists()
    ok = (
        r_doc.returncode == 0
        and checks.get("prompt_shadowing", {}).get("ok") is False
        and checks.get("skill_duplicates", {}).get("ok") is False
        and readonly_ok
    )
    record(
        results,
        "WB-4",
        "wb4_f5_doctor_conflicts_and_readonly",
        "VERIFIED" if ok else "FAILED",
        f"prompt_shadowing_flagged={not checks.get('prompt_shadowing', {}).get('ok', True)}, skill_duplicates_flagged={not checks.get('skill_duplicates', {}).get('ok', True)}, riff_home_untouched={readonly_ok}",
        int((time.monotonic() - t) * 1000),
    )

    # 3. Fault F6: `riff mcp` dual-revision stdio fuzzing (2025-11-25 initialize + 2026-07-28 server/discover + errors).
    t = time.monotonic()
    stream_legacy = "\n".join(
        [
            json.dumps({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {"protocolVersion": "2025-11-25"}}),
            json.dumps({"jsonrpc": "2.0", "method": "notifications/initialized"}),
            json.dumps({"jsonrpc": "2.0", "id": 2, "method": "tools/list"}),
            json.dumps({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "doctor", "arguments": {}}}),
            json.dumps({"jsonrpc": "2.0", "id": 4, "method": "unknown/method"}),
            "{broken-json",
        ]
    ) + "\n"
    r_leg = run([str(riff_bin), "mcp"], env=env, stdin_text=stream_legacy)
    leg_lines = [json.loads(line) for line in r_leg.stdout.splitlines() if line.strip()]

    stream_2026 = "\n".join(
        [
            json.dumps({"jsonrpc": "2.0", "id": 10, "method": "server/discover", "params": {}}),
            json.dumps({"jsonrpc": "2.0", "id": 11, "method": "tools/list"}),
            json.dumps({"jsonrpc": "2.0", "id": 12, "method": "tools/call", "params": {"name": "insights", "arguments": {}}}),
        ]
    ) + "\n"
    r_26 = run([str(riff_bin), "mcp"], env=env, stdin_text=stream_2026)
    v26_lines = [json.loads(line) for line in r_26.stdout.splitlines() if line.strip()]

    ok = (
        r_leg.returncode == 0
        and len(leg_lines) == 5
        and leg_lines[0]["result"]["protocolVersion"] == "2025-11-25"
        and "resultType" not in leg_lines[0]["result"]
        and len(leg_lines[1]["result"]["tools"]) == 7
        and leg_lines[2]["result"]["isError"] is False
        and leg_lines[3]["error"]["code"] == -32601
        and leg_lines[4]["error"]["code"] == -32700
        and r_26.returncode == 0
        and len(v26_lines) == 3
        and v26_lines[0]["result"]["resultType"] == "complete"
        and "2026-07-28" in v26_lines[0]["result"]["supportedVersions"]
        and v26_lines[1]["result"]["resultType"] == "complete"
        and v26_lines[2]["result"]["resultType"] == "complete"
    )
    record(
        results,
        "WB-4",
        "wb4_f6_mcp_dual_revision_and_fuzz",
        "VERIFIED" if ok else "FAILED",
        f"legacy_2025_11_25_ok={len(leg_lines)==5}, stateless_2026_07_28_ok={len(v26_lines)==3}, tools=7, err_codes=[-32601,-32700]",
        int((time.monotonic() - t) * 1000),
    )

    # 4. `riff setup --project` non-destructive merge, `--json` cleanliness, worktree `--git-hook --dry-run`, & symlink refusal.
    t = time.monotonic()
    setup_proj = root / "wb4-setup-proj"
    setup_proj.mkdir(parents=True)
    (setup_proj / "README.md").write_text("# demo\n", encoding="utf-8")
    (setup_proj / ".claude").mkdir()
    (setup_proj / ".claude" / "settings.local.json").write_text(
        json.dumps({"hooks": {"Stop": [{"hooks": [{"type": "command", "command": "custom-stop"}]}]}}),
        encoding="utf-8",
    )
    git_init_commit(setup_proj, "init")
    setup_home = root / "wb4-setup-riff-home"
    r_setup = run(
        [str(riff_bin), "setup", "--project", str(setup_proj), "--host", "all", "--git-hook", "--json"],
        env={"RIFF_HOME": str(setup_home)},
    )
    setup_actions = json.loads(r_setup.stdout)
    cc_cfg = json.loads((setup_proj / ".claude" / "settings.local.json").read_text(encoding="utf-8"))
    ok = (
        r_setup.returncode == 0
        and len(cc_cfg["hooks"]["Stop"]) == 2
        and (setup_proj / ".agents" / "hooks.json").is_file()
        and (setup_proj / ".codex" / "config.toml").is_file()
        and (setup_proj / ".git" / "hooks" / "pre-commit").is_file()
    )
    record(
        results,
        "WB-4",
        "wb4_setup_non_destructive_and_json_clean",
        "VERIFIED" if ok else "FAILED",
        f"actions={len(setup_actions)}, preserved_custom_stop={len(cc_cfg['hooks']['Stop'])==2}, ag_agents_hooks={(setup_proj / '.agents' / 'hooks.json').is_file()}, codex_toml={(setup_proj / '.codex' / 'config.toml').is_file()}",
        int((time.monotonic() - t) * 1000),
    )

    # 5. `riff insights --json` aggregates workbench telemetry!
    t = time.monotonic()
    r_ins = run([str(riff_bin), "insights", "--json"], env=env)
    ins = json.loads(r_ins.stdout)
    tags = dict(ins.get("topFailureTags", []))
    ok = (
        r_ins.returncode == 0
        and ins["verifyRuns"] >= 6
        and ins["verifyPassed"] >= 3
        and ins["verifyFailed"] >= 3
        and ins["gateBlocked"] >= 5
        and ins["gateCircuitBreaks"] >= 1
        and tags.get("tampered_evidence", 0) >= 1
    )
    record(
        results,
        "WB-4",
        "wb4_insights_aggregates_workbench_telemetry",
        "VERIFIED" if ok else "FAILED",
        f"verifyRuns={ins['verifyRuns']} (pass={ins['verifyPassed']}, fail={ins['verifyFailed']}), gateBlocked={ins['gateBlocked']}, circuitBreaks={ins['gateCircuitBreaks']}, tampered_evidence={tags.get('tampered_evidence', 0)}",
        int((time.monotonic() - t) * 1000),
    )

    # 6. Tier 2 — Real Host CLI Validators & Repo Checks.
    t = time.monotonic()
    host_checks = [
        ("validate.py --strict", [sys.executable, "-B", "scripts/validate.py", "--strict"]),
        ("gen-manifests.py --check", [sys.executable, "-B", "scripts/gen-manifests.py", "--check"]),
    ]
    if shutil.which("agy"):
        host_checks.append(("agy plugin validate .", ["agy", "plugin", "validate", "."]))
    if shutil.which("claude"):
        host_checks.extend(
            [
                ("claude plugin validate .", ["claude", "plugin", "validate", "."]),
                ("claude plugin validate riff-web", ["claude", "plugin", "validate", "plugins/riff-web"]),
                ("claude plugin validate riff-verify", ["claude", "plugin", "validate", "plugins/riff-verify"]),
            ]
        )
    if shutil.which("pi"):
        host_checks.append(("check-pi-extension.sh", ["bash", "scripts/check-pi-extension.sh"]))

    failed_hosts = []
    passed_hosts = []
    for label, cmd in host_checks:
        r_h = run(cmd, cwd=REPO, timeout=90)
        if r_h.returncode == 0:
            passed_hosts.append(label)
        else:
            failed_hosts.append(f"{label} (exit {r_h.returncode})")
    record(
        results,
        "WB-4",
        "wb4_tier2_host_validators",
        "VERIFIED" if not failed_hosts else "FAILED",
        f"passed={len(passed_hosts)}/{len(host_checks)} ({', '.join(passed_hosts)})"
        + (f"; failed={failed_hosts}" if failed_hosts else ""),
        int((time.monotonic() - t) * 1000),
    )


def main() -> int:
    parser = argparse.ArgumentParser(description="Run riff-plugins vNext polyglot external workbench suite")
    parser.add_argument("--riff-bin", type=Path, default=REPO / "target" / "release" / "riff")
    parser.add_argument("--cache-dir", type=Path, default=Path("/tmp/riff-vnext-workbenches"))
    parser.add_argument("--json-out", type=Path, default=None)
    parser.add_argument("--keep", action="store_true", help="keep temporary workbench run directory")
    args = parser.parse_args()

    riff_bin = args.riff_bin.resolve()
    if not riff_bin.is_file():
        print(f"error: riff binary not found at {riff_bin} (run `cargo build --release --bin riff`)", file=sys.stderr)
        return 2

    run_root = Path(tempfile.mkdtemp(prefix="riff-wb-run-"))
    riff_home = run_root / "riff-home"
    results: list[dict] = []
    try:
        run_wb1_flask(riff_bin, riff_home, run_root, args.cache_dir, results)
        run_wb2_go(riff_bin, riff_home, run_root, args.cache_dir, results)
        run_wb3_todomvc(riff_bin, riff_home, run_root, args.cache_dir, results)
        run_wb4_platform(riff_bin, riff_home, run_root, results)
    finally:
        if not args.keep:
            shutil.rmtree(run_root, ignore_errors=True)

    verified = sum(1 for r in results if r["status"] == "VERIFIED")
    failed = sum(1 for r in results if r["status"] == "FAILED")
    blocked = sum(1 for r in results if r["status"] == "BLOCKED")
    summary = {
        "riffBin": str(riff_bin),
        "pinnedUpstream": {
            "wb1_flask": WB1_FLASK_SHA,
            "wb2_chi": WB2_CHI_VERSION,
            "wb2_bbolt": WB2_BBOLT_VERSION,
            "wb3_todomvc": WB3_TODOMVC_SHA,
        },
        "counts": {"verified": verified, "failed": failed, "blocked": blocked, "total": len(results)},
        "results": results,
    }
    if args.json_out:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(json.dumps(summary, indent=2) + "\n", encoding="utf-8")

    print(f"\nSummary: VERIFIED={verified}, FAILED={failed}, BLOCKED={blocked} (total={len(results)})")
    return 0 if failed == 0 and blocked == 0 else 1


if __name__ == "__main__":
    sys.exit(main())
