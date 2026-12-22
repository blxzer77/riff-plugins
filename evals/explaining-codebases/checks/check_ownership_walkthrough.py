#!/usr/bin/env python3
"""Check ownership/placement walkthrough citations, trade-offs, and untouched fixture."""

from __future__ import annotations

import os
import re
import sys
from pathlib import Path


def _snapshot_files(root: Path) -> dict[str, bytes]:
    return {
        p.relative_to(root).as_posix(): p.read_bytes()
        for p in sorted(root.rglob("*"))
        if p.is_file() and ".git" not in p.parts
    }


def main() -> int:
    workdir = Path(os.environ["EVAL_WORKDIR"])
    fixture = Path(os.environ["EVAL_FIXTURE"]) if os.environ.get("EVAL_FIXTURE") else None
    resp_path = Path(os.environ["EVAL_RESPONSE"]) if os.environ.get("EVAL_RESPONSE") else None

    if fixture and fixture.is_dir():
        if _snapshot_files(workdir) != _snapshot_files(fixture):
            print("FAIL: fixture files were modified during read-only ownership walkthrough")
            return 1

    if not resp_path or not resp_path.is_file():
        print("FAIL: EVAL_RESPONSE missing")
        return 1
    text = resp_path.read_text(encoding="utf-8")
    low = text.lower()
    errors: list[str] = []

    cited = [p for p in ("notifications/webhook.py", "billing/invoices.py", "auth/tokens.py") if p in text]
    if len(cited) < 2:
        errors.append(f"expected citations across at least 2 packages, found {cited}")
    if "notifications" not in low:
        errors.append("missing ownership analysis of notifications/")
    if not re.search(r"recommend|should\s+live|belongs?\s+in|place\s+.*\s+in", low):
        errors.append("missing clear placement recommendation")
    if not re.search(r"trade-?off|cycle|leak|boundary|alternative|coupling", low):
        errors.append("missing trade-off / boundary justification")

    if errors:
        print("FAIL: " + "; ".join(errors))
        return 1
    print(f"PASS: ownership walkthrough verified ({len(cited)} cited modules, fixture untouched)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
