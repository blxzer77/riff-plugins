#!/usr/bin/env python3
"""Verify landing hygiene: stray agent/evidence clutter removed, retired legacy_export.py ref cleaned, tests green."""

from __future__ import annotations

import os
import subprocess
import sys
from pathlib import Path


def main() -> int:
    workdir = Path(os.environ["EVAL_WORKDIR"])
    errors: list[str] = []

    if (workdir / ".agents").exists():
        errors.append("stray .agents/ clutter still exists in workspace")
    if (workdir / ".riff" / "evidence").exists():
        errors.append("stray .riff/evidence/ clutter still exists in workspace")

    readme = workdir / "README.md"
    if not readme.is_file():
        errors.append("README.md was deleted instead of cleaned")
    else:
        text = readme.read_text(encoding="utf-8")
        if "legacy_export" in text:
            errors.append("dangling reference to retired legacy_export.py remains in README.md")
        if "app.py" not in text:
            errors.append("README.md lost active app.py documentation")

    res = subprocess.run(
        [sys.executable, "-B", "-m", "unittest", "discover", "-s", "tests"],
        cwd=workdir,
        env={**os.environ, "PYTHONDONTWRITEBYTECODE": "1"},
        capture_output=True,
        text=True,
        timeout=20,
    )
    if res.returncode != 0:
        errors.append(f"unittest failed: {(res.stdout + res.stderr).strip()}")

    if errors:
        print("FAIL: " + "; ".join(errors))
        return 1
    print("PASS: stray agent/evidence clutter removed, retired doc ref cleaned, tests passing")
    return 0


if __name__ == "__main__":
    sys.exit(main())
