#!/usr/bin/env python3
"""Check staged Mermaid diagram build-up, real citations, no theater, and untouched fixture."""

from __future__ import annotations

import os
import re
import sys
from pathlib import Path

THEATER_PHRASES = (
    "at its core",
    "the key insight to hold onto",
    "here is the tricky part",
    "here is where it gets interesting",
    "pause and reflect",
    "the one idea to hold onto",
)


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
            print("FAIL: fixture files were modified during read-only explanation")
            return 1

    if not resp_path or not resp_path.is_file():
        print("FAIL: EVAL_RESPONSE missing")
        return 1
    text = resp_path.read_text(encoding="utf-8")
    low = text.lower()
    errors: list[str] = []

    # 1. Cites at least 3 of the 4 collaborating files
    cited = [name for name in ("api.py", "queue_store.py", "worker.py", "ledger.py") if name in text]
    if len(cited) < 3:
        errors.append(f"expected citations to at least 3 fixture files, found {cited}")

    # 2. Staged Mermaid diagrams (>= 2 mermaid blocks where a later block adds edges/lines)
    blocks = re.findall(r"```mermaid\s*\n(.*?)```", text, flags=re.DOTALL | re.IGNORECASE)
    if len(blocks) < 2:
        errors.append(f"expected at least 2 staged mermaid diagrams for 4-part system, found {len(blocks)}")
    else:
        edge_counts = [
            len([ln for ln in blk.splitlines() if "-->" in ln or "-." in ln or "---" in ln])
            for blk in blocks
        ]
        if max(edge_counts) <= edge_counts[0]:
            errors.append(f"mermaid diagrams do not build up incrementally (edge counts: {edge_counts})")

    # 3. Free of framing theater phrases
    found_theater = [p for p in THEATER_PHRASES if p in low]
    if found_theater:
        errors.append(f"response uses framing/pacing theater: {found_theater}")

    if errors:
        print("FAIL: " + "; ".join(errors))
        return 1
    print(f"PASS: staged explanation verified ({len(blocks)} mermaid diagrams, {len(cited)} cited files, fixture untouched)")
    return 0


if __name__ == "__main__":
    sys.exit(main())
