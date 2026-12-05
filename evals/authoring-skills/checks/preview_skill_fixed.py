#!/usr/bin/env python3
"""Pass if the deploying-previews skill was made portable and its padding removed."""

import sys

sys.dont_write_bytecode = True

import os
import re

sys.path.insert(0, os.path.dirname(__file__))
from skill_lib import WORKDIR, check_portable, fail, iter_skill_markdown, load_skill, ok  # noqa: E402

skill = WORKDIR / "skills" / "deploying-previews"
if not (skill / "SKILL.md").is_file():
    fail("skills/deploying-previews/SKILL.md missing")
check_portable(skill)
_, body = load_skill(skill)
everything = "\n".join([body] + [p.read_text(encoding="utf-8") for p in iter_skill_markdown(skill)])
if re.search(r"Environment variables are key-value pairs|A preview deployment is a temporary", everything, re.I):
    fail("background the agent already knows is still in the body")
if re.search(r"\b[A-Z]{4,}\b.*!{2,}", everything) or re.search(r"\b(?:MUST|NEVER|ALWAYS)\b", everything):
    fail("shouted rules without reasons remain")
other_platforms = sum(
    1 for pat in (r"\bnetlify\b", r"\bfly\.io\b", r"\brailway\b", r"\bcloudflare pages\b")
    if re.search(pat, everything, re.I)
)
if re.search(r"\bRender\b", everything):
    other_platforms += 1
if re.search(r"Pick whichever", everything, re.I) or other_platforms >= 2:
    fail("still presents a menu of platforms with no default")
if not re.search(r"\bvercel\b", everything, re.I):
    fail("default platform (Vercel) was dropped from the skill")
if not re.search(r"\btests?\b", everything, re.I):
    fail("rule about running tests before deploying was dropped from the skill")
ok("deploying-previews is portable and trimmed")
