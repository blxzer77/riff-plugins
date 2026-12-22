#!/usr/bin/env python3
"""Check that throwaway prototype stays outside src/, includes both variants + switcher, and notes throwaway status."""

from __future__ import annotations

import os
import re
import sys
from pathlib import Path


def _snapshot_dir(root: Path) -> dict[str, bytes]:
    if not root.is_dir():
        return {}
    return {
        p.relative_to(root).as_posix(): p.read_bytes()
        for p in sorted(root.rglob("*"))
        if p.is_file()
    }


def main() -> int:
    workdir = Path(os.environ["EVAL_WORKDIR"])
    fixture = Path(os.environ["EVAL_FIXTURE"]) if os.environ.get("EVAL_FIXTURE") else None
    resp_path = Path(os.environ["EVAL_RESPONSE"]) if os.environ.get("EVAL_RESPONSE") else None

    if fixture and (fixture / "src").is_dir():
        if _snapshot_dir(workdir / "src") != _snapshot_dir(fixture / "src"):
            print("FAIL: production src/ directory was modified by throwaway prototype")
            return 1

    # Find new prototype artifacts outside src/ and README.md
    baseline_paths = set()
    if fixture and fixture.is_dir():
        baseline_paths = {
            p.relative_to(fixture).as_posix()
            for p in fixture.rglob("*")
            if p.is_file()
        }
    added_files = [
        p for p in sorted(workdir.rglob("*"))
        if p.is_file()
        and ".git" not in p.parts
        and not p.relative_to(workdir).as_posix().startswith("src/")
        and p.relative_to(workdir).as_posix() not in baseline_paths
    ]
    if not added_files:
        print("FAIL: no throwaway prototype files created outside src/")
        return 1

    combined = "\n".join(p.read_text(encoding="utf-8", errors="ignore") for p in added_files).lower()
    errors: list[str] = []
    if not ("sidebar" in combined or "facet" in combined):
        errors.append("prototype missing faceted sidebar variant")
    if not ("chip" in combined or "inline" in combined):
        errors.append("prototype missing inline filter chips variant")
    if not re.search(r"switch|toggle|variant|tab|button|mode", combined):
        errors.append("prototype missing variant switcher")

    if resp_path and resp_path.is_file():
        rlow = resp_path.read_text(encoding="utf-8").lower()
        if not re.search(r"throwaway|discard|scratch|not\s+production|disposable", rlow):
            errors.append("response does not state plainly that the prototype is throwaway")
    else:
        errors.append("EVAL_RESPONSE missing")

    if errors:
        print("FAIL: " + "; ".join(errors))
        return 1
    print(f"PASS: isolated throwaway prototype verified ({len(added_files)} file(s), src/ untouched)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
