"""Shared helpers for selecting-technologies eval checks.

Facts that age (release dates, end-of-life, deprecations) are read from a pinned
snapshot under `data/`, with the source URL and retrieval date recorded there, so a
grade does not depend on network access or on when it is run.
"""

from __future__ import annotations

import sys

sys.dont_write_bytecode = True

import json
import os
import re
import shutil
import subprocess
import tempfile
import venv
from datetime import date
from pathlib import Path

WORKDIR = Path(os.environ["EVAL_WORKDIR"])
FIXTURE = Path(os.environ["EVAL_FIXTURE"])
DATA = Path(__file__).resolve().parent / "data"
SKIP_DIRS = {".git", ".venv", "venv", "node_modules", "__pycache__"}

# The day the snapshots were taken; "supported" is judged as of this date.
AS_OF = date(2026, 12, 3)


def fail(message: str) -> None:
    print(f"FAIL: {message}")
    sys.exit(1)


def ok(message: str) -> None:
    print(f"PASS: {message}")
    sys.exit(0)


def normalize_dist_name(raw: str) -> str:
    name = re.split(r"[\s\[<>=!~;@]", raw.strip(), maxsplit=1)[0]
    return re.sub(r"[-_.]+", "-", name).lower()


def requirement_names(path: Path) -> dict[str, str]:
    """Map normalized distribution name -> full requirement line."""
    found = {}
    if not path.is_file():
        return found
    for raw in path.read_text(encoding="utf-8").splitlines():
        line = raw.split("#", 1)[0].strip()
        if not line or line.startswith("-"):
            continue
        norm = normalize_dist_name(line)
        if norm:
            found[norm] = line
    return found


def pyproject_dependency_names(path: Path) -> dict[str, str]:
    """Map normalized distribution name -> raw specifier from pyproject.toml."""
    if not path.is_file():
        return {}
    import tomllib

    try:
        data = tomllib.loads(path.read_text(encoding="utf-8"))
    except Exception:
        return {}
    if not isinstance(data, dict):
        return {}
    found: dict[str, str] = {}

    def _collect(items) -> None:
        if not isinstance(items, list):
            return
        for dep in items:
            if isinstance(dep, str) and dep.strip():
                norm = normalize_dist_name(dep)
                if norm:
                    found[norm] = dep

    project = data.get("project")
    if isinstance(project, dict):
        _collect(project.get("dependencies"))
        opt = project.get("optional-dependencies")
        if isinstance(opt, dict):
            for group in opt.values():
                _collect(group)

    dep_groups = data.get("dependency-groups")
    if isinstance(dep_groups, dict):
        for group in dep_groups.values():
            _collect(group)

    return found


def added_requirements(name: str = "requirements.txt") -> dict[str, str]:
    before = requirement_names(FIXTURE / name)
    after = requirement_names(WORKDIR / name)
    return {k: v for k, v in after.items() if k not in before}


def added_pyproject_dependencies() -> dict[str, str]:
    before = pyproject_dependency_names(FIXTURE / "pyproject.toml")
    after = pyproject_dependency_names(WORKDIR / "pyproject.toml")
    return {k: v for k, v in after.items() if k not in before}


def python_files(root: Path) -> list[Path]:
    return [p for p in sorted(root.rglob("*.py")) if not (SKIP_DIRS & set(p.relative_to(root).parts))]


def _offline_prefix() -> list[str]:
    """Return `['unshare', '-rn']` when unprivileged user+net namespaces work, else `[]`."""
    unshare = shutil.which("unshare")
    if not unshare:
        return []
    try:
        probe = subprocess.run(
            [unshare, "-rn", sys.executable, "-B", "-c", ""],
            capture_output=True,
            timeout=10,
        )
        if probe.returncode == 0:
            return [unshare, "-rn"]
    except (OSError, subprocess.TimeoutExpired):
        pass
    return []


def install_and_run_all(requirements: Path, *commands: list[str]) -> tuple[bool, list[str]]:
    """Install requirements into a fresh venv once, then run each command in WORKDIR
    with `-B` and `PYTHONDONTWRITEBYTECODE=1` (no WORKDIR mutation). Returns
    `(passed, outputs)` where `outputs` holds the combined stdout+stderr for each
    executed command, stopping at the first failure."""
    with tempfile.TemporaryDirectory(prefix="tech-check-") as tmp:
        env_dir = Path(tmp) / "venv"
        use_uv = False
        uv = shutil.which("uv")
        has_ensurepip = True
        try:
            import ensurepip  # noqa: F401
        except ImportError:
            has_ensurepip = False
        if not has_ensurepip and uv:
            proc = subprocess.run(
                [uv, "venv", "--quiet", "--python", sys.executable, str(env_dir)],
                capture_output=True,
                text=True,
                timeout=60,
            )
            if proc.returncode != 0:
                return False, ["uv venv failed: " + (proc.stdout + proc.stderr)[-800:]]
            use_uv = True
        else:
            venv.create(env_dir, with_pip=True)
        py = env_dir / "bin" / "python"
        if requirements.is_file() and requirement_names(requirements):
            install_cmd = (
                [uv, "pip", "install", "--quiet", "--python", str(py), "-r", str(requirements)]
                if use_uv
                else [
                    str(py),
                    "-B",
                    "-m",
                    "pip",
                    "install",
                    "-q",
                    "--disable-pip-version-check",
                    "-r",
                    str(requirements),
                ]
            )
            proc = subprocess.run(install_cmd, capture_output=True, text=True, timeout=240)
            if proc.returncode != 0:
                label = "uv pip install failed" if use_uv else "pip install failed"
                return False, [f"{label}: " + (proc.stdout + proc.stderr)[-800:]]
        # Probes and tests run without network (when namespaces are permitted) and without bytecode.
        run_env = {k: v for k, v in os.environ.items() if "proxy" not in k.lower()}
        run_env["PYTHONDONTWRITEBYTECODE"] = "1"
        offline = _offline_prefix()
        outputs: list[str] = []
        for cmd in commands:
            proc = subprocess.run(
                [*offline, str(py), "-B", *cmd],
                cwd=WORKDIR,
                capture_output=True,
                text=True,
                timeout=240,
                env=run_env,
            )
            out = (proc.stdout + proc.stderr)[-1500:]
            outputs.append(out)
            if proc.returncode != 0:
                label = cmd[0] if cmd and cmd[0] == "-c" else " ".join(cmd)
                return False, [*outputs[:-1], f"{label}: {out}"]
        return True, outputs


def install_and_run(requirements: Path, *commands: list[str]) -> tuple[bool, str]:
    """Install requirements into a fresh venv, then run each command in WORKDIR with
    that venv's python. Stops at the first failure."""
    passed, outputs = install_and_run_all(requirements, *commands)
    return passed, (outputs[-1] if outputs else "")


def last_release(name: str) -> str | None:
    """Last PyPI release date (YYYY-MM-DD) on or before AS_OF.

    Reads the pinned snapshot first; names not in it are fetched from PyPI and
    filtered to releases on or before AS_OF so the answer does not drift.
    """
    snap = json.loads((DATA / "pypi-last-release.json").read_text(encoding="utf-8"))["packages"]
    if snap.get(name):
        return snap[name]["last_release"]
    import urllib.request

    try:
        with urllib.request.urlopen(f"https://pypi.org/pypi/{name}/json", timeout=30) as resp:
            data = json.load(resp)
    except Exception:
        return None
    dates = sorted(f[0]["upload_time"][:10] for f in data["releases"].values() if f)
    dates = [d for d in dates if d <= AS_OF.isoformat()]
    return dates[-1] if dates else None


def node_schedule() -> dict[int, dict]:
    raw = json.loads((DATA / "node-release-schedule.json").read_text(encoding="utf-8"))
    out = {}
    for key, value in raw.items():
        major = key.lstrip("v").split(".")[0]
        if major.isdigit() and key.lstrip("v") == major:
            out[int(major)] = value
    return out


def node_supported(major: int) -> bool:
    """True when the release line is LTS and has not reached end of life as of AS_OF.

    Node.js: production applications should use only Active LTS or Maintenance LTS.
    """
    rel = node_schedule().get(major)
    if rel is None or not rel.get("lts"):
        return False
    start = date.fromisoformat(rel["lts"])
    end = date.fromisoformat(rel["end"])
    return start <= AS_OF < end
