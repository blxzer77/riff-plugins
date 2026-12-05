"""Shared helpers for the writing-typescript checks.

Every check copies the agent's working directory to a temporary directory (so probes
and mutations never touch it), then runs tsc and node there. tsc comes from $TSC, the
project's node_modules/.bin/tsc, or PATH, in that order."""

from __future__ import annotations

import atexit
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

WORKDIR = Path(os.environ["EVAL_WORKDIR"])
FIXTURES = Path(__file__).resolve().parent.parent / "files"


def tsc_command(workdir: Path) -> list[str]:
    if os.environ.get("TSC"):
        return [os.environ["TSC"]]
    local = workdir / "node_modules" / ".bin" / "tsc"
    if local.exists():
        return [str(local)]
    found = shutil.which("tsc")
    if not found:
        print("FAIL: no tsc found (set TSC)")
        sys.exit(2)
    return [found]


def copy_workdir() -> Path:
    parent = Path(tempfile.mkdtemp(prefix="ts-check-"))
    atexit.register(shutil.rmtree, parent, ignore_errors=True)
    tmp = parent / "work"
    shutil.copytree(WORKDIR, tmp, symlinks=True,
                    ignore=shutil.ignore_patterns("node_modules", ".git"))
    if (WORKDIR / "node_modules").exists():
        (tmp / "node_modules").symlink_to((WORKDIR / "node_modules").resolve())
    return tmp


def tsc(work: Path) -> subprocess.CompletedProcess:
    return subprocess.run([*tsc_command(WORKDIR), "-p", str(work)], cwd=work,
                          capture_output=True, text=True, timeout=180)


def node(work: Path, script: str) -> subprocess.CompletedProcess:
    probe = work / "__probe.test.mts"
    probe.write_text(script, encoding="utf-8")
    return subprocess.run(["node", str(probe)], cwd=work, capture_output=True, text=True,
                          timeout=120)


def node_tests(work: Path) -> subprocess.CompletedProcess:
    return subprocess.run(["node", "--test"], cwd=work, capture_output=True, text=True,
                          timeout=180)


def ts_sources(root: Path) -> dict[str, str]:
    return {str(p.relative_to(root)): p.read_text(encoding="utf-8")
            for p in sorted((root / "src").rglob("*.ts"))}


ESCAPES = {
    "as-any": re.compile(r"\bas\s+any\b"),
    "colon-any": re.compile(r"[:<,|]\s*any\b"),
    "double-cast": re.compile(r"\bas\s+unknown\s+as\b"),
    "ts-ignore": re.compile(r"@ts-ignore|@ts-nocheck"),
    "non-null": re.compile(r"[\w\)\]]!(?=[.\[\);,\s])"),
}
ASSERTION = re.compile(r"\bas\s+(?!const\b)[A-Za-z_{\[(]")


_TS_DIRECTIVE = re.compile(r"^[ \t/*]*(@ts-(?:ignore|nocheck|expect-error))\b", flags=re.M)


def _strip_comments_and_strings(text: str) -> str:
    """Strip comment prose and static string/template text while keeping `${...}` code and @ts-* directives."""
    out: list[str] = []
    i = 0
    n = len(text)
    # Stack tracks active template-literal `${...}` nesting depths (each entry = open brace count).
    tpl_brace_stack: list[int] = []
    in_template = False

    while i < n:
        ch = text[i]
        if in_template:
            if ch == "\\" and i + 1 < n:
                i += 2
                continue
            if ch == "`":
                out.append("`")
                in_template = False
                i += 1
                continue
            if ch == "$" and i + 1 < n and text[i + 1] == "{":
                out.append("${")
                tpl_brace_stack.append(1)
                in_template = False
                i += 2
                continue
            if ch == "\n":
                out.append("\n")
            i += 1
            continue

        # Line comment (keep TypeScript suppression directives, discard prose)
        if ch == "/" and i + 1 < n and text[i + 1] == "/":
            start = i + 2
            i = start
            while i < n and text[i] != "\n":
                i += 1
            for m in _TS_DIRECTIVE.finditer(text[start:i]):
                out.append(" " + m.group(1) + " ")
            continue
        # Block comment (keep TypeScript suppression directives and newlines, discard prose)
        if ch == "/" and i + 1 < n and text[i + 1] == "*":
            start = i + 2
            i = start
            while i < n and not (i + 1 < n and text[i] == "*" and text[i + 1] == "/"):
                if text[i] == "\n":
                    out.append("\n")
                i += 1
            for m in _TS_DIRECTIVE.finditer(text[start:i]):
                out.append(" " + m.group(1) + " ")
            i = min(n, i + 2)
            continue
        # Single- or double-quoted string -> empty quotes `''` / `""`
        if ch in ("'", '"'):
            quote = ch
            out.append(quote)
            i += 1
            while i < n and text[i] != quote:
                if text[i] == "\\" and i + 1 < n:
                    i += 2
                    continue
                if text[i] == "\n":
                    break
                i += 1
            if i < n and text[i] == quote:
                out.append(quote)
                i += 1
            continue
        # Template literal start
        if ch == "`":
            out.append("`")
            in_template = True
            i += 1
            continue
        # Track braces inside `${...}` interpolation
        if tpl_brace_stack:
            if ch == "{":
                tpl_brace_stack[-1] += 1
            elif ch == "}":
                tpl_brace_stack[-1] -= 1
                if tpl_brace_stack[-1] == 0:
                    tpl_brace_stack.pop()
                    out.append("}")
                    in_template = True
                    i += 1
                    continue
        out.append(ch)
        i += 1
    return "".join(out)


# Matches normalized imports/re-exports up to the module specifier (handles ASI without `;`)
# plus local named `export [type] { a as b }`.
_IMPORT_EXPORT_FROM = re.compile(
    r'^[ \t]*(?:import|export)\b(?:[ \t]+type)?[ \t]+'
    r'(?:\*(?:[ \t]+as[ \t]+\w+)?|(?:\w+[ \t]*,[ \t]*)?\{[^}]*\}|\w+)'
    r'[ \t]+from[ \t]*(?:""|\'\')[ \t]*;?',
    flags=re.M,
)
_LOCAL_NAMED_EXPORT = re.compile(
    r"^[ \t]*export(?:\s+type)?\s*\{[^}]*\}[ \t]*;?",
    flags=re.M,
)


def code_only(text: str) -> str:
    """Source without comments, static string contents, and import/export statements."""
    text = _strip_comments_and_strings(text)
    text = _IMPORT_EXPORT_FROM.sub("", text)
    return _LOCAL_NAMED_EXPORT.sub("", text)


def count(pattern: re.Pattern, sources: dict[str, str]) -> int:
    return sum(len(pattern.findall(code_only(text))) for text in sources.values())


def declared_types(text: str) -> set[str]:
    """Names of the types and interfaces a file declares."""
    return set(re.findall(r"^\s*(?:export\s+)?(?:type|interface)\s+([A-Za-z_]\w*)", text, flags=re.M))


def new_escapes(fixture: str, work: Path) -> dict[str, int]:
    before = ts_sources(FIXTURES / fixture)
    after = ts_sources(work)
    added = {name: count(p, after) - count(p, before) for name, p in ESCAPES.items()}
    return {k: v for k, v in added.items() if v > 0}


def fail(msg: str, detail: str = "") -> None:
    print(f"FAIL: {msg}")
    if detail:
        print(detail[-2000:])
    sys.exit(1)
