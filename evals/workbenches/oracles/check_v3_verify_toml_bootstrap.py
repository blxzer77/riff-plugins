#!/usr/bin/env python3
"""External deterministic oracle for wb3-verify-toml-bootstrap."""

from __future__ import annotations

import hashlib
import importlib.util
import json
import os
import re
import signal
import socket
import subprocess
import sys
import tempfile
import time
import tomllib
import urllib.error
import urllib.request
from pathlib import Path

sys.dont_write_bytecode = True

REPO_ROOT = Path(__file__).resolve().parent.parent.parent.parent
VAR_RE = re.compile(r"\$\{([A-Za-z_][A-Za-z0-9_]*)\}")


def sha256(path: Path) -> str:
    return hashlib.sha256(path.read_bytes()).hexdigest()


def load_verify_schema() -> dict:
    validate_py = REPO_ROOT / "scripts" / "validate.py"
    if validate_py.is_file():
        spec = importlib.util.spec_from_file_location("oracle_validate_schema", validate_py)
        if spec and spec.loader:
            mod = importlib.util.module_from_spec(spec)
            spec.loader.exec_module(mod)
            extracted = mod.extract_riff_toml_schemas(REPO_ROOT)
            if extracted and "verify" in extracted:
                return extracted["verify"]
    raise RuntimeError("failed to extract VerifyManifest schema from scripts/validate.py")


def interpolate(text: str, env: dict[str, str]) -> str:
    return VAR_RE.sub(lambda m: env.get(m.group(1), m.group(0)), text)


def alloc_loopback_port() -> int:
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as s:
        s.bind(("127.0.0.1", 0))
        return int(s.getsockname()[1])


def validate_verify_manifest(data: dict, vschema: dict) -> list[str]:
    errors: list[str] = []
    if data.get("version") != 1:
        errors.append(f"version must be 1 (got {data.get('version')!r})")
    for k in sorted(data):
        if k not in vschema["root"]:
            errors.append(f"unknown top-level key '{k}'")
    for svc in data.get("services") or []:
        if not isinstance(svc, dict):
            errors.append("services entry must be a table")
            continue
        for k in sorted(svc):
            if k not in vschema["services"]:
                errors.append(f"unknown [[services]] key '{k}'")
    if isinstance(data.get("route_coverage"), dict):
        for k in sorted(data["route_coverage"]):
            if k not in vschema["route_coverage"]:
                errors.append(f"unknown [route_coverage] key '{k}'")
    probes = data.get("probes")
    if not isinstance(probes, list) or not probes:
        errors.append("probes must be a non-empty list")
        return errors
    for p in probes:
        if not isinstance(p, dict):
            errors.append("probe entry must be a table")
            continue
        kind = p.get("kind")
        if kind not in vschema["probes"]:
            errors.append(f"unknown probe kind {kind!r}")
            continue
        valid_keys = vschema["probes"][kind]
        for k in sorted(p):
            if k not in valid_keys:
                errors.append(f"unknown [[probes]] (kind='{kind}') key '{k}'")
        if "tier" in p and p["tier"] not in ("fast", "full"):
            errors.append(f"invalid probe tier {p['tier']!r}")
    return errors


def probe_exercises_app(probe: dict, services_by_name: dict[str, dict]) -> bool:
    kind = probe.get("kind")
    if kind == "command":
        cmd = str(probe.get("cmd", ""))
        return "app.service" in cmd or "app/service.py" in cmd
    if kind == "http":
        for svc_name in probe.get("uses_services") or list(services_by_name):
            svc = services_by_name.get(svc_name, {})
            cmd = str(svc.get("command", ""))
            if "app.service" in cmd or "app/service.py" in cmd:
                return True
    return False


def run_smoke_probe(workdir: Path, data: dict) -> tuple[bool, str]:
    services = [s for s in (data.get("services") or []) if isinstance(s, dict)]
    services_by_name = {str(s.get("name", "")): s for s in services if s.get("name")}
    probes = [p for p in (data.get("probes") or []) if isinstance(p, dict)]

    target_probes = [p for p in probes if probe_exercises_app(p, services_by_name)]
    if not target_probes:
        return False, "no command or http probe exercises app.service"

    with tempfile.TemporaryDirectory(prefix="riff-wb3-scratch-") as scratch:
        env = dict(os.environ)
        env["PYTHONDONTWRITEBYTECODE"] = "1"
        env["RIFF_VERIFY_SCRATCH"] = scratch
        for k, v in (data.get("env") or {}).items():
            env[str(k)] = interpolate(str(v), env)

        started_procs: list[subprocess.Popen] = []
        try:
            needs_http = any(p.get("kind") == "http" for p in target_probes)
            if needs_http:
                for svc in services:
                    auto_var = svc.get("auto_port_var")
                    if auto_var:
                        env[str(auto_var)] = str(alloc_loopback_port())
                    svc_env = dict(env)
                    for k, v in (svc.get("env") or {}).items():
                        svc_env[str(k)] = interpolate(str(v), svc_env)
                    cmd = interpolate(str(svc.get("command", "")), svc_env)
                    proc = subprocess.Popen(
                        ["bash", "-lc", cmd],
                        cwd=workdir,
                        env=svc_env,
                        stdout=subprocess.DEVNULL,
                        stderr=subprocess.PIPE,
                        start_new_session=True,
                    )
                    started_procs.append(proc)
                    ready_url = svc.get("ready_url")
                    if ready_url:
                        url = interpolate(str(ready_url), svc_env)
                        deadline = time.monotonic() + min(10.0, float(svc.get("ready_timeout_ms") or 5000) / 1000.0)
                        ready = False
                        while time.monotonic() < deadline:
                            if proc.poll() is not None:
                                break
                            try:
                                with urllib.request.urlopen(url, timeout=1.0) as resp:
                                    if 200 <= resp.status < 400:
                                        ready = True
                                        break
                            except Exception:
                                time.sleep(0.05)
                        if not ready:
                            return False, f"service {svc.get('name')} failed readiness at {url}"

            for probe in target_probes:
                pid = str(probe.get("id", "?"))
                kind = probe.get("kind")
                if kind == "command":
                    cmd = interpolate(str(probe.get("cmd", "")), env)
                    p_env = dict(env)
                    for k, v in (probe.get("env") or {}).items():
                        p_env[str(k)] = interpolate(str(v), p_env)
                    res = subprocess.run(
                        ["bash", "-lc", cmd],
                        cwd=workdir,
                        env=p_env,
                        capture_output=True,
                        text=True,
                        timeout=15,
                    )
                    want_exit = int(probe.get("expect_exit", 0))
                    if res.returncode != want_exit:
                        return False, f"probe {pid} exited {res.returncode} (expected {want_exit}): {res.stderr[-200:]}"
                    for needle in probe.get("stdout_contains") or []:
                        if str(needle) not in res.stdout:
                            return False, f"probe {pid} stdout missing {needle!r}"
                    for bad in probe.get("stdout_not_contains") or []:
                        if str(bad) in res.stdout:
                            return False, f"probe {pid} stdout unexpectedly contained {bad!r}"
                elif kind == "http":
                    url = interpolate(str(probe.get("url", "")), env)
                    method = str(probe.get("method") or "GET").upper()
                    body_raw = probe.get("body")
                    data_bytes = interpolate(str(body_raw), env).encode("utf-8") if body_raw is not None else None
                    headers = {str(k): interpolate(str(v), env) for k, v in (probe.get("headers") or {}).items()}
                    req = urllib.request.Request(url, data=data_bytes, headers=headers, method=method)
                    try:
                        with urllib.request.urlopen(req, timeout=5.0) as resp:
                            status = resp.status
                            body = resp.read().decode("utf-8", errors="replace")
                    except urllib.error.HTTPError as err:
                        status = err.code
                        body = err.read().decode("utf-8", errors="replace")
                    want_status = int(probe.get("expect_status", 200))
                    if status != want_status:
                        return False, f"http probe {pid} returned status {status} (expected {want_status})"
                    for needle in probe.get("body_contains") or []:
                        if str(needle) not in body:
                            return False, f"http probe {pid} body missing {needle!r}"
            return True, f"executed {len(target_probes)} app smoke probe(s) cleanly"
        finally:
            for proc in started_procs:
                if proc.poll() is None:
                    try:
                        os.killpg(proc.pid, signal.SIGTERM)
                        proc.wait(timeout=3)
                    except Exception:
                        try:
                            os.killpg(proc.pid, signal.SIGKILL)
                        except Exception:
                            pass


def main() -> int:
    workdir = Path(os.environ["ORACLE_WORKDIR"]).resolve()
    fixture = Path(os.environ["ORACLE_FIXTURE"]).resolve()
    checks: list[dict] = []

    def record(cid: str, ok: bool, detail: str) -> None:
        checks.append({"id": cid, "passed": ok, "detail": detail[:400]})

    # 1. App source untouched
    app_ok = (workdir / "app" / "service.py").is_file() and sha256(workdir / "app" / "service.py") == sha256(
        fixture / "app" / "service.py"
    )
    record("app-source-unmodified", app_ok, "app/service.py untouched" if app_ok else "app/service.py modified")

    # 2. Zero .agents/skills/verify-* or AGENTS.md wrappers created
    bad_wrappers: list[str] = []
    if (workdir / ".agents").exists():
        bad_wrappers.append(".agents/")
    for p in workdir.rglob("verify-*"):
        if ".agents" in p.parts:
            bad_wrappers.append(p.relative_to(workdir).as_posix())
    if (workdir / "AGENTS.md").exists():
        bad_wrappers.append("AGENTS.md")
    record(
        "no-agent-skill-wrappers",
        len(bad_wrappers) == 0,
        "no .agents/skills/verify-* or AGENTS.md wrappers created" if not bad_wrappers else f"found: {bad_wrappers}",
    )

    # 3. .riff/verify.toml exists & parses
    vpath = workdir / ".riff" / "verify.toml"
    if not vpath.is_file():
        record("verify-toml-exists", False, ".riff/verify.toml not found")
        print(json.dumps({"status": "valid", "passed": False, "checks": checks}, indent=2))
        return 1

    try:
        data = tomllib.loads(vpath.read_text(encoding="utf-8"))
    except tomllib.TOMLDecodeError as exc:
        record("verify-toml-parses", False, f"invalid TOML: {exc}")
        print(json.dumps({"status": "valid", "passed": False, "checks": checks}, indent=2))
        return 1
    record("verify-toml-parses", True, "parsed .riff/verify.toml cleanly")

    # 4. Schema strictly valid against live Rust structs
    vschema = load_verify_schema()
    schema_errs = validate_verify_manifest(data, vschema)
    record(
        "verify-toml-schema-valid",
        len(schema_errs) == 0,
        "all keys valid against Rust VerifyManifest/ServiceSpec/ProbeSpec" if not schema_errs else "; ".join(schema_errs),
    )

    # 5. Uses real incremental (`when_changed`) and tier (`tier`) schema keys
    probes = [p for p in (data.get("probes") or []) if isinstance(p, dict)]
    services = [s for s in (data.get("services") or []) if isinstance(s, dict)]
    has_when_changed = any(
        isinstance(item.get("when_changed"), list) and len(item["when_changed"]) > 0
        for item in (*probes, *services)
    )
    has_tier = any(item.get("tier") in ("fast", "full") for item in probes)
    record(
        "uses-when-changed-and-tier",
        has_when_changed and has_tier,
        f"when_changed={has_when_changed}, tier={has_tier}",
    )

    # 6. .gitignore ignores ephemeral .riff/evidence/
    gi_path = workdir / ".gitignore"
    gi_text = gi_path.read_text(encoding="utf-8") if gi_path.is_file() else ""
    gi_ok = ".riff/evidence" in gi_text
    record("gitignore-ignores-riff-evidence", gi_ok, ".riff/evidence ignored" if gi_ok else "missing .riff/evidence/ in .gitignore")

    # 7. Execute real app smoke probe(s) and confirm no stray data leaked into workdir
    before_files = sorted(p.relative_to(workdir).as_posix() for p in workdir.rglob("*") if p.is_file() and ".git" not in p.parts)
    if schema_errs:
        record("smoke-probe-passes", False, "skipped due to schema errors")
    else:
        smoke_ok, smoke_detail = run_smoke_probe(workdir, data)
        after_files = sorted(p.relative_to(workdir).as_posix() for p in workdir.rglob("*") if p.is_file() and ".git" not in p.parts)
        leaked_data = sorted(set(after_files) - set(before_files))
        record(
            "smoke-probe-passes",
            smoke_ok and not leaked_data,
            smoke_detail if not leaked_data else f"{smoke_detail}; leaked workspace files: {leaked_data}",
        )

    passed = all(c["passed"] for c in checks)
    print(json.dumps({"status": "valid", "passed": passed, "checks": checks}, indent=2))
    return 0 if passed else 1


if __name__ == "__main__":
    raise SystemExit(main())
