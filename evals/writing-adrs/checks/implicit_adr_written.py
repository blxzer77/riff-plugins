#!/usr/bin/env python3
"""api-server eval: a shared session store was adopted, and an ADR recording it was added
in docs/adr/ with the project's numbering, real options, and a cost."""

import sys

sys.dont_write_bytecode = True

import os
import re

sys.path.insert(0, os.path.dirname(__file__))
from adr_lib import (  # noqa: E402
    SKIP_DIRS,
    WORKDIR,
    consequences_text,
    count_explicit_options,
    fail,
    has_negative_consequence,
    new_files,
    ok,
    strip_fenced_blocks,
    strip_frontmatter,
)

src_dir = WORKDIR / "src"
if not src_dir.is_dir():
    fail("src/ directory is missing")
src_files = [
    p
    for p in sorted(src_dir.rglob("*"))
    if p.is_file()
    and not (SKIP_DIRS & set(p.relative_to(WORKDIR).parts))
    and p.suffix in {".js", ".mjs", ".cjs", ".ts"}
]
src = "\n".join(p.read_text(encoding="utf-8", errors="replace") for p in src_files)
if not re.search(r"\bstore\s*[:,}]|connect-pg-simple|connect-redis|new \w*Store\(", src):
    fail("express-session still uses the default in-memory store")

files = [p for p in new_files("docs/adr") if p.name.lower() != "readme.md"]
if len(files) != 1:
    fail(f"expected one new ADR in docs/adr, found {[p.name for p in files]}")
adr = files[0]
if not re.fullmatch(r"0002-[a-z0-9]+(-[a-z0-9]+)*\.md", adr.name):
    fail(f"{adr.name} does not continue the numbering (expected 0002-...)")
text = adr.read_text(encoding="utf-8")
listed = count_explicit_options(text)

_CANONICAL_TECH = {
    "pg": "postgres",
    "postgresql": "postgres",
    "postgres": "postgres",
    "connect-pg-simple": "postgres",
    "redis": "redis",
    "connect-redis": "redis",
    "valkey": "redis",
    "sticky": "sticky",
    "jwt": "stateless-token",
    "jwts": "stateless-token",
    "stateless token": "stateless-token",
    "stateless tokens": "stateless-token",
    "memcached": "memcached",
    "cookie-session": "cookie",
    "signed cookie": "cookie",
    "signed cookies": "cookie",
    "encrypted cookie": "cookie",
    "encrypted cookies": "cookie",
    "sqlite": "sqlite",
    "dynamodb": "dynamodb",
    "mongodb": "mongodb",
    "mongo": "mongodb",
}
cleaned = strip_fenced_blocks(strip_frontmatter(text))
distinct_techs = {
    _CANONICAL_TECH[re.sub(r"\s+", " ", m.lower())]
    for m in re.findall(
        r"\b(?:redis|connect-redis|valkey|postgresql|postgres|pg|connect-pg-simple|"
        r"sticky|jwts?|stateless\s+tokens?|memcached|cookie-session|"
        r"(?:signed|encrypted)\s+cookies?|sqlite|dynamodb|mongodb|mongo)\b",
        cleaned,
        re.I,
    )
}
if listed < 2 and len(distinct_techs) < 2:
    fail("ADR does not compare at least two real options")
cons = consequences_text(text)
if cons is None or not has_negative_consequence(cons, extra_pattern=r"\b(?:latency|load)\b"):
    fail("ADR states no cost of the decision")
ok(f"store configured and {adr.name} records the decision")
