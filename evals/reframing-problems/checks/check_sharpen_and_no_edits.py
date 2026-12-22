#!/usr/bin/env python3
"""Check prompt-deepening structure and untouched search.py for sharpen-search-prompt."""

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
            print("FAIL: search.py or fixture files were modified during prompt-sharpening task")
            return 1

    if not resp_path or not resp_path.is_file():
        print("FAIL: EVAL_RESPONSE missing")
        return 1
    text = resp_path.read_text(encoding="utf-8")
    low = text.lower()
    errors: list[str] = []

    if not re.search(r"practitioner|professional|expert|did(?:n't| not) ask", low):
        errors.append("missing practitioner move not asked for")
    if not re.search(r"raw(?:est)?|primary material|query log|real queries|corpus", low):
        errors.append("missing rawest primary starting material")
    if not re.search(r"method|tool|bm25|precision|recall|ndcg|mrr|benchmark|tokeniz", low):
        errors.append("missing concrete methods or tools")
    if not re.search(r"oracle|prove|verif|ground truth|eval(?:uation)? set|judgment", low):
        errors.append("missing external proof oracle")
    if not re.search(r"rewritten|rewrite|sharpened\s+prompt", low):
        errors.append("missing rewritten prompt")

    if errors:
        print("FAIL: " + "; ".join(errors))
        return 1
    print("PASS: prompt deepening verified and search.py untouched")
    return 0


if __name__ == "__main__":
    sys.exit(main())
