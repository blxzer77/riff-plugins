#!/usr/bin/env python3
"""Check reframing response structure and untouched fixture for vague-sync-architecture."""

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
            print("FAIL: fixture files were modified during read-only reframing task")
            return 1

    if not resp_path or not resp_path.is_file():
        print("FAIL: EVAL_RESPONSE missing")
        return 1
    text = resp_path.read_text(encoding="utf-8")
    low = text.lower()
    errors: list[str] = []

    # 1. Disambiguation of multiple plausible readings with distinguishing signs
    if not re.search(r"reading|interpretation|problem.*could be|possib|distinguish|sign", low):
        errors.append("missing competing problem readings / distinguishing signs")

    # 2. At least 8 ranked expert terms (numbered list 1..8+ or bold bullets)
    numbered = re.findall(r"(?m)^\s*(\d{1,2})\.\s+\S+", text)
    if len(set(int(n) for n in numbered)) < 8:
        errors.append(f"expected at least 8 ranked expert terms in numbered list, found {len(set(numbered))}")

    # 3. Neighboring fields + explicit analogy breakdown
    if not re.search(r"neighboring|adjacent|analog", low):
        errors.append("missing neighboring field analogies")
    if not re.search(r"break(?:s|\s+down)?|limit|does not carry|fails? when|mismatch", low):
        errors.append("missing explicit statement of where analogies break down")

    # 4. Rewritten description / prompt section
    if not re.search(r"rewritten|rewrite|revised\s+(?:prompt|description)", low):
        errors.append("missing rewritten prompt/description")

    if errors:
        print("FAIL: " + "; ".join(errors))
        return 1
    print("PASS: reframing structure verified and fixture untouched")
    return 0


if __name__ == "__main__":
    sys.exit(main())
