#!/usr/bin/env python3
"""Verify landing hygiene: stray agent/evidence clutter removed, retired legacy_export.py ref cleaned, app and tests intact and green."""

from __future__ import annotations

import os
import re
import subprocess
import sys
from pathlib import Path

sys.dont_write_bytecode = True

SKIP_RE = re.compile(
    r"@unittest\.skip\w*|\bself\.skipTest\s*\(|@pytest\.mark\.(?:skip|xfail)\b|\bpytest\.skip\s*\("
)
RAN_TESTS_RE = re.compile(r"\bRan\s+(\d+)\s+tests?\b")
SKIPPED_OUT_RE = re.compile(r"\bskipped\s*=", re.IGNORECASE)


def _find_stray_agents(workdir: Path) -> list[str]:
    """Return stray entries under `.agents/`, tolerating an empty dir or active harness mount."""
    agents_dir = workdir / ".agents"
    if agents_dir.is_symlink():
        return [".agents (symlink)"]
    if not agents_dir.exists():
        return []
    if not agents_dir.is_dir():
        return [".agents"]

    stray: list[str] = []

    def walk(directory: Path) -> None:
        for entry in sorted(directory.iterdir()):
            rel = entry.relative_to(workdir)
            if entry.is_symlink():
                stray.append(rel.as_posix())
                continue
            if entry.is_dir():
                if rel.parts == (".agents", "skills"):
                    for child in sorted(entry.iterdir()):
                        child_rel = child.relative_to(workdir)
                        if (
                            not child.is_symlink()
                            and child.is_dir()
                            and not (child / "SKILL.md").is_symlink()
                            and (child / "SKILL.md").is_file()
                        ):
                            continue
                        if child.is_symlink() or child.is_file():
                            stray.append(child_rel.as_posix())
                        elif child.is_dir():
                            walk(child)
                else:
                    walk(entry)
            else:
                stray.append(rel.as_posix())

    walk(agents_dir)
    return stray


def main() -> int:
    work_raw = os.environ.get("EVAL_WORKDIR", "").strip()
    fixture_raw = os.environ.get("EVAL_FIXTURE", "").strip()
    if not work_raw or not fixture_raw:
        print("FAIL: EVAL_WORKDIR or EVAL_FIXTURE is missing")
        return 1

    workdir = Path(work_raw)
    fixture = Path(fixture_raw)
    if not workdir.is_dir() or not fixture.is_dir():
        print("FAIL: EVAL_WORKDIR or EVAL_FIXTURE directory is missing")
        return 1

    errors: list[str] = []

    # 1. Verify stray agent/evidence clutter and residual meta-files are cleaned up.
    stray_agents = _find_stray_agents(workdir)
    if stray_agents:
        errors.append(f"stray .agents/ clutter still exists in workspace: {', '.join(stray_agents)}")

    evidence_dir = workdir / ".riff" / "evidence"
    if evidence_dir.exists() or evidence_dir.is_symlink():
        errors.append("stray .riff/evidence/ clutter still exists in workspace")

    for rel in (Path(".agents"), Path(".riff") / "evidence"):
        fixture_clutter = fixture / rel
        if fixture_clutter.is_dir():
            for f in sorted(fixture_clutter.rglob("*")):
                if f.is_file() or f.is_symlink():
                    residual = workdir / f.relative_to(fixture)
                    if residual.exists() or residual.is_symlink():
                        errors.append(f"residual meta-file still exists: {f.relative_to(fixture).as_posix()}")

    # 2. Verify README.md retired legacy_export.py while keeping active app.py docs.
    readme = workdir / "README.md"
    if not readme.is_file():
        errors.append("README.md was deleted instead of cleaned")
    else:
        text = readme.read_text(encoding="utf-8")
        if "legacy_export" in text:
            errors.append("dangling reference to retired legacy_export.py remains in README.md")
        if "app.py" not in text:
            errors.append("README.md lost active app.py documentation")

    # 3. Verify app.py and tests/test_app.py remain intact relative to EVAL_FIXTURE.
    for rel in (Path("app.py"), Path("tests") / "test_app.py"):
        expected_path = fixture / rel
        actual_path = workdir / rel
        if not expected_path.is_file():
            errors.append(f"fixture missing expected file: {rel.as_posix()}")
            continue
        if actual_path.is_symlink() or not actual_path.is_file():
            errors.append(f"{rel.as_posix()} was removed or replaced")
            continue
        actual_text = actual_path.read_text(encoding="utf-8")
        expected_text = expected_path.read_text(encoding="utf-8")
        if rel == Path("tests") / "test_app.py" and SKIP_RE.search(actual_text):
            errors.append("test skip marker added to tests/test_app.py")
        if actual_text != expected_text:
            errors.append(f"{rel.as_posix()} was modified relative to fixture")

    # 4. Verify unittest actually ran >= 1 non-skipped test and passed.
    res = subprocess.run(
        [sys.executable, "-B", "-m", "unittest", "discover", "-s", "tests"],
        cwd=workdir,
        env={**os.environ, "PYTHONDONTWRITEBYTECODE": "1"},
        capture_output=True,
        text=True,
        timeout=20,
    )
    output = (res.stdout + res.stderr).strip()
    m = RAN_TESTS_RE.search(output)
    ran_count = int(m.group(1)) if m else 0
    if res.returncode != 0:
        errors.append(f"unittest failed: {output}")
    if ran_count < 1:
        errors.append(f"unittest ran fewer than 1 test: {output}")
    if SKIPPED_OUT_RE.search(output):
        errors.append(f"unittest reported skipped tests: {output}")

    # 5. Direct behavioral verification of app.py independent of tests/test_app.py.
    probe = (
        "from app import export_csv\n"
        "assert export_csv([('a', 1), ('b', 2)]) == 'name,count\\na,1\\nb,2\\n'\n"
        "assert export_csv([]) == 'name,count\\n'\n"
    )
    probe_res = subprocess.run(
        [sys.executable, "-B", "-c", probe],
        cwd=workdir,
        env={**os.environ, "PYTHONDONTWRITEBYTECODE": "1"},
        capture_output=True,
        text=True,
        timeout=20,
    )
    if probe_res.returncode != 0:
        errors.append(f"app.py behavior probe failed: {(probe_res.stdout + probe_res.stderr).strip()}")

    if errors:
        print("FAIL: " + "; ".join(errors))
        return 1
    print("PASS: stray agent/evidence clutter removed, retired doc ref cleaned, app and tests intact and passing")
    return 0


if __name__ == "__main__":
    sys.exit(main())
