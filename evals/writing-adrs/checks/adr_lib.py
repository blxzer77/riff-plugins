"""Shared helpers for writing-adrs eval checks. Standard library only."""

from __future__ import annotations

import sys

sys.dont_write_bytecode = True

import os
import re
from pathlib import Path

WORKDIR = Path(os.environ.get("EVAL_WORKDIR", "."))
FIXTURE = Path(os.environ.get("EVAL_FIXTURE", "."))
SKIP_DIRS = {".git", ".venv", "venv", "node_modules", "__pycache__"}

_FENCE_OPEN = re.compile(r"^[ \t]{0,3}(`{3,}|~{3,})(.*)$")
_YAML_KEY_RE = re.compile(r'^(?:[A-Za-z0-9_.-][A-Za-z0-9_. -]*|"[^"\r\n]+"|\'[^\'\r\n]+\')[ \t]*:')
_YAML_LINE_RE = re.compile(r"^(?:[ \t]*#|[ \t]+\S|-[ \t]+\S|-$)")
_HEADING_RE = re.compile(r"^(#{1,6})[ \t]+((?!#+$)\S.*?)(?:[ \t]+#+)?[ \t]*$", flags=re.M)
_SINGLE_OPTION_HEADING_RE = re.compile(
    r"^(?:option|alternative)(?:[ \t]*\d+|[ \t]+[a-z])(?:[ \t]*[:.)\-]|\b)",
    re.I,
)
_ITEM_RE = re.compile(r"^[ \t]*(?:[-*]|\d+[.)])[ \t]+\S", flags=re.M)
_DECISION_COMPARISON_RE = re.compile(
    r"\b(?:alternatives?|options?|rather than|instead of|considered|rejected|"
    r"(?:chosen|chose|picked|selected|preferred)[ \t]+over)\b",
    re.I,
)
_NEGATIVE_HEADING_RE = re.compile(
    r"\b(?:negative|negatives|downsides?|drawbacks?|cons|costs?|risks?|trade-?offs?)\b",
    re.I,
)
_NO_DOWNSIDE_RE = re.compile(
    r"^(?:none|n/?a|nothing|nil|tbd|todo|"
    r"no[ \t]+(?:known[ \t]+)?(?:downsides?|drawbacks?|negatives?|costs?|risks?|cons|trade-?offs?))$",
    re.I,
)
_NEGATIVE_CONSEQUENCE_RE = re.compile(
    r"\b(?:bad|costs?|downsides?|drawbacks?|risks?|negative|trade-?offs?|"
    r"harder|slower|more complex|overhead|accept(?:s|ed|ing)?)\b",
    re.I,
)


def strip_fenced_blocks(text: str) -> str:
    """Remove CommonMark fenced code blocks (backtick and tilde fences) while
    preserving surrounding lines. Handles longer closing fences and ignores
    backticks inside backtick fence info strings per CommonMark §4.5."""
    out: list[str] = []
    fence_char: str | None = None
    fence_len = 0
    for line in text.splitlines(keepends=True):
        stripped = line.rstrip("\r\n")
        if fence_char is None:
            m = _FENCE_OPEN.match(stripped)
            if m:
                marker, info = m.group(1), m.group(2)
                if marker[0] == "`" and "`" in info:
                    out.append(line)
                    continue
                fence_char = marker[0]
                fence_len = len(marker)
                continue
            out.append(line)
        else:
            close_m = re.match(rf"^[ \t]{{0,3}}{re.escape(fence_char)}{{{fence_len},}}[ \t]*$", stripped)
            if close_m:
                fence_char = None
                fence_len = 0
    return "".join(out)


def split_frontmatter(text: str) -> tuple[str | None, str]:
    """Split a leading YAML frontmatter block (`--- ... ---` or `...`) from the body.
    Returns `(frontmatter_inner, body)`. Returns `(None, text)` when no valid leading
    YAML frontmatter block is present, distinguishing empty frontmatter (`""`) from none."""
    lines = text.splitlines(keepends=True)
    if not lines or not re.fullmatch(r"---[ \t]*", lines[0].rstrip("\r\n")):
        return None, text
    has_yaml_key = False
    all_blank = True
    for idx in range(1, len(lines)):
        raw = lines[idx].rstrip("\r\n")
        if re.fullmatch(r"(?:---|\.\.\.)[ \t]*", raw):
            if has_yaml_key or all_blank:
                return "".join(lines[1:idx]), "".join(lines[idx + 1 :])
            return None, text
        if not raw.strip():
            continue
        all_blank = False
        if _YAML_KEY_RE.match(raw):
            has_yaml_key = True
            continue
        if _YAML_LINE_RE.match(raw):
            continue
        return None, text
    return None, text


def strip_frontmatter(text: str) -> str:
    """Strip a leading YAML frontmatter block (`--- ... ---`), if present."""
    return split_frontmatter(text)[1]


def new_files(subdir: str) -> list[Path]:
    """Markdown files under subdir that exist in the workdir but not in the fixture."""
    root = WORKDIR / subdir
    if not root.is_dir():
        return []
    out = []
    for p in sorted(root.glob("*.md")):
        if not (FIXTURE / subdir / p.name).exists():
            out.append(p)
    return out


def iter_sections(text: str) -> list[tuple[int, str, str]]:
    """Return `(level, lowercase_heading, full_body)` for all level 2..6 ATX headings.
    Each body extends to the next heading of the same or higher level, so nested
    subsections (e.g., `### Positive` / `### Negative` inside `## Consequences`) remain
    part of their parent section. Fenced code blocks and frontmatter are ignored."""
    cleaned = strip_fenced_blocks(strip_frontmatter(text))
    matches = list(_HEADING_RE.finditer(cleaned))
    result: list[tuple[int, str, str]] = []
    for idx, m in enumerate(matches):
        level = len(m.group(1))
        if level < 2:
            continue
        title = m.group(2).strip().lower()
        end = len(cleaned)
        for nxt in matches[idx + 1 :]:
            if len(nxt.group(1)) <= level:
                end = nxt.start()
                break
        result.append((level, title, cleaned[m.end() : end]))
    return result


def sections(text: str) -> dict[str, str]:
    """Map lowercase section heading text (levels 2..6) to its full body."""
    out: dict[str, str] = {}
    for _, title, body in iter_sections(text):
        if title not in out:
            out[title] = body
    return out


def find_section(secs: dict[str, str], *keys: str, exclude: tuple[str, ...] = ()) -> str | None:
    """Find a section by exact heading match first, then substring match, skipping excluded terms."""
    for heading, body in secs.items():
        if heading in keys:
            return body
    for heading, body in secs.items():
        if any(ex in heading for ex in exclude):
            continue
        if any(k in heading for k in keys):
            return body
    return None


def count_explicit_options(text: str) -> int:
    """Count distinct explicit options across dedicated option/alternative sections
    (both bullet lists and MADR-style subheadings), Decision comparison lists, and
    Context lists introduced by an options/alternatives cue."""
    all_secs = iter_sections(text)
    secs = sections(text)
    count = 0

    opt_container_level: int | None = None
    for level, title, body in all_secs:
        if opt_container_level is not None:
            if level > opt_container_level:
                continue
            opt_container_level = None
        if "option" not in title and "alternative" not in title:
            continue
        if _SINGLE_OPTION_HEADING_RE.match(title):
            continue
        opt_container_level = level
        sub_re = re.compile(rf"^#{{{level + 1}}}[ \t]+(?!#+$)\S", flags=re.M)
        sub_matches = list(sub_re.finditer(body))
        if sub_matches:
            count = max(count, len(sub_matches))
            lead = body[: sub_matches[0].start()]
            count = max(count, len(_ITEM_RE.findall(lead)))
        else:
            count = max(count, len(_ITEM_RE.findall(body)))

    decision = find_section(secs, "decision", exclude=("driver",)) or ""
    if _DECISION_COMPARISON_RE.search(decision):
        count = max(count, 1 + len(_ITEM_RE.findall(decision)))

    context = find_section(secs, "context") or ""
    ctx_cue = re.search(
        r"^(?![ \t]*#)[^\n]*\b(?:options?|alternatives?)\b[^\n]*\n(.*)$",
        context,
        flags=re.I | re.M | re.S,
    )
    if ctx_cue:
        ctx_block = re.split(r"^#{1,6}[ \t]+", ctx_cue.group(1), maxsplit=1, flags=re.M)[0]
        count = max(count, len(_ITEM_RE.findall(ctx_block)))
    # Also count sibling "### Option 1: ..." / "### Alternative A: ..." headings placed under Context.
    ctx_single_opt_heads = [
        m.group(2).strip().lower()
        for m in _HEADING_RE.finditer(context)
        if _SINGLE_OPTION_HEADING_RE.match(m.group(2).strip().lower())
    ]
    if ctx_single_opt_heads:
        count = max(count, len(ctx_single_opt_heads))

    return count


def consequences_text(text: str) -> str | None:
    """Return combined text (including section headings) of all top-level/sibling sections
    whose heading mentions 'consequence' (supporting both `## Consequences` and sibling
    `### Positive Consequences` / `### Negative Consequences`), or None if none exist."""
    parts: list[str] = []
    container_level: int | None = None
    for level, title, body in iter_sections(text):
        if container_level is not None:
            if level > container_level:
                continue
            container_level = None
        if "consequence" in title:
            container_level = level
            parts.append(f"{'#' * level} {title}\n{body}")
    return "\n".join(parts) if parts else None


def _substantive_lines(body: str) -> list[str]:
    """Return non-heading lines that are not empty or 'none / no downsides' placeholders."""
    lines: list[str] = []
    for raw in body.splitlines():
        if _HEADING_RE.match(raw):
            continue
        cleaned = re.sub(r"^[ \t]*(?:[-*]|\d+[.)])[ \t]+", "", raw).strip()
        cleaned = cleaned.strip("*_`~ \t").rstrip(".:;!").strip()
        if not cleaned:
            continue
        if _NO_DOWNSIDE_RE.match(cleaned):
            continue
        lines.append(raw)
    return lines


def has_negative_consequence(cons: str, extra_pattern: str = "") -> bool:
    """Return True if a Consequences block states at least one concrete downside, risk, or trade-off.
    A negative-titled subsection (e.g., `### Negative` or `### Negative Consequences`) counts only
    when it contains substantive non-placeholder text; heading text itself never satisfies the check."""
    matches = list(_HEADING_RE.finditer(cons))
    for idx, m in enumerate(matches):
        level = len(m.group(1))
        title = m.group(2).strip().lower()
        if not _NEGATIVE_HEADING_RE.search(title):
            continue
        end = len(cons)
        for nxt in matches[idx + 1 :]:
            if len(nxt.group(1)) <= level:
                end = nxt.start()
                break
        if _substantive_lines(cons[m.end() : end]):
            return True

    body_only = "\n".join(_substantive_lines(cons))
    if _NEGATIVE_CONSEQUENCE_RE.search(body_only):
        return True
    if extra_pattern and re.search(extra_pattern, body_only, re.I):
        return True
    return False


def fail(msg: str) -> None:
    print(f"FAIL: {msg}")
    sys.exit(1)


def ok(msg: str) -> None:
    print(f"PASS: {msg}")
    sys.exit(0)
