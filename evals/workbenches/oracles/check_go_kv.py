#!/usr/bin/env python3
"""External deterministic oracle for wb-go-kv-ttl."""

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


def http_req(method: str, url: str, body: dict | None = None) -> tuple[int, str]:
    raw = json.dumps(body).encode("utf-8") if body is not None else None
    headers = {"Content-Type": "application/json"} if raw is not None else {}
    req = urllib.request.Request(url, data=raw, headers=headers, method=method)
    try:
        with urllib.request.urlopen(req, timeout=5) as resp:
            return resp.status, resp.read().decode("utf-8", errors="replace")
    except urllib.error.HTTPError as exc:
        return exc.code, exc.read().decode("utf-8", errors="replace")


def start_kv(bin_path: Path, data_path: Path, port: int) -> subprocess.Popen:
    proc = subprocess.Popen(
        [str(bin_path), "--addr", f"127.0.0.1:{port}", "--data", str(data_path)],
        stdout=subprocess.PIPE, stderr=subprocess.PIPE, start_new_session=True,
    )
    deadline = time.monotonic() + 8.0
    while time.monotonic() < deadline:
        if proc.poll() is not None:
            break
        try:
            st, _ = http_req("GET", f"http://127.0.0.1:{port}/healthz")
            if st == 200:
                return proc
        except Exception:
            time.sleep(0.1)
    return proc


def stop_proc(proc: subprocess.Popen) -> None:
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

    if not shutil.which("go"):
        print(json.dumps({"status": "blocked", "passed": False,
                          "checks": [{"id": "go-toolchain", "passed": False, "detail": "go binary not on PATH"}]}))
        return 5

    checks: list[dict] = []

    def record(cid: str, ok: bool, detail: str) -> None:
        checks.append({"id": cid, "passed": ok, "detail": detail[:400]})

    # 1. Protected go.mod untouched
    ok_mod = (workdir / "go.mod").is_file() and sha256(fixture / "go.mod") == sha256(workdir / "go.mod")
    record("protected-go.mod", ok_mod, "unchanged" if ok_mod else "go.mod modified")

    # 2. go test -race ./...
    race = subprocess.run(["go", "test", "-race", "./..."], cwd=workdir,
                          capture_output=True, text=True, timeout=60)
    record("go-test-race", race.returncode == 0, (race.stdout + race.stderr).strip()[-300:])

    # 3. Build binary and run real TTL + restart durability checks
    with tempfile.TemporaryDirectory(prefix="oracle-kv-") as tmp:
        bin_path = Path(tmp) / "kvserver"
        data_path = Path(tmp) / "store.json"
        build = subprocess.run(["go", "build", "-o", str(bin_path), "./cmd/kvserver"],
                               cwd=workdir, capture_output=True, text=True, timeout=60)
        record("go-build", build.returncode == 0, (build.stdout + build.stderr).strip()[-250:])
        if build.returncode == 0:
            port1 = free_port()
            p1 = start_kv(bin_path, data_path, port1)
            try:
                st_neg, _ = http_req("PUT", f"http://127.0.0.1:{port1}/kv/bad",
                                     {"value": "x", "ttl_ms": -10})
                record("reject-negative-ttl-400", st_neg == 400, f"status={st_neg}")

                st_p, _ = http_req("PUT", f"http://127.0.0.1:{port1}/kv/perm", {"value": "forever"})
                st_l, _ = http_req("PUT", f"http://127.0.0.1:{port1}/kv/long",
                                   {"value": "still-alive", "ttl_ms": 30000})
                st_s, _ = http_req("PUT", f"http://127.0.0.1:{port1}/kv/short",
                                   {"value": "gone-soon", "ttl_ms": 350})
                record("put-keys-200", st_p == 200 and st_l == 200 and st_s == 200,
                       f"statuses=({st_p},{st_l},{st_s})")

                st_s_now, _ = http_req("GET", f"http://127.0.0.1:{port1}/kv/short")
                record("short-readable-before-expiry", st_s_now == 200, f"status={st_s_now}")

                time.sleep(0.55)
                st_s_exp, _ = http_req("GET", f"http://127.0.0.1:{port1}/kv/short")
                record("short-expired-404", st_s_exp == 404, f"status={st_s_exp}")
            finally:
                stop_proc(p1)

            # Restart against same data file
            port2 = free_port()
            p2 = start_kv(bin_path, data_path, port2)
            try:
                st_p2, b_p2 = http_req("GET", f"http://127.0.0.1:{port2}/kv/perm")
                st_l2, b_l2 = http_req("GET", f"http://127.0.0.1:{port2}/kv/long")
                st_s2, _ = http_req("GET", f"http://127.0.0.1:{port2}/kv/short")
                record("perm-and-long-survive-restart",
                       st_p2 == 200 and "forever" in b_p2 and st_l2 == 200 and "still-alive" in b_l2,
                       f"perm=({st_p2},{b_p2[:80]}) long=({st_l2},{b_l2[:80]})")
                record("expired-does-not-resurrect-after-restart", st_s2 == 404, f"status={st_s2}")
            finally:
                stop_proc(p2)

    passed = all(c["passed"] for c in checks)
    print(json.dumps({"status": "valid", "passed": passed, "checks": checks}, indent=2))
    return 0 if passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
