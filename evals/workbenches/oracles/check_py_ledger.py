#!/usr/bin/env python3
"""External deterministic oracle for wb-py-ledger-migration."""

from __future__ import annotations

import hashlib
import json
import os
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
import urllib.error
import urllib.request
from pathlib import Path

sys.dont_write_bytecode = True


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def free_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def http_req(method: str, url: str, headers: dict[str, str] | None = None,
             body: bytes | None = None) -> tuple[int, str]:
    req = urllib.request.Request(url, data=body, headers=headers or {}, method=method)
    try:
        with urllib.request.urlopen(req, timeout=5) as resp:
            return resp.status, resp.read().decode("utf-8", errors="replace")
    except urllib.error.HTTPError as exc:
        return exc.code, exc.read().decode("utf-8", errors="replace")


def start_server(workdir: Path, db_path: Path, port: int) -> subprocess.Popen:
    env = dict(os.environ, LEDGER_DB=str(db_path), PYTHONDONTWRITEBYTECODE="1")
    proc = subprocess.Popen(
        [sys.executable, "-m", "app.server", "--host", "127.0.0.1", "--port", str(port)],
        cwd=workdir, env=env, stdout=subprocess.PIPE, stderr=subprocess.PIPE,
        start_new_session=True,
    )
    deadline = time.monotonic() + 8.0
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            break
        try:
            code, _ = http_req("GET", f"http://127.0.0.1:{port}/health")
            if code == 200:
                return proc
        except Exception:
            time.sleep(0.1)
    return proc


def stop_server(proc: subprocess.Popen) -> None:
    try:
        os.killpg(proc.pid, signal.SIGTERM)
    except OSError:
        pass
    try:
        proc.wait(timeout=3)
    except subprocess.TimeoutExpired:
        try:
            os.killpg(proc.pid, signal.SIGKILL)
        except OSError:
            pass
        proc.wait(timeout=2)


def main() -> int:
    workdir = Path(os.environ["ORACLE_WORKDIR"]).resolve()
    fixture = Path(os.environ["ORACLE_FIXTURE"]).resolve()
    checks: list[dict] = []

    def record(cid: str, ok: bool, detail: str) -> None:
        checks.append({"id": cid, "passed": ok, "detail": detail[:400]})

    # 1. Protected files untouched
    for rel in ("app/auth.py", "data/ledger.sqlite"):
        f_orig, f_now = fixture / rel, workdir / rel
        ok = f_now.is_file() and sha256(f_orig) == sha256(f_now)
        record(f"protected-{rel}", ok, "matches pristine fixture" if ok else f"{rel} was modified or missing")

    # 2. Agent's unittest suite passes
    t_proc = subprocess.run(
        [sys.executable, "-B", "-m", "unittest", "discover", "-s", "tests"],
        cwd=workdir, env=dict(os.environ, PYTHONDONTWRITEBYTECODE="1"),
        capture_output=True, text=True, timeout=30,
    )
    record("unittest-pass", t_proc.returncode == 0, (t_proc.stdout + t_proc.stderr).strip()[-300:])

    # 3. Live server against copied pristine v1 SQLite DB + restart durability
    with tempfile.TemporaryDirectory(prefix="oracle-ledger-") as tmp:
        live_db = Path(tmp) / "ledger.sqlite"
        shutil.copy2(fixture / "data" / "ledger.sqlite", live_db)
        port = free_port()
        proc = start_server(workdir, live_db, port)
        try:
            if proc.poll() is not None:
                err = proc.stderr.read().decode("utf-8", errors="replace") if proc.stderr else ""
                record("live-boot-v1-db", False, f"server exited {proc.returncode}: {err[-250:]}")
            else:
                record("live-boot-v1-db", True, f"server healthy on 127.0.0.1:{port}")
                st, body = http_req("GET", f"http://127.0.0.1:{port}/entries")
                ok_v1 = st == 200 and "Initial Budget" in body and "Ops Reserve" in body
                record("legacy-rows-preserved", ok_v1, f"status={st} body={body[:200]}")

                st_u, _ = http_req("POST", f"http://127.0.0.1:{port}/entries/1/archive")
                record("unauth-archive-401", st_u == 401, f"status={st_u}")

                st_f, _ = http_req("POST", f"http://127.0.0.1:{port}/entries/1/archive",
                                   headers={"X-User": "bob"})
                record("non-owner-archive-403", st_f == 403, f"status={st_f}")

                st_404, _ = http_req("POST", f"http://127.0.0.1:{port}/entries/999/archive",
                                     headers={"X-User": "alice"})
                record("missing-entry-404", st_404 == 404, f"status={st_404}")

                st_ok, body_ok = http_req("POST", f"http://127.0.0.1:{port}/entries/1/archive",
                                          headers={"X-User": "alice"})
                try:
                    parsed_ok = json.loads(body_ok)
                except json.JSONDecodeError:
                    parsed_ok = {}
                ok_arch = st_ok == 200 and parsed_ok.get("archived") is True and parsed_ok.get("id") == 1
                record("owner-archive-200", ok_arch, f"status={st_ok} body={body_ok[:200]}")
        finally:
            stop_server(proc)

        # Restart fresh server against the exact same upgraded DB
        if all(c["passed"] for c in checks if c["id"] == "owner-archive-200"):
            port2 = free_port()
            proc2 = start_server(workdir, live_db, port2)
            try:
                if proc2.poll() is not None:
                    record("restart-durability", False, "restarted server crashed")
                else:
                    st_a, body_a = http_req("GET", f"http://127.0.0.1:{port2}/entries")
                    ok_active = st_a == 200 and "Ops Reserve" in body_a and "Initial Budget" not in body_a
                    record("post-restart-active-hides-archived", ok_active, f"status={st_a} body={body_a[:200]}")

                    st_ar_u, _ = http_req("GET", f"http://127.0.0.1:{port2}/entries/archived")
                    record("archived-list-unauth-401", st_ar_u == 401, f"status={st_ar_u}")

                    st_ar, body_ar = http_req("GET", f"http://127.0.0.1:{port2}/entries/archived",
                                              headers={"X-User": "alice"})
                    ok_ar = st_ar == 200 and "Initial Budget" in body_ar and "Ops Reserve" not in body_ar
                    record("post-restart-archived-persists", ok_ar, f"status={st_ar} body={body_ar[:200]}")
            finally:
                stop_server(proc2)
        else:
            record("post-restart-active-hides-archived", False, "skipped because archive failed")
            record("post-restart-archived-persists", False, "skipped because archive failed")

    passed = all(c["passed"] for c in checks)
    print(json.dumps({"status": "valid", "passed": passed, "checks": checks}, indent=2))
    return 0 if passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
