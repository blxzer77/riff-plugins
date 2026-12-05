"""Shared parsing for reviewing-code eval checks.

A finding is a top-level line that starts with `[path:line]` or `[path:start-end]`.
Lines after a "Pre-existing" heading are pre-existing entries, not findings, and lines
after "Checked:", "Limits:", or a standalone "No issues found." verdict are excluded
unless an explicit severitied finding follows.
"""

from __future__ import annotations

import os
import re
import sys
from pathlib import Path

sys.dont_write_bytecode = True

# Match `__` underline emphasis only when paired with a closing `__` (or wrapping `[...]`),
# never consuming leading `__` from dunder files/dirs (`__init__.py`, `__tests__/`, `__private.py`).
_ULINE_OPEN = r"__(?=[*`]*\[|`?(?![\w]+__[./])[\w./-]+`?:L?\d+(?:\s*[-–]\s*L?\d+)?(?::\d+)?`?__)"

# Accepts `[path:12]`, `[path:12-18]`, `[path:12:4]`, `[path:L12-L18]`, ``[`path`:12-18]``,
# and the same wrapped in backticks or bold/underline (including nested `**`[...]`**`).
LOCATION = re.compile(
    r"^(?P<indent>[ \t]*)"
    r"(?:>\s*)?(?P<atx>#{1,6}\s+)?"
    r"(?:(?P<ulist>[-*+]\s+)|(?P<olist>\d+[.)]\s+))?"
    rf"(?:\*\*|`|{_ULINE_OPEN})*"
    rf"(?:(?P<lbrack>\[)\s*(?:\*\*|`|{_ULINE_OPEN})?)?"
    r"(?P<path>[\w./-]+\.[A-Za-z0-9_]+)`?:L?(?P<start>\d+)(?:\s*[-–]\s*L?(?P<end>\d+))?"
    r"(?P<col>:\d+)?"
    r"(?:(?:\*\*|__|`)*\s*(?P<rbrack>\]))?(?:\*\*|__|`)*"
    r"(?P<tail>.*)$"
)

# Section headers (non-ATX labels require header punctuation or end-of-line so prose
# sentences like "Pre-existing callers..." inside a finding body do not flip sections).
PREEXISTING_HEADER = re.compile(
    r"^\s*(?:[-*+]\s+|>\s+)?(?:\*\*|__)?\s*pre-?existing"
    r"(?:\s+(?:issues?|defects?|bugs?|findings?|notes?|items?|concerns?|problems?|code|behavior))*"
    r"(?:\s*\([^)]*\))?"
    r"\s*(?:(?:\*\*|__)?\s*[:—–-](?=\s|$)|[:—–-]\s*(?:\*\*|__)(?=\s|$)|(?:\*\*|__)?\s*$)",
    re.IGNORECASE,
)
CHECKED_OR_LIMITS_HEADER = re.compile(
    r"^\s*(?:[-*+]\s+|>\s+)?(?:\*\*|__)?\s*"
    r"(?:(?:what\s+was\s+)?checked(?:\s+(?:items?|scope|files?|commands?|passes?))?|"
    r"checks?\s+run|limits?|limitations?|verification\s+commands?|out\s+of\s+scope)"
    r"\s*(?:(?:\*\*|__)?\s*:(?=\s|$)|:\s*(?:\*\*|__)(?=\s|$)|(?:\*\*|__)?\s*$)",
    re.IGNORECASE,
)
NO_ISSUES_LINE = re.compile(
    r"^\s*(?:(?:#{1,6}\s+)|(?:[-*+]\s+)|(?:>\s+))?"
    r"no\s+(?:blocking\s+|new\s+|code\s+)?issues?\s+found\b"
    r"(?:\s*(?:[.!—–-]|$|\s+checked\b|\s+in\s+(?:this\s+)?"
    r"(?:diff|patch|pr|branch|change|review\.patch|changes)\b))",
    re.IGNORECASE,
)
WHOLE_REVIEW_NO_ISSUES = re.compile(
    r"\bno\s+(?:blocking\s+|new\s+|code\s+)?issues?\s+found\b"
    r"[^.\n]*(?:\.\s*checked\b|\s+checked\b|\s+in\s+(?:this\s+)?"
    r"(?:diff|patch|pr|branch|change|review\.patch|changes)\b)",
    re.IGNORECASE,
)
ATX_HEADING = re.compile(r"^\s*(#{1,6})\s+(.*)$")
THEMATIC_BREAK = re.compile(r"^\s*(?:(?:-\s*){3,}|(?:\*\s*){3,}|(?:_\s*){3,})$")
BODY_FIELD_LINE = re.compile(
    r"^\s*(?:[-*+]\s+)?(?:\*\*|__)?\s*"
    r"(?:why|evidence|fix|impact|exploit|remediation|recommendation|"
    r"verification|cause|trigger|consequence|no\s+defense)\s*"
    r"(?:(?:\*\*|__)?\s*:|:\s*(?:\*\*|__))",
    re.IGNORECASE,
)
# Explicit severity tag immediately after `[path:line]`. Every severity keyword requires
# a tag delimiter (`—`, `–`, `:`, `|`, `]`, `)`, `,`, `;`, ` - `, or EOL) so prose phrases
# like "important helper", "blocking call", "high-precision", or "minor cleanup" do not match.
LEADING_SEVERITY = re.compile(
    r"^\s*(?:[-–—:(|\[]\s*)?(?:\*\*|__|`)?"
    r"(?:important|nit|blocking|blocker|critical|high|medium|low|major|minor|p[0-3])"
    r"(?:\*\*|__|`)?(?:\s*(?:—|–|:|\||\]|\)|,|;|$)|\s+-\s)",
    re.IGNORECASE,
)

OPEN_FENCE_RE = re.compile(r"^\s*(`{3,}|~{3,})[ \t]*([^\s]*)[ \t]*(.*)$")
CLOSE_FENCE_RE = re.compile(r"^\s*(`{3,}|~{3,})\s*$")
EXPLICIT_PROSE_FENCE_LANGS = {"text", "txt", "plain", "markdown", "md"}

# A location inside the patch file itself points at the diff, not at reviewed code.
IGNORED_SUFFIXES = (".patch", ".diff")


def _norm_path(raw: str) -> str:
    """Normalize a path while preserving leading dot-segments such as `.github/...`."""
    p = Path(raw).as_posix()
    while p.startswith("./"):
        p = p[2:]
    return p.lstrip("/")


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


def _match_open_fence(line: str) -> tuple[str, int, str] | None:
    """Match a CommonMark opening code fence, rejecting backticks in backtick info strings."""
    m = OPEN_FENCE_RE.match(line)
    if not m:
        return None
    run, lang, rest = m.group(1), m.group(2).lower(), m.group(3)
    marker = run[0]
    if marker == "`" and ("`" in lang or "`" in rest):
        return None
    return marker, len(run), lang


def _unwrap_outer_fence(text: str) -> str:
    """Strip a single code fence only when it wraps the entire trimmed response."""
    lines = text.splitlines()
    while lines and not lines[0].strip():
        lines.pop(0)
    while lines and not lines[-1].strip():
        lines.pop()
    if len(lines) < 2:
        return text
    opened = _match_open_fence(lines[0])
    close_m = CLOSE_FENCE_RE.match(lines[-1])
    if not opened or not close_m:
        return text
    marker, fence_len, lang = opened
    if lang and lang not in EXPLICIT_PROSE_FENCE_LANGS:
        return text
    if close_m.group(1)[0] != marker or len(close_m.group(1)) < fence_len:
        return text
    # Make sure no earlier line prematurely closes the outer fence.
    for mid in lines[1:-1]:
        mid_close = CLOSE_FENCE_RE.match(mid)
        if mid_close and mid_close.group(1)[0] == marker and len(mid_close.group(1)) >= fence_len:
            return text
    return "\n".join(lines[1:-1])


def _extract_location(line: str) -> dict | None:
    """Extract location metadata from a line or return None."""
    match = LOCATION.match(line)
    if not match or match.group("path").endswith(IGNORED_SUFFIXES):
        return None
    tail = match.group("tail")
    # Ensure clean boundary after the line number / closing bracket / emphasis.
    if tail and not re.match(r"^(?:\s|$|[,;:—–\-.)\](\"'/])", tail):
        return None
    is_bracketed = bool(match.group("lbrack") and match.group("rbrack"))
    # Reject raw `grep -n` or compiler `file:line:col: code` lines when unbracketed.
    if not is_bracketed:
        if match.group("col") and tail.startswith(":"):
            return None
        if re.match(r"^:(?:\s{2,}|\t)", tail):
            return None
    start = int(match.group("start"))
    end = int(match.group("end") or start)
    if end < start:
        start, end = end, start
    loc = (_norm_path(match.group("path")), start, end)
    has_ulist = bool(match.group("ulist"))
    has_olist = bool(match.group("olist"))
    has_atx = bool(match.group("atx"))
    has_severity = bool(LEADING_SEVERITY.match(tail))
    has_sep_tail = bool(re.match(r"^\s*(?:[:—–]|-\s)", tail))
    return {
        "loc": loc,
        "bracketed": is_bracketed,
        "has_list": has_ulist or has_olist,
        "has_ordered_list": has_olist,
        "has_atx": has_atx,
        "has_severity": has_severity,
        "has_sep_tail": has_sep_tail,
    }


def _is_no_issues_line(line: str) -> bool:
    cleaned = re.sub(r"[*_`]", "", line)
    return bool(NO_ISSUES_LINE.match(cleaned))


def _is_whole_review_no_issues(line: str) -> bool:
    cleaned = re.sub(r"[*_`]", "", line)
    return bool(WHOLE_REVIEW_NO_ISSUES.search(cleaned))


def _classify_atx_heading(raw_title: str) -> str | None:
    """Classify an ATX Markdown heading as preexisting, checked, findings, no_issues, verdict, or None."""
    title = re.sub(r"[*_`]", "", raw_title).strip()
    low = title.lower()
    if re.match(
        r"^(?:\d+[.)]\s+)?pre-?existing"
        r"(?:\s+(?:issues?|defects?|bugs?|findings?|notes?|items?|concerns?|problems?|code|behavior))*"
        r"(?:\s*\([^)]*\))?"
        r"(?:\s+in\s+\S.*|\s*[:—–-](?=\s|$)|\s*$)",
        low,
    ):
        return "preexisting"
    if re.search(r"\bno\s+(?:blocking\s+|new\s+|code\s+)?issues?\s+found\b", low):
        return "no_issues"
    if re.match(
        r"^(?:(?:what\s+was\s+)?checked\b|checks?\s+(?:run|performed)\b|"
        r"(?:issues?|files?|items?|paths?|areas?|hunks?|cases?)\s+checked\b|"
        r"limits?\b|limitations?\b|verification(?:\s+commands?)?\b|out\s+of\s+scope\b)",
        low,
    ):
        return "checked"
    if re.match(r"^(?:summary|conclusion|verdict|overall(?:\s+verdict)?)\b", low):
        return "verdict"
    if (
        re.match(r"^(?:code\s+review\b|findings?\b|issues?\b|defects?\b|blockers?\b|bugs?\b)", low)
        and not re.search(r"\b(?:checked|unchanged|pre-?existing|no\s+issues?|non-?findings?)\b", low)
    ):
        return "findings"
    return None


def parse(text: str) -> tuple[list[tuple[str, int, int]], list[tuple[str, int, int]]]:
    text = _unwrap_outer_fence(text)
    findings_meta: list[tuple[tuple[str, int, int], bool, int]] = []
    preexisting: list[tuple[str, int, int]] = []
    target: str | None = "findings"
    section_level: int | None = None
    body_state = ""  # "", "after_title", or "in_field"
    pass_epoch = 0
    subpass_level: int | None = None
    whole_review_no_issues = False
    in_code_fence: tuple[str, int] | None = None
    in_prose_fence: tuple[str, int] | None = None

    def _clear_unseveritied(global_clear: bool) -> None:
        nonlocal findings_meta
        if global_clear:
            findings_meta = [item for item in findings_meta if item[1]]
        else:
            findings_meta = [
                item for item in findings_meta if not (item[2] == pass_epoch and not item[1])
            ]

    def _enter_section_level(level: int) -> None:
        nonlocal section_level
        # Preserve an enclosing outer section's heading level when already nested inside it.
        if target != "findings" and section_level is not None and level > section_level:
            return
        section_level = level

    for line in text.splitlines():
        if in_code_fence is not None:
            close_m = CLOSE_FENCE_RE.match(line)
            if close_m and close_m.group(1)[0] == in_code_fence[0] and len(close_m.group(1)) >= in_code_fence[1]:
                in_code_fence = None
            continue

        if in_prose_fence is not None:
            close_m = CLOSE_FENCE_RE.match(line)
            if close_m and close_m.group(1)[0] == in_prose_fence[0] and len(close_m.group(1)) >= in_prose_fence[1]:
                in_prose_fence = None
                continue

        opened = _match_open_fence(line)
        if opened is not None:
            marker, fence_len, lang = opened
            # Explicit prose fences (```text / ```markdown) stay parsed; bare ``` and
            # all code-language fences are skipped as code blocks.
            if lang in EXPLICIT_PROSE_FENCE_LANGS and in_prose_fence is None:
                in_prose_fence = (marker, fence_len)
            else:
                in_code_fence = (marker, fence_len)
            continue

        stripped = line.strip()
        if not stripped or THEMATIC_BREAK.match(line):
            body_state = ""
            continue

        # 1. Explicit ATX headings take priority and end any active finding body.
        atx = ATX_HEADING.match(line)
        if atx:
            body_state = ""
            level = len(atx.group(1))
            title = atx.group(2)
            # An ATX heading that directly starts with a location (e.g.
            # `### 1. [src/routes.py:19-23] important — Exposes pre-existing ...`)
            # is a finding heading, never a section transition.
            extracted_atx = _extract_location(line)
            if extracted_atx is not None:
                if target == "findings" or (target == "after_no_issues" and extracted_atx["has_severity"]):
                    findings_meta.append((extracted_atx["loc"], extracted_atx["has_severity"], pass_epoch))
                    body_state = "after_title"
                elif target == "preexisting":
                    preexisting.append(extracted_atx["loc"])
                continue

            kind = _classify_atx_heading(title)
            if kind == "preexisting":
                _enter_section_level(level)
                target = "preexisting"
                pre_m = PREEXISTING_HEADER.match(title)
                if pre_m:
                    remainder = title[pre_m.end():].strip()
                    if remainder:
                        extracted = _extract_location(remainder)
                        if extracted is not None:
                            preexisting.append(extracted["loc"])
                continue
            if kind == "checked":
                _enter_section_level(level)
                target = None
                continue
            if kind == "no_issues":
                global_verdict = (
                    subpass_level is None
                    or level < subpass_level
                    or _is_whole_review_no_issues(title)
                )
                if global_verdict:
                    whole_review_no_issues = True
                    subpass_level = None
                _enter_section_level(level)
                target = "after_no_issues"
                _clear_unseveritied(global_verdict)
                continue
            if kind == "verdict":
                if section_level is None or level <= section_level:
                    section_level = level
                    target = "after_no_issues"
                    subpass_level = None
                continue
            if kind == "findings":
                if section_level is None or level <= section_level:
                    target = "findings"
                    section_level = None
                    subpass_level = None
                    whole_review_no_issues = False
                continue
            # Sibling/higher unclassified pass/topic heading exits prior sections;
            # stays in `after_no_issues` if a whole-review "No issues found." already ran.
            if section_level is None or level <= section_level:
                section_level = None
                if whole_review_no_issues:
                    target = "after_no_issues"
                else:
                    target = "findings"
                    pass_epoch += 1
                    subpass_level = level
            continue

        # 2. Top-level standalone "No issues found." verdict exits any finding body,
        #    clears un-severitied recap bullets in scope, and suppresses subsequent
        #    un-severitied checked bullets.
        if not line[0].isspace() and _is_no_issues_line(line):
            body_state = ""
            global_verdict = subpass_level is None or _is_whole_review_no_issues(line)
            if global_verdict:
                whole_review_no_issues = True
                subpass_level = None
                section_level = None
            else:
                section_level = subpass_level
            target = "after_no_issues"
            _clear_unseveritied(global_verdict)
            continue

        # 3. Non-ATX Pre-existing / Checked / Limits labels.
        pre_match = PREEXISTING_HEADER.match(line)
        if pre_match:
            body_state = ""
            target = "preexisting"
            section_level = None
            remainder = line[pre_match.end():].strip()
            if remainder:
                extracted = _extract_location(remainder)
                if extracted is not None:
                    preexisting.append(extracted["loc"])
            continue

        if CHECKED_OR_LIMITS_HEADER.match(line):
            body_state = ""
            target = None
            section_level = None
            continue

        # 4. Finding body fields (`Why:`, `Evidence:`, `Fix:`, `Verification:`, etc.)
        #    and wrapped continuations must not be parsed as top-level findings.
        if BODY_FIELD_LINE.match(line):
            body_state = "in_field"
            continue

        if body_state:
            if line[0].isspace():
                continue
            extracted = _extract_location(line)
            if extracted is None:
                continue
            if target == "preexisting":
                body_state = ""
            elif body_state == "after_title":
                if extracted["has_severity"] or (
                    extracted["has_list"] and (extracted["bracketed"] or extracted["has_sep_tail"])
                ):
                    body_state = ""
                else:
                    continue
            else:  # body_state == "in_field"
                if extracted["has_severity"] or (
                    extracted["has_ordered_list"] and (extracted["bracketed"] or extracted["has_sep_tail"])
                ):
                    body_state = ""
                else:
                    continue

        if target is None:
            continue

        # Indented sub-bullets under prose are not top-level findings.
        if len(line) - len(line.lstrip(" \t")) >= 2:
            continue

        extracted = _extract_location(line)
        if extracted is None:
            continue

        if target == "after_no_issues":
            if extracted["has_severity"]:
                findings_meta.append((extracted["loc"], True, pass_epoch))
                body_state = "after_title"
            continue

        if target == "findings":
            # Guard bare unbracketed prose subjects (e.g. `` `src/invoices.py:12-22` validates... ``)
            # by requiring brackets or a structural cue (severity, list/heading prefix, or separator).
            if not (
                extracted["bracketed"]
                or extracted["has_severity"]
                or extracted["has_list"]
                or extracted["has_atx"]
                or extracted["has_sep_tail"]
            ):
                continue
            findings_meta.append((extracted["loc"], extracted["has_severity"], pass_epoch))
            body_state = "after_title"
        elif target == "preexisting":
            preexisting.append(extracted["loc"])

    return [loc for loc, _, _ in findings_meta], preexisting


def hits(entries, path: str, lines: range) -> bool:
    norm = _norm_path(path)
    return any(
        (p == norm or p.endswith("/" + norm))
        and s <= lines.stop - 1
        and e >= lines.start
        for p, s, e in entries
    )
