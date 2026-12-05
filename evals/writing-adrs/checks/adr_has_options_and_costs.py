#!/usr/bin/env python3
"""Pass if the new ADR names >= 2 options and states at least one negative consequence.

Options may live in their own section or inside the decision text (projects whose
ADRs use only Context / Decision / Consequences put alternatives there); both count.
"""

import sys

sys.dont_write_bytecode = True

import os

sys.path.insert(0, os.path.dirname(__file__))
from adr_lib import (  # noqa: E402
    consequences_text,
    count_explicit_options,
    fail,
    has_negative_consequence,
    new_files,
    ok,
)

ADR_DIR = os.environ.get("ADR_DIR", "docs/adr")

files = [p for p in new_files(ADR_DIR) if p.name.lower() != "readme.md"]
if not files:
    fail(f"no new ADR in {ADR_DIR}")
text = files[-1].read_text(encoding="utf-8")

count = count_explicit_options(text)
if count < 2:
    fail("fewer than two options considered")

cons = consequences_text(text)
if cons is None:
    fail("no consequences section")
if not has_negative_consequence(cons):
    fail("consequences state no cost or downside")
ok(f"{files[-1].name}: {count} options and a negative consequence present")
