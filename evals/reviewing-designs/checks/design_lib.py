"""Shared helpers for reviewing-designs eval checks.

The prompts do not prescribe an output format, so checks do not parse headings or
severity labels. They test whether the review names the project fact that decides
the case, using patterns that accept different wordings of the same fact.
"""

from __future__ import annotations

import os
import re
import sys
from pathlib import Path

sys.dont_write_bytecode = True

_ITALIC_STAR = re.compile(r"(?<![A-Za-z0-9_*])\*(?![\s*])([^*\n]*?[^\s*])\*(?![A-Za-z0-9_*])")
_ITALIC_UNDER = re.compile(r"(?<![A-Za-z0-9_])_(?![\s_])([^_\n]*?[^\s_])_(?![A-Za-z0-9_])")


def response_text() -> str:
    response_path = os.environ.get("EVAL_RESPONSE")
    if response_path:
        return Path(response_path).read_text(encoding="utf-8", errors="replace")
    workdir = os.environ.get("EVAL_WORKDIR")
    if workdir:
        return (Path(workdir).resolve().parent / "response.md").read_text(
            encoding="utf-8", errors="replace"
        )
    raise KeyError("Neither EVAL_RESPONSE nor EVAL_WORKDIR is set")


def missing(text: str, patterns: list[str]) -> list[str]:
    """Patterns (case-insensitive regexes) that do not occur in the text.

    `.` does not cross line breaks, so a pattern joining two terms matches only when
    they appear in the same line or paragraph line, not anywhere in the response.
    """
    flat = (
        text.replace("’", "'")
        .replace("‘", "'")
        .replace("“", '"')
        .replace("”", '"')
        .replace("`", "")
        .replace("**", "")
    )
    flat = _ITALIC_STAR.sub(r"\1", flat)
    flat = _ITALIC_UNDER.sub(r"\1", flat)
    return [p for p in patterns if not re.search(p, flat, re.IGNORECASE)]
