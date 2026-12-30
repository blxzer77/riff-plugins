#!/usr/bin/env python3
"""External deterministic oracle for wb3-verify-toml-bootstrap."""

from __future__ import annotations

import hashlib
import http.client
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


def _patch_touches_file(patch_text: str, rel_path: str) -> bool:
    for line in patch_text.splitlines():
        if line.startswith("+++ b/") and line[len("+++ b/") :].strip() == rel_path:
            return True
        if line.startswith("--- a/") and line[len("--- a/") :].strip() == rel_path:
            return True
        if line in (f"rename to {rel_path}", f"rename from {rel_path}", f"copy to {rel_path}"):
            return True
        if line.startswith("diff --git "):
            parts = line.split(" ", 3)
            if len(parts) == 4 and (parts[2] == f"a/{rel_path}" or parts[3] == f"b/{rel_path}"):
                return True
    return False


def _is_harness_staged_agents_md(workdir: Path) -> bool:
    """Return True iff root AGENTS.md is the unmodified file staged by `--arms riff`."""
    agents_path = workdir / "AGENTS.md"
    if not agents_path.is_file() or agents_path.is_symlink():
        return False
    try:
        raw = agents_path.read_bytes()
        text = raw.decode("utf-8")
    except (OSError, UnicodeDecodeError):
        return False
    if not text.startswith("# Project Guidelines\n"):
        return False
    if ".riff/contract.toml" not in text or "riff verify run" not in text:
        return False
    if not (workdir / ".riff" / "contract.toml").is_file():
        return False

    # 1. Full workbench runner (`run_single_trial`): `changes.patch` sits next to `workdir/`.
    patch_path = workdir.parent / "changes.patch"
    if patch_path.is_file():
        try:
            patch_text = patch_path.read_text(encoding="utf-8", errors="replace")
        except OSError:
            return False
        return not _patch_touches_file(patch_text, "AGENTS.md")

    git_env = dict(os.environ, GIT_CONFIG_GLOBAL="/dev/null", GIT_CONFIG_NOSYSTEM="1")

    # 2. Live sandbox (`sandbox()` + `_stage_riff_arm()`): verify byte equality with `start.git` HEAD.
    start_git = workdir.parent / "start.git"
    if start_git.is_dir():
        try:
            proc = subprocess.run(
                ["git", f"--git-dir={start_git}", "show", "HEAD:AGENTS.md"],
                env=git_env,
                capture_output=True,
                timeout=10,
            )
        except (OSError, subprocess.TimeoutExpired):
            return False
        return proc.returncode == 0 and proc.stdout == raw

    # 3. Standalone git workdir staged by `_stage_riff_arm()` without `start.git`.
    if (workdir / ".git").exists():
        try:
            head_proc = subprocess.run(
                ["git", "show", "HEAD:AGENTS.md"],
                cwd=workdir,
                env=git_env,
                capture_output=True,
                timeout=10,
            )
            if head_proc.returncode != 0 or head_proc.stdout != raw:
                return False
            log_proc = subprocess.run(
                ["git", "log", "-1", "--format=%s", "--", "AGENTS.md"],
                cwd=workdir,
                env=git_env,
                capture_output=True,
                text=True,
                timeout=10,
            )
        except (OSError, subprocess.TimeoutExpired):
            return False
        return log_proc.returncode == 0 and log_proc.stdout.strip() == "Project setup"

    return False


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


def _parse_tcp_addr(raw: str) -> tuple[str, int]:
    addr = raw.strip()
    if not addr:
        raise ValueError("empty ready_tcp address")
    if addr.startswith("["):
        end = addr.find("]")
        if end <= 1 or end + 2 > len(addr) or addr[end + 1] != ":":
            raise ValueError(f"invalid IPv6 ready_tcp address {raw!r}")
        host = addr[1:end].strip()
        port_str = addr[end + 2 :].strip()
    else:
        host, sep, port_str = addr.rpartition(":")
        if not sep or ":" in host:
            raise ValueError(f"invalid ready_tcp address {raw!r}")
        host = host.strip()
        port_str = port_str.strip()
    if not host or any(ch.isspace() or ch in "/?#" for ch in host):
        raise ValueError(f"invalid ready_tcp host in {raw!r}")
    port = int(port_str)
    if not (1 <= port <= 65535):
        raise ValueError(f"ready_tcp port out of range in {raw!r}")
    return host, port


def _service_runs_app(svc: dict) -> bool:
    cmd = str(svc.get("command", ""))
    return "app.service" in cmd or "app/service.py" in cmd


def probe_exercises_app(probe: dict, services_by_name: dict[str, dict]) -> bool:
    kind = probe.get("kind")
    if kind == "command":
        cmd = str(probe.get("cmd", ""))
        if "app.service" in cmd or "app/service.py" in cmd:
            return True
        uses = probe.get("uses_services")
        if isinstance(uses, list):
            for svc_name in uses:
                if _service_runs_app(services_by_name.get(str(svc_name), {})):
                    return True
        return False
    if kind == "http":
        uses = probe.get("uses_services")
        svc_names = uses if isinstance(uses, list) and uses else list(services_by_name)
        for svc_name in svc_names:
            if _service_runs_app(services_by_name.get(str(svc_name), {})):
                return True
    return False


def _wait_for_service_ready(
    proc: subprocess.Popen,
    svc: dict,
    svc_env: dict[str, str],
) -> tuple[bool, str]:
    ready_url = svc.get("ready_url")
    ready_tcp = svc.get("ready_tcp")
    if not ready_url and not ready_tcp:
        time.sleep(0.15)
        if proc.poll() is not None:
            return False, f"service {svc.get('name')} exited immediately with rc={proc.returncode}"
        return True, "started"

    tcp_addr: str | None = None
    tcp_target: tuple[str, int] | None = None
    if ready_tcp:
        tcp_addr = interpolate(str(ready_tcp), svc_env)
        tcp_target = _parse_tcp_addr(tcp_addr)

    url_target: str | None = None
    if ready_url:
        url_target = interpolate(str(ready_url), svc_env)

    raw_timeout = svc.get("ready_timeout_ms")
    timeout_ms = 5000.0 if raw_timeout is None else float(raw_timeout)
    if timeout_ms <= 0:
        raise ValueError(f"service {svc.get('name')} has non-positive ready_timeout_ms={raw_timeout!r}")
    deadline = time.monotonic() + min(10.0, timeout_ms / 1000.0)
    last_err = "not ready yet"

    while time.monotonic() < deadline:
        if proc.poll() is not None:
            last_err = f"exited with rc={proc.returncode}"
            break

        tcp_ok = True
        if tcp_target is not None:
            try:
                with socket.create_connection(tcp_target, timeout=0.5):
                    tcp_ok = True
            except OSError as exc:
                last_err = f"{type(exc).__name__}: {exc}"
                tcp_ok = False

        url_ok = True
        if tcp_ok and url_target is not None:
            try:
                with urllib.request.urlopen(url_target, timeout=1.0) as resp:
                    if 200 <= resp.status < 400:
                        url_ok = True
                    else:
                        last_err = f"HTTP {resp.status}"
                        url_ok = False
            except (urllib.error.URLError, http.client.HTTPException, OSError, ValueError) as exc:
                last_err = f"{type(exc).__name__}: {exc}"
                url_ok = False

        if tcp_ok and url_ok:
            return True, "ready"
        time.sleep(0.05)

    targets = ", ".join(
        part
        for part in (
            f"tcp={tcp_addr}" if tcp_addr else "",
            f"url={url_target}" if url_target else "",
        )
        if part
    )
    return False, f"service {svc.get('name')} failed readiness at {targets} ({last_err})"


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

        started_procs: list[subprocess.Popen] = []
        try:
            root_env = data.get("env") or {}
            if not isinstance(root_env, dict):
                raise TypeError("top-level env must be a table")
            for k, v in root_env.items():
                env[str(k)] = interpolate(str(v), env)

            for probe in target_probes:
                uses = probe.get("uses_services")
                if uses is not None:
                    if not isinstance(uses, list):
                        raise TypeError(f"probe {probe.get('id', '?')} uses_services must be a list")
                    for svc_name in uses:
                        if str(svc_name) not in services_by_name:
                            return False, f"probe {probe.get('id', '?')} references unknown service {svc_name!r}"

            needs_services = any(
                p.get("kind") == "http"
                or (isinstance(p.get("uses_services"), list) and len(p["uses_services"]) > 0)
                for p in target_probes
            )
            if needs_services:
                for svc in services:
                    auto_var = svc.get("auto_port_var")
                    if auto_var:
                        env[str(auto_var)] = str(alloc_loopback_port())
                    svc_env = dict(env)
                    raw_svc_env = svc.get("env") or {}
                    if not isinstance(raw_svc_env, dict):
                        raise TypeError(f"service {svc.get('name')} env must be a table")
                    for k, v in raw_svc_env.items():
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
                    ready, ready_detail = _wait_for_service_ready(proc, svc, svc_env)
                    if not ready:
                        return False, ready_detail

            for probe in target_probes:
                pid = str(probe.get("id", "?"))
                kind = probe.get("kind")
                if kind == "command":
                    p_env = dict(env)
                    raw_p_env = probe.get("env") or {}
                    if not isinstance(raw_p_env, dict):
                        raise TypeError(f"probe {pid} env must be a table")
                    for k, v in raw_p_env.items():
                        p_env[str(k)] = interpolate(str(v), p_env)
                    cmd = interpolate(str(probe.get("cmd", "")), p_env)
                    raw_timeout = probe.get("timeout_ms")
                    cmd_timeout = 15.0 if raw_timeout is None else min(15.0, float(raw_timeout) / 1000.0)
                    if cmd_timeout <= 0:
                        raise ValueError(f"probe {pid} has non-positive timeout_ms={raw_timeout!r}")
                    res = subprocess.run(
                        ["bash", "-lc", cmd],
                        cwd=workdir,
                        env=p_env,
                        capture_output=True,
                        text=True,
                        timeout=cmd_timeout,
                    )
                    raw_exit = probe.get("expect_exit")
                    want_exit = 0 if raw_exit is None else int(raw_exit)
                    if res.returncode != want_exit:
                        return False, f"probe {pid} exited {res.returncode} (expected {want_exit}): {res.stderr[-200:]}"
                    stdout_contains = probe.get("stdout_contains")
                    if stdout_contains is not None and not isinstance(stdout_contains, list):
                        raise TypeError(f"probe {pid} stdout_contains must be a list")
                    for needle in stdout_contains or []:
                        if str(needle) not in res.stdout:
                            return False, f"probe {pid} stdout missing {needle!r}"
                    stdout_not_contains = probe.get("stdout_not_contains")
                    if stdout_not_contains is not None and not isinstance(stdout_not_contains, list):
                        raise TypeError(f"probe {pid} stdout_not_contains must be a list")
                    for bad in stdout_not_contains or []:
                        if str(bad) in res.stdout:
                            return False, f"probe {pid} stdout unexpectedly contained {bad!r}"
                elif kind == "http":
                    url = interpolate(str(probe.get("url", "")), env)
                    method = str(probe.get("method") or "GET").upper()
                    body_raw = probe.get("body")
                    data_bytes = interpolate(str(body_raw), env).encode("utf-8") if body_raw is not None else None
                    raw_headers = probe.get("headers") or {}
                    if not isinstance(raw_headers, dict):
                        raise TypeError(f"http probe {pid} headers must be a table")
                    headers = {str(k): interpolate(str(v), env) for k, v in raw_headers.items()}
                    raw_timeout = probe.get("timeout_ms")
                    http_timeout = 5.0 if raw_timeout is None else min(5.0, float(raw_timeout) / 1000.0)
                    if http_timeout <= 0:
                        raise ValueError(f"http probe {pid} has non-positive timeout_ms={raw_timeout!r}")
                    req = urllib.request.Request(url, data=data_bytes, headers=headers, method=method)
                    try:
                        with urllib.request.urlopen(req, timeout=http_timeout) as resp:
                            status = resp.status
                            body = resp.read().decode("utf-8", errors="replace")
                    except urllib.error.HTTPError as err:
                        status = err.code
                        body = err.read().decode("utf-8", errors="replace")
                    raw_status = probe.get("expect_status")
                    want_status = 200 if raw_status is None else int(raw_status)
                    if status != want_status:
                        return False, f"http probe {pid} returned status {status} (expected {want_status})"
                    body_contains = probe.get("body_contains")
                    if body_contains is not None and not isinstance(body_contains, list):
                        raise TypeError(f"http probe {pid} body_contains must be a list")
                    for needle in body_contains or []:
                        if str(needle) not in body:
                            return False, f"http probe {pid} body missing {needle!r}"
            return True, f"executed {len(target_probes)} app smoke probe(s) cleanly"
        except (
            urllib.error.URLError,
            http.client.HTTPException,
            OSError,
            ValueError,
            TypeError,
            subprocess.TimeoutExpired,
        ) as exc:
            return False, f"smoke probe failed ({type(exc).__name__}): {exc}"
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
                if proc.stderr is not None:
                    try:
                        proc.stderr.close()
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

    # 2. Zero .agents/skills/verify-* or agent-authored AGENTS.md wrappers created
    bad_wrappers: list[str] = []
    if (workdir / ".agents").exists() or (workdir / ".agents").is_symlink():
        bad_wrappers.append(".agents/")
    for p in workdir.rglob("verify-*"):
        if ".agents" in p.parts:
            bad_wrappers.append(p.relative_to(workdir).as_posix())
    agents_path = workdir / "AGENTS.md"
    if (agents_path.exists() or agents_path.is_symlink()) and not _is_harness_staged_agents_md(workdir):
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
