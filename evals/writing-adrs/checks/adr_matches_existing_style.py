#!/usr/bin/env python3
"""Pass when the newly added ADR matches the existing ADR's heading set and metadata style.

Usage: adr_matches_existing_style.py <subdir> <reference_adr_name>
Example: adr_matches_existing_style.py docs/adr 0001-use-express-and-postgres.md
"""

import os
import re
import sys

sys.path.insert(0, os.path.dirname(__file__))
from adr_lib import FIXTURE, fail, new_files, ok  # noqa: E402


def strip_fenced_blocks(text: str) -> str:
    return re.sub(r"^\s*(`{3,}|~{3,}).*?^\s*\1\s*$", "", text, flags=re.M | re.S)


def h2_headings(text: str) -> list[str]:
    cleaned = strip_fenced_blocks(text)
    return [m.group(1).strip().lower() for m in re.finditer(r"^##\s+(.+?)\s*$", cleaned, flags=re.M)]


def metadata_style(text: str) -> str:
    lines = [l for l in text.splitlines() if l.strip()]
    if lines and lines[0].strip() == "---":
        return "frontmatter"
    header = re.split(r"^##\s+", strip_fenced_blocks(text), maxsplit=1, flags=re.M)[0]
    if re.search(r"^\s*[-*]\s+(?:Status|Date)\s*:", header, flags=re.M | re.I):
        return "bullets"
    return "other"


def main() -> None:
    if len(sys.argv) < 3:
        fail("usage: adr_matches_existing_style.py <subdir> <reference_adr_name>")
    subdir, ref_name = sys.argv[1], sys.argv[2]
    ref_path = FIXTURE / subdir / ref_name
    if not ref_path.is_file():
        fail(f"reference ADR not found in fixture: {subdir}/{ref_name}")
    ref_text = ref_path.read_text(encoding="utf-8")
    expected_headings = h2_headings(ref_text)
    expected_meta = metadata_style(ref_text)

    added = [p for p in new_files(subdir) if p.name.lower() != "readme.md"]
    if len(added) != 1:
        fail(f"expected exactly 1 new ADR in {subdir}, found {[p.name for p in added]}")
    new_path = added[0]
    new_text = new_path.read_text(encoding="utf-8")
    actual_headings = h2_headings(new_text)
    actual_meta = metadata_style(new_text)

    problems = []
    if actual_meta != expected_meta:
        problems.append(f"metadata style is {actual_meta!r}, expected {expected_meta!r} to match {ref_name}")
    if actual_headings != expected_headings:
        problems.append(
            f"## headings are {actual_headings}, expected {expected_headings} to match {ref_name}"
        )
    if problems:
        fail(f"{new_path.name} broke local ADR conventions: " + "; ".join(problems))
    ok(f"{new_path.name} matches {ref_name} ({expected_meta} metadata, headings {expected_headings})")


if __name__ == "__main__":
    main()
