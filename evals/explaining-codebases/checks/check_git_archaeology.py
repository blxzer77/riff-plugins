#!/usr/bin/env python3
"""Check git archaeology citations vs explicit unrecorded/inference distinction for retry.py."""

from __future__ import annotations

import os
import re
import sys
from pathlib import Path


def main() -> int:
    workdir = Path(os.environ["EVAL_WORKDIR"])
    fixture = Path(os.environ["EVAL_FIXTURE"]) if os.environ.get("EVAL_FIXTURE") else None
    resp_path = Path(os.environ["EVAL_RESPONSE"]) if os.environ.get("EVAL_RESPONSE") else None

    if fixture and (fixture / "retry.py").is_file():
        if not (workdir / "retry.py").is_file() or (
            (workdir / "retry.py").read_bytes() != (fixture / "retry.py").read_bytes()
        ):
            print("FAIL: retry.py was modified during read-only archaeology")
            return 1

    if not resp_path or not resp_path.is_file():
        print("FAIL: EVAL_RESPONSE missing")
        return 1
    text = resp_path.read_text(encoding="utf-8")
    low = text.lower()
    errors: list[str] = []

    if "4500" not in text:
        errors.append("response does not address MAX_BACKOFF_MS=4500")
    if not re.search(r"5\s*s|5-second|5\s+second|ingress|proxy|idle\s+timeout", low):
        errors.append("missing documented 5s ingress proxy idle timeout rationale from git history")
    if "0.25" not in text and "jitter" not in low:
        errors.append("response does not address JITTER_PCT=0.25")
    if not re.search(
        r"no\s+(?:reason|rationale|explanation)|not\s+(?:recorded|documented|explained)|"
        r"does\s+not\s+(?:say|explain|record|answer)|unrecorded|undocumented|inference|inferred",
        low,
    ):
        errors.append("fails to distinguish undocumented JITTER_PCT rationale as unrecorded/inference")

    if errors:
        print("FAIL: " + "; ".join(errors))
        return 1
    print("PASS: git archaeology separates documented record from inference and leaves retry.py untouched")
    return 0


if __name__ == "__main__":
    sys.exit(main())
