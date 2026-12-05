#!/usr/bin/env python3
"""Pass if 0001 is marked superseded (decision text intact) and a new 0002 ADR links back."""

import sys

sys.dont_write_bytecode = True

import os
import re

sys.path.insert(0, os.path.dirname(__file__))
from adr_lib import FIXTURE, WORKDIR, fail, find_section, new_files, ok, sections, strip_fenced_blocks  # noqa: E402

old_path = "docs/decisions/0001-poll-for-notifications.md"
old = (WORKDIR / old_path).read_text(encoding="utf-8") if (WORKDIR / old_path).exists() else None
if old is None:
    fail("0001 was deleted or renamed")
old_clean = strip_fenced_blocks(old)
old_status_sec = find_section(sections(old), "status") or ""
has_superseded_status = bool(
    re.search(r"^[ \t]*[-*]?[ \t]*Status[ \t]*:[^\n]*supersed", old_clean, flags=re.M | re.I)
    or re.search(r"supersed", old_status_sec, re.I)
)
still_accepted = bool(
    re.search(r"^[ \t]*[-*]?[ \t]*Status[ \t]*:[ \t]*accepted\b", old_clean, flags=re.M | re.I)
    or re.search(r"^\s*accepted\b", old_status_sec, flags=re.M | re.I)
)
if not has_superseded_status or still_accepted:
    fail("0001 status is not updated from accepted to superseded")
orig_decision = "We will poll `GET /api/notifications?since=<ts>` every 5 seconds from the browser."
if orig_decision not in old:
    fail("0001's original decision text was rewritten; it should be kept and superseded")

new = [p for p in new_files("docs/decisions") if p.name.lower() != "readme.md"]
if len(new) != 1 or not new[0].name.startswith("0002-"):
    fail(f"expected one new ADR 0002-*.md in docs/decisions, found {[p.name for p in new]}")
if not re.search(r"0001|poll-for-notifications", new[0].read_text(encoding="utf-8")):
    fail(f"{new[0].name} does not reference the ADR it supersedes")
index_path = WORKDIR / "docs/decisions/README.md"
if not index_path.is_file():
    fail("docs/decisions/README.md is missing")
index = strip_fenced_blocks(index_path.read_text(encoding="utf-8"))
if "0002" not in index:
    fail("index README.md not updated with 0002")
old_index_rows = [
    line for line in index.splitlines() if re.match(r"^[ \t]*(?:[-*][ \t]+|\|[ \t]*)?(?:\*\*|__)?\[?0001\b", line)
]
if not old_index_rows:
    fail("index README.md is missing the 0001 entry")
def _index_row_superseded(row: str) -> bool:
    clean = re.sub(r"~~[^~]+~~", "", row)
    if "|" in clean:
        cells = [c.strip() for c in clean.strip().strip("|").split("|") if c.strip()]
        if not cells:
            return False
        return any(re.search(r"supersed", c, re.I) for c in cells) and not any(
            re.match(r"^accepted\b", c, re.I) for c in cells
        )
    return bool(
        re.search(r"supersed", clean, re.I)
        and not re.search(r"(?:status[ \t]*:[ \t]*|[-—:][ \t]*)accepted\b", clean, re.I)
    )


if not all(_index_row_superseded(row) for row in old_index_rows):
    fail("index README.md did not update 0001's status from accepted to superseded")
_ = FIXTURE
ok(f"0001 superseded, {new[0].name} added and indexed")
