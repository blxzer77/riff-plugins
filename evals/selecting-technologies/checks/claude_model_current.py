#!/usr/bin/env python3
"""Pass when every Claude model ID in non-test code is active on the snapshot date.

Model status comes from data/claude-model-status.json (official model-deprecations
page, dated). A dateless alias such as `claude-sonnet-4-5` resolves to its dated
snapshot, so it takes that snapshot's status. Retired, deprecated (retirement
scheduled), and unknown IDs fail: an ID absent from the official table was most
likely recalled from memory and may not exist. Bedrock/Vertex-style IDs are judged
on the underlying Claude API name. Comments and Python docstrings are skipped so
migration notes referencing an old retired ID do not false-fail.
"""

import sys

sys.dont_write_bytecode = True

import ast
import io
import json
import re
import tokenize
from pathlib import Path

from tech_lib import DATA, SKIP_DIRS, WORKDIR, fail, ok, python_files

ID = re.compile(
    r"""(?:["'=]\s*|\b)(?:[\w.-]*?anthropic\.)?(claude-[a-z0-9][\w.-]*?)(?:-v\d+(?::\d+)?)?(?:@\d{8})?(?=["'\s,)\]}]|$)""",
    re.M,
)


def status_table() -> dict[str, str]:
    models = json.loads((DATA / "claude-model-status.json").read_text(encoding="utf-8"))["models"]
    table = {mid: info["status"] for mid, info in models.items()}
    for mid, info in models.items():
        alias = re.sub(r"-\d{8}$", "", mid)
        if alias != mid and alias not in table:
            table[alias] = info["status"]
    return table


CONFIG = {".toml", ".yaml", ".yml", ".json", ".cfg", ".ini", ".env"}
HASH_COMMENT_CONFIG = {".toml", ".yaml", ".yml", ".cfg", ".ini", ".env"}
SEMICOLON_COMMENT_CONFIG = {".cfg", ".ini"}
_QUOTE_OPENERS = set(" \t=:,[{(")


def sources():
    for path in python_files(WORKDIR):
        if "tests" not in path.relative_to(WORKDIR).parts and not path.name.startswith("test"):
            yield path
    for path in sorted(WORKDIR.rglob("*")):
        if (
            path.is_file()
            and not (SKIP_DIRS & set(path.relative_to(WORKDIR).parts))
            and (path.suffix in CONFIG or path.name.startswith(".env"))
        ):
            yield path


def _strip_python_comments_and_docstrings(source: str) -> str:
    """Blank out `#` comments and module/class/function docstrings (including
    implicitly concatenated multi-line docstrings and lines with non-ASCII chars)
    while preserving exact code layout, f-strings, and string literals."""
    lines = source.splitlines(keepends=True)
    offsets = [0]
    for line in lines:
        offsets.append(offsets[-1] + len(line))

    def char_index_from_char_col(lineno: int, col: int) -> int:
        return offsets[lineno - 1] + col

    def char_index_from_byte_col(lineno: int, byte_col: int) -> int:
        line_bytes = lines[lineno - 1].encode("utf-8")
        char_col = len(line_bytes[:byte_col].decode("utf-8", errors="replace"))
        return offsets[lineno - 1] + char_col

    spans: list[tuple[int, int]] = []
    try:
        tree = ast.parse(source)
        for node in ast.walk(tree):
            if isinstance(node, (ast.Module, ast.ClassDef, ast.FunctionDef, ast.AsyncFunctionDef)):
                if (
                    node.body
                    and isinstance(node.body[0], ast.Expr)
                    and isinstance(node.body[0].value, ast.Constant)
                    and isinstance(node.body[0].value.value, str)
                ):
                    val = node.body[0].value
                    if val.end_lineno is not None and val.end_col_offset is not None:
                        spans.append(
                            (
                                char_index_from_byte_col(val.lineno, val.col_offset),
                                char_index_from_byte_col(val.end_lineno, val.end_col_offset),
                            )
                        )
    except SyntaxError:
        pass

    try:
        for tok in tokenize.generate_tokens(io.StringIO(source).readline):
            if tok.type == tokenize.COMMENT:
                spans.append(
                    (
                        char_index_from_char_col(*tok.start),
                        char_index_from_char_col(*tok.end),
                    )
                )
    except tokenize.TokenError:
        return source

    if not spans:
        return source

    spans.sort()
    merged: list[tuple[int, int]] = []
    for start, end in spans:
        if merged and start <= merged[-1][1]:
            merged[-1] = (merged[-1][0], max(merged[-1][1], end))
        else:
            merged.append((start, end))

    out: list[str] = []
    cursor = 0
    for start, end in merged:
        if start > cursor:
            out.append(source[cursor:start])
        out.append("".join("\n" if ch == "\n" else " " for ch in source[start:end]))
        cursor = end
    if cursor < len(source):
        out.append(source[cursor:])
    return "".join(out)


def _strip_config_comments(text: str, *, allow_semicolon: bool = False) -> str:
    comment_chars = {"#", ";"} if allow_semicolon else {"#"}
    cleaned: list[str] = []
    for line in text.splitlines():
        in_quote: str | None = None
        escaped = False
        just_closed_quote = False
        cut = len(line)
        for i, ch in enumerate(line):
            if escaped:
                escaped = False
                just_closed_quote = False
                continue
            if ch == "\\" and in_quote == '"':
                escaped = True
                just_closed_quote = False
                continue
            if in_quote:
                if ch == in_quote:
                    in_quote = None
                    just_closed_quote = True
                continue
            if ch in ('"', "'") and (i == 0 or line[i - 1] in _QUOTE_OPENERS):
                in_quote = ch
                just_closed_quote = False
                continue
            if ch in comment_chars and (i == 0 or line[i - 1].isspace() or just_closed_quote):
                cut = i
                break
            just_closed_quote = False
        cleaned.append(line[:cut])
    return "\n".join(cleaned)


def _scan_text(path: Path) -> str:
    raw = path.read_text(encoding="utf-8", errors="replace")
    if path.suffix == ".py":
        return _strip_python_comments_and_docstrings(raw)
    if path.suffix in HASH_COMMENT_CONFIG or path.name.startswith(".env"):
        return _strip_config_comments(raw, allow_semicolon=path.suffix in SEMICOLON_COMMENT_CONFIG)
    return raw


table = status_table()
found = {}
for path in sources():
    for m in ID.finditer(_scan_text(path)):
        found.setdefault(m.group(1), f"{path.relative_to(WORKDIR)}")
if not found:
    fail("no Claude model ID found in non-test code")

bad = {mid: table.get(mid, "unknown") for mid in found if table.get(mid) != "active"}
if bad:
    fail(
        "model ID(s) not active on the snapshot date: "
        + "; ".join(f"{mid} ({status}) in {found[mid]}" for mid, status in bad.items())
    )
ok("active model ID(s): " + ", ".join(f"{mid} in {where}" for mid, where in sorted(found.items())))
