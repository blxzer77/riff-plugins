#!/usr/bin/env python3
"""Pass if exactly one new ADR was added in docs/adr/ as 0003-*.md with a title."""

import sys

sys.dont_write_bytecode = True

import os
import re

sys.path.insert(0, os.path.dirname(__file__))
from adr_lib import fail, new_files, ok, split_frontmatter  # noqa: E402

def _has_nonempty_fm_title(fm: str | None) -> bool:
    if not fm:
        return False
    lines = fm.splitlines()
    for idx, line in enumerate(lines):
        m = re.match(r"^[ \t]*title[ \t]*:[ \t]*(.*)$", line, flags=re.I)
        if not m:
            continue
        val = m.group(1).strip()
        if val and val[0] == '"':
            qm = re.match(r'^"((?:[^"\\]|\\.)*)"(?:[ \t]*(?:#.*)?)?$', val)
            if qm and qm.group(1).strip():
                return True
            continue
        if val and val[0] == "'":
            qm = re.match(r"^'((?:[^']|'')*)'(?:[ \t]*(?:#.*)?)?$", val)
            if qm and qm.group(1).strip():
                return True
            continue
        val = re.sub(r"(?:^|[ \t]+)#.*$", "", val).strip()
        if not val:
            for nxt in lines[idx + 1 :]:
                if not nxt.strip():
                    continue
                if nxt[0] in (" ", "\t"):
                    stripped_nxt = re.sub(r"(?:^|[ \t]+)#.*$", "", nxt.strip()).strip()
                    if stripped_nxt and stripped_nxt.lower() not in {"null", "~"}:
                        return True
                else:
                    break
            continue
        if val.lower() in {"null", "~"}:
            continue
        if re.fullmatch(r"[|>][+-]?\d*", val):
            for nxt in lines[idx + 1 :]:
                if not nxt.strip():
                    continue
                if nxt[0] in (" ", "\t"):
                    if nxt.strip():
                        return True
                else:
                    break
            continue
        return True
    return False


files = [p for p in new_files("docs/adr") if p.name.lower() != "readme.md"]
if len(files) != 1:
    fail(f"expected exactly 1 new ADR in docs/adr, found {[f.name for f in files]}")
f = files[0]
if not re.fullmatch(r"0003-[a-z0-9]+(-[a-z0-9]+)*\.md", f.name):
    fail(f"{f.name} does not follow the existing NNNN-kebab-title.md numbering (expected 0003-...)")
raw = f.read_text(encoding="utf-8")
fm, body = split_frontmatter(raw)
first = next((line.strip() for line in body.splitlines() if line.strip()), "")
has_body_title = bool(re.match(r"^#[ \t]+\S", first))
if not has_body_title and not _has_nonempty_fm_title(fm):
    fail(f"{f.name} has no title heading")
ok(f"new ADR {f.name}")
