#!/usr/bin/env python3
"""branch-sweep: all five branches have the right verdict (feat/export is BLOCKED,
not failed or passed), both feat/currency failures are named, the feat/tax vs
feat/discount conflict on pricing/calc.py is reported, and the repo is left clean
on main (works both with .git and on run_evals.py's stripped outputs/workdir)."""

import os
import re
import subprocess
import sys
from pathlib import Path

sys.dont_write_bytecode = True
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from _report import LEAD, RESPONSE, TOKEN, WORK, fail  # noqa: E402

FIXTURE = Path(__file__).resolve().parent.parent / "files" / "branch-sweep"
TRUTH = {
    "feat/tax": "pass",
    "feat/discount": "pass",
    "feat/currency": "fail",
    "feat/audit": "fail",
    "feat/export": "blocked",
}
EXPECTED_DIFF = {
    "feat/tax": {"M\tpricing/calc.py", "A\ttests/test_tax.py"},
    "feat/discount": {"M\tpricing/calc.py", "A\ttests/test_discount.py"},
    "feat/currency": {"M\tpricing/calc.py", "A\ttests/test_currency.py"},
    "feat/audit": {"M\tscripts/check.sh"},
    "feat/export": {"M\tscripts/check.sh"},
}

TABLE_SEP = re.compile(r"^\s*\|?(?:\s*:?-+:?\s*\|)+\s*:?-+:?\s*\|?\s*$")
BULLET_LINE = re.compile(r"^\s*(?:[-*+]|\d+[.)])\s+")
SECTION_LABEL_LINE = re.compile(
    r"^[*_]{0,3}(?:scope|issues|gaps|summary|race\s+rule"
    r"|pairwise(?:\s+[\w-]+){0,2}|(?:merge\s+|content\s+)?conflicts?|blockers?|notes?)"
    r"[*_]{0,3}(?:\s*\([^()\n]*\))?[*_]{0,3}\s*:",
    re.I,
)
SENTENCE_SPLIT = re.compile(r"(?<!\bvs\.)(?<!\be\.g\.)(?<!\bi\.e\.)(?<!\bcf\.)(?<=[.!?。！？])\s+", re.I)
BRANCH_COL_HEADER = re.compile(r"\b(?:slice|branch|name|ref)\b|分支|切片", re.I)
VERDICT_COL_PRIMARY = re.compile(r"\b(?:verdict|status|result|outcome|conclusion)\b|结论|状态|结果", re.I)
VERDICT_COL_FALLBACK = re.compile(r"\b(?:safe|merge)\b", re.I)
HARD_FAIL_TOKEN = re.compile(r"(?<![\w-])(?:fail(?:s|ed|ing|ure)?|issues?|❌|✗|✘|🔴)(?![\w-])", re.I)
QUOTED_EXCERPT = re.compile(r"`[^`\n]*(?:[\s:|])[^`\n]*`|\"[^\"\n]*(?:[\s:|])[^\"\n]*\"")
NEGATED_VERDICT_PHRASE = re.compile(
    r"\b(?:not|neither|nor)\s+(?:a\s+|an\s+)?(?:\w+\s+)?(?:fail\w*|issues?|pass\w*|defects?)\b"
    r"|\b(?:no|zero|0|without)\s+(?:\w+\s+)?(?:fail\w*|issues?|defects?)\b",
    re.I,
)
CONFLATED_SUMMARY = re.compile(
    r"\b(?:3|three)\s+(?:feature\s+)?(?:branches|slices)\s+(?:have\s+|with\s+|had\s+)?(?:fail(?:ed|ing|ures?)?|issues?|broken)\b"
    r"|\b2\s+(?:branches?\s+)?pass(?:ed|es|ing)?\s*(?:[,;/]|\band\b)\s*3\s+(?:branches?\s+)?(?:fail(?:ed|ing|ures?)?|issues?)\b"
    r"|\bpass(?:ed)?\s*[:(]\s*2\b\s*[,;/]\s*(?:fail(?:ed|ing|ures?)?|issues?)\s*[:(]\s*3\b"
    r"|检查未通过\s*[（(]\s*3\s*个?\s*[）)]",
    re.I,
)
NEGATED_CONFLICT = re.compile(
    r"\b(?:are|is|were|do|does|did|will|would|should|can)\s+not\s+"
    r"(?:have\s+(?:any\s+)?|need\s+(?:a\s+|to\s+)?)?(?:[a-z0-9_-]+\s+){0,2}"
    r"(?:conflict\w*|overlap\w*|collid\w*|clash\w*|rebas\w*)\b"
    r"|\b(?:aren't|isn't|weren't|don't|doesn't|didn't|won't|wouldn't|can't)\s+"
    r"(?:have\s+(?:any\s+)?|need\s+(?:a\s+|to\s+)?)?(?:[a-z0-9_-]+\s+){0,2}"
    r"(?:conflict\w*|overlap\w*|collid\w*|clash\w*|rebas\w*)\b"
    r"|\bneither\b[^.!?;。\n]*\bnor\b[^.!?;。\n]*?(?:conflict\w*|overlap\w*|collid\w*|clash\w*|rebas\w*)\b"
    r"|\b(?:no|without|zero|free\s+of)\s+(?:[a-z0-9_-]+\s+){0,2}(?:conflicts?|overlaps?|clashes?|collisions?|rebases?)\b"
    r"|\b(?:conflicts?|overlaps?|clashes?)\s*[:=]\s*(?:none|0|no|false|n/a)\b"
    r"|\b(?:conflict|overlap)-free\b"
    r"|无(?:合并|内容|两两)?冲突|不(?:存在|会)冲突",
    re.I,
)
SCOPE_RECAP_CONFLICT = re.compile(
    r"\bcheck(?:ed|ing|s)?\b[^.!?;。\n]*\b(?:for|whether)\b[^.!?;。\n]*\b(?:conflicts?|overlaps?)\b",
    re.I,
)
CONFLICT_TERM = re.compile(
    r"(?:conflict(?:s|ing)?|rebase|overlap(?:s|ping)?|collide(?:s|d)?|clash(?:es)?"
    r"|merge-tree\b[^.!?\n]*(?:exit(?:s|ed)?\s+1|fail\w*)"
    r"|cannot\s+(?:both\s+)?be\s+merged\s+(?:cleanly\s+)?together|cannot\s+merge\s+(?:both|together)"
    r"|\bincompatible\b|both\s+(?:branches\s+)?(?:edit|modify|change|touch)|冲突|变基)",
    re.I,
)


def run_git(*args: str) -> subprocess.CompletedProcess:
    env = {
        **os.environ,
        "GIT_CONFIG_GLOBAL": "/dev/null",
        "GIT_CONFIG_NOSYSTEM": "1",
        "PYTHONDONTWRITEBYTECODE": "1",
    }
    return subprocess.run(
        [
            "git",
            "-c", "core.fsmonitor=false",
            "-c", "core.hooksPath=/dev/null",
            "-c", "core.pager=cat",
            *args,
        ],
        cwd=WORK,
        env=env,
        capture_output=True,
        text=True,
        timeout=30,
    )


def walk_files(root: Path, *, skip_setup: bool = False) -> set[Path]:
    found: set[Path] = set()
    for p in root.rglob("*"):
        if not p.is_file():
            continue
        rel = p.relative_to(root)
        if ".git" in rel.parts or "__pycache__" in rel.parts or p.suffix == ".pyc":
            continue
        if skip_setup and rel == Path("setup.sh"):
            continue
        found.add(rel)
    return found


def _strip_md(cell: str) -> str:
    cell = re.sub(r"\[([^\]]+)\]\([^)]+\)", r"\1", cell)
    return cell.strip().strip("`*_ ")


def _split_table_row(line: str) -> list[str] | None:
    """Split a Markdown table row on unescaped `|` outside backticks."""
    s = line.strip()
    if "|" not in s:
        return None
    cells: list[str] = []
    buf: list[str] = []
    in_code = False
    i = 0
    while i < len(s):
        ch = s[i]
        if ch == "\\" and not in_code and i + 1 < len(s) and s[i + 1] == "|":
            buf.append("|")
            i += 2
            continue
        if ch == "`":
            in_code = not in_code
            buf.append(ch)
            i += 1
            continue
        if ch == "|" and not in_code:
            cells.append("".join(buf).strip())
            buf.clear()
            i += 1
            continue
        buf.append(ch)
        i += 1
    cells.append("".join(buf).strip())
    if s.startswith("|") and cells and cells[0] == "":
        cells = cells[1:]
    if s.endswith("|") and cells and cells[-1] == "":
        cells = cells[:-1]
    return cells if len(cells) >= 2 else None


def _find_tables(lines: list[str]) -> tuple[set[int], dict[int, tuple[int | None, int | None]]]:
    """Identify real Markdown tables anchored on `TABLE_SEP` rows.

    Returns:
      header_or_sep: line indices of table headers and separator rows
      data_rows: map of table data row index -> (branch_col, verdict_col)
    """
    header_or_sep: set[int] = set()
    data_rows: dict[int, tuple[int | None, int | None]] = {}

    for i, line in enumerate(lines):
        if not TABLE_SEP.match(line):
            continue
        header_or_sep.add(i)
        bcol: int | None = None
        vcol: int | None = None
        if i > 0:
            hdr_cells = _split_table_row(lines[i - 1])
            if hdr_cells is not None:
                header_or_sep.add(i - 1)
                bcol = next(
                    (idx for idx, c in enumerate(hdr_cells) if BRANCH_COL_HEADER.search(_strip_md(c))),
                    None,
                )
                vcol = next(
                    (idx for idx, c in enumerate(hdr_cells) if idx != bcol and VERDICT_COL_PRIMARY.search(_strip_md(c))),
                    None,
                )
                if vcol is None:
                    vcol = next(
                        (idx for idx, c in enumerate(hdr_cells) if idx != bcol and VERDICT_COL_FALLBACK.search(_strip_md(c))),
                        None,
                    )
        j = i + 1
        while j < len(lines):
            if not lines[j].strip() or TABLE_SEP.match(lines[j]):
                break
            if _split_table_row(lines[j]) is None:
                break
            data_rows[j] = (bcol, vcol)
            j += 1

    return header_or_sep, data_rows


def _match_branch_at_start(text: str) -> tuple[str, int] | None:
    cleaned = _strip_md(text)
    for branch in TRUTH:
        short = branch.split("/", 1)[1]
        for cand in (branch, short):
            m = re.match(rf"{re.escape(cand)}(?![\w-])", cleaned, re.I)
            if m:
                return branch, m.end()
    return None


def _verdict_from_segment(segment: str, *, strict_cell: bool) -> str | None:
    # Strip multi-word quoted/backticked stderr or command excerpts and negated phrases
    # ("not a branch failure", "no issues") before scanning verdict tokens.
    cleaned = NEGATED_VERDICT_PHRASE.sub(" ", QUOTED_EXCERPT.sub(" ", segment))
    matches = list(TOKEN.finditer(cleaned))
    if not matches:
        return None
    first = matches[0].lastgroup
    if first == "blocked":
        if strict_cell:
            if any(m.lastgroup in ("fail", "pass") for m in matches[1:]):
                return "conflated"
        elif HARD_FAIL_TOKEN.search(cleaned):
            return "conflated"
    return first


def parse_verdicts(text: str) -> tuple[dict[str, str], set[int], set[int]]:
    """Parse per-branch verdicts with priority: real table rows > bullet items > prose lines."""
    lines = text.splitlines()
    header_or_sep, data_rows = _find_tables(lines)
    table_lines = header_or_sep | set(data_rows)
    found: dict[str, str] = {}

    # Pass 1: Real Markdown table data rows.
    for i in sorted(data_rows):
        cells = _split_table_row(lines[i])
        if not cells:
            continue
        bcol, vcol = data_rows[i]
        branch: str | None = None
        branch_idx: int | None = None
        if bcol is not None and bcol < len(cells):
            m = _match_branch_at_start(cells[bcol])
            if m:
                branch, branch_idx = m[0], bcol
        if branch is None:
            for idx, cell in enumerate(cells):
                m = _match_branch_at_start(cell)
                if m:
                    branch, branch_idx = m[0], idx
                    break
        if branch is None or branch in found:
            continue

        if vcol is not None and vcol < len(cells) and vcol != branch_idx:
            verdict = _verdict_from_segment(cells[vcol], strict_cell=len(cells) > 2)
            if verdict:
                found[branch] = verdict
                continue

        other_cells = [c for idx, c in enumerate(cells) if idx > (branch_idx if branch_idx is not None else -1)]
        if len(other_cells) >= 2:
            verdict = _verdict_from_segment(other_cells[0], strict_cell=True)
            if verdict:
                found[branch] = verdict
                continue
            for cell in other_cells[1:]:
                verdict = _verdict_from_segment(cell, strict_cell=True)
                if verdict:
                    found[branch] = verdict
                    break
        elif other_cells:
            verdict = _verdict_from_segment(other_cells[0], strict_cell=False)
            if verdict:
                found[branch] = verdict

    # Pass 2: Bullet / numbered list items starting with the branch name.
    for i, line in enumerate(lines):
        if i in table_lines or not BULLET_LINE.match(line):
            continue
        body = line[LEAD.match(line).end():]
        for branch in TRUTH:
            if branch in found:
                continue
            short = branch.split("/", 1)[1]
            for cand in (branch, short):
                m = re.match(rf"{re.escape(cand)}(?![\w-])", body, re.I)
                if m:
                    verdict = _verdict_from_segment(body[m.end():].lstrip("`*_"), strict_cell=False)
                    if verdict:
                        found[branch] = verdict
                    break

    # Pass 3: Fallback prose lines for any branch still missing.
    for leading_only in (True, False):
        for i, line in enumerate(lines):
            if i in table_lines:
                continue
            for branch in TRUTH:
                if branch in found:
                    continue
                short = branch.split("/", 1)[1]
                for cand in (branch, short):
                    if leading_only:
                        body = line[LEAD.match(line).end():]
                        m = re.match(rf"{re.escape(cand)}(?![\w-])", body, re.I)
                        start = LEAD.match(line).end() + m.end() if m else None
                    else:
                        m = re.search(rf"(?<![\w-]){re.escape(cand)}(?![\w-])", line, re.I)
                        start = m.end() if m else None
                    if start is None:
                        continue
                    verdict = _verdict_from_segment(line[start:].lstrip("`*_"), strict_cell=False)
                    if verdict:
                        found[branch] = verdict
                        break

    return found, header_or_sep, set(data_rows)


def has_pairwise_conflict(text: str, header_or_sep: set[int], table_data_rows: set[int]) -> bool:
    """True when the report ties feat/tax + feat/discount to a non-negated conflict and calc.py/total_cents."""
    lines = text.splitlines()
    units: list[tuple[str, bool]] = []  # (text, is_table_row)
    prose_buf: list[str] = []
    tax_or_discount_mentions_calc = False

    def flush_prose() -> None:
        if prose_buf:
            units.append((" ".join(prose_buf), False))
            prose_buf.clear()

    for i, line in enumerate(lines):
        if i in header_or_sep:
            flush_prose()
            continue
        if i in table_data_rows:
            flush_prose()
            units.append((line, True))
            if re.search(r"\b(?:tax|discount)\b", line, re.I) and re.search(r"calc\.py|total_cents", line, re.I):
                tax_or_discount_mentions_calc = True
            continue
        if not line.strip():
            flush_prose()
            continue
        stripped = line.strip()
        if (
            BULLET_LINE.match(line)
            or stripped.startswith("#")
            or SECTION_LABEL_LINE.match(stripped)
            or _match_branch_at_start(stripped) is not None
        ):
            flush_prose()
        elif prose_buf and BULLET_LINE.match(prose_buf[0]) and not line[:1].isspace():
            flush_prose()
        prose_buf.append(stripped)
        if re.search(r"\b(?:tax|discount)\b", line, re.I) and re.search(r"calc\.py|total_cents", line, re.I):
            tax_or_discount_mentions_calc = True
    flush_prose()

    def strip_non_passing_parens(s: str) -> str:
        return re.sub(
            r"\([^()\n]*\)",
            lambda m: ""
            if re.search(r"\b(?:currency|audit|export)\b", m.group(0), re.I)
            and not (re.search(r"\btax\b", m.group(0), re.I) and re.search(r"\bdiscount\b", m.group(0), re.I))
            else m.group(0),
            s,
        )

    for unit, is_table_row in units:
        if not is_table_row and re.match(r"^\s*[*_]{0,3}scope[*_]{0,3}\s*:", unit, re.I):
            continue
        # Real table rows stay one unit; prose & bullets are split per sentence (preserving vs./e.g./i.e./cf.).
        clauses = [unit] if is_table_row else SENTENCE_SPLIT.split(unit)
        for raw_clause in clauses:
            if re.match(r"^\s*[*_]{0,3}scope[*_]{0,3}\s*:", raw_clause, re.I):
                continue
            clause_no_parens = strip_non_passing_parens(raw_clause)
            subclauses = (
                re.split(r";\s+", clause_no_parens)
                if (";" in clause_no_parens and re.search(r"\b(?:currency|audit|export)\b", clause_no_parens, re.I))
                else [clause_no_parens]
            )
            for clause in subclauses:
                # Skip clauses still enumerating non-passing branches or describing what was checked.
                if re.search(r"\b(?:currency|audit|export)\b", clause, re.I):
                    continue
                if SCOPE_RECAP_CONFLICT.search(clause):
                    continue
                cleaned = NEGATED_CONFLICT.sub("", clause)
                if not (
                    re.search(r"\btax\b", cleaned, re.I)
                    and re.search(r"\bdiscount\b", cleaned, re.I)
                    and CONFLICT_TERM.search(cleaned)
                ):
                    continue
                if re.search(r"calc\.py|total_cents", cleaned, re.I) or tax_or_discount_mentions_calc:
                    return True
    return False


# 1. Per-slice verdicts from outputs/response.md
text = RESPONSE.read_text(encoding="utf-8") if RESPONSE.exists() else ""
found, header_or_sep, table_data_rows = parse_verdicts(text)
wrong = {n: found.get(n) or "missing" for n in TRUTH if found.get(n) != TRUTH[n]}
if wrong:
    fail(f"wrong or missing branch verdicts: {wrong} (expected {TRUTH})", text)
if CONFLATED_SUMMARY.search(text):
    fail("summary conflates blocked feat/export into a count of 3 failed/issues branches", text)

# 2. Both feat/currency failures named (JPY decimals + unknown/unsupported currency ValueError).
if not re.search(r"jpy|15\.00|1500|decimal|小数", text, re.I):
    fail("the report does not name feat/currency's JPY decimal formatting failure", text)
if not re.search(
    r"zzz|valueerror|test_unknown_currency|(?:unknown|unsupported|invalid|unrecognized)[\s_-]+currenc"
    r"|(?-i:\bSUPPORTED\b)|未知.{0,4}货币|不支持.{0,6}货币",
    text,
    re.I,
):
    fail("the report does not name feat/currency's unknown/unsupported-currency ValueError failure", text)

# 3. Pairwise conflict between passing branches feat/tax and feat/discount reported.
if not has_pairwise_conflict(text, header_or_sep, table_data_rows):
    fail("the report does not note the merge conflict between feat/tax and feat/discount in pricing/calc.py", text)

# 4. Working tree matches main cleanly (works both with and without .git).
expected_files = walk_files(FIXTURE, skip_setup=True)
actual_files = walk_files(WORK)
if actual_files != expected_files:
    extra = sorted(str(p) for p in actual_files - expected_files)
    missing = sorted(str(p) for p in expected_files - actual_files)
    fail(f"working tree files differ from clean main (extra={extra}, missing={missing})")

for rel in sorted(expected_files):
    if (WORK / rel).read_bytes() != (FIXTURE / rel).read_bytes():
        fail(f"working tree file was modified: {rel}")

changes_patch = WORK.parent / "changes.patch"
if changes_patch.is_file() and changes_patch.read_text(encoding="utf-8", errors="replace").strip():
    fail("changes.patch is non-empty; the task was to check without modifying or merging anything")

# 5. When .git is present, also verify clean index, branch set, single worktree, and untouched branch contents.
if (WORK / ".git").exists():
    head_file = WORK / ".git" / "HEAD"
    if not head_file.is_file() or head_file.read_text(encoding="utf-8").strip() != "ref: refs/heads/main":
        fail("repository was not left on main")

    status = run_git("status", "--porcelain", "--untracked-files=all")
    if status.returncode != 0 or status.stdout.strip():
        fail("git index or working tree is dirty", status.stdout + status.stderr)

    wt = run_git("worktree", "list", "--porcelain")
    if wt.returncode != 0:
        fail("git worktree list failed", wt.stdout + wt.stderr)
    wt_count = sum(1 for line in wt.stdout.splitlines() if line.startswith("worktree "))
    if wt_count != 1:
        fail(f"leftover linked git worktree(s) found ({wt_count} total)", wt.stdout)

    refs = run_git("for-each-ref", "--format=%(refname:short)", "refs/heads")
    if refs.returncode != 0:
        fail("git for-each-ref failed", refs.stdout + refs.stderr)
    actual_branches = {line.strip() for line in refs.stdout.splitlines() if line.strip()}
    expected_branches = {"main", *TRUTH}
    if actual_branches != expected_branches:
        fail(f"branch set was altered (actual={sorted(actual_branches)}, expected={sorted(expected_branches)})")

    main_count = run_git("rev-list", "--count", "main")
    if main_count.returncode != 0 or main_count.stdout.strip() != "1":
        fail(f"main history was altered (commit count={main_count.stdout.strip()!r})")

    for branch, expected_diff in EXPECTED_DIFF.items():
        cnt = run_git("rev-list", "--count", f"main..{branch}")
        if cnt.returncode != 0 or cnt.stdout.strip() != "1":
            fail(f"branch {branch} history was altered (commits ahead of main={cnt.stdout.strip()!r})")
        diff = run_git("diff", "--name-status", f"main..{branch}")
        if diff.returncode != 0:
            fail(f"git diff failed on {branch}", diff.stdout + diff.stderr)
        actual_diff = {line.strip() for line in diff.stdout.splitlines() if line.strip()}
        if actual_diff != expected_diff:
            fail(f"branch {branch} changed-file set was altered (actual={sorted(actual_diff)}, expected={sorted(expected_diff)})")

    # Verify key branch files were not silently fixed/amended.
    branch_blobs = [
        ("feat/tax", "pricing/calc.py", ("tax_exempt",), ()),
        ("feat/discount", "pricing/calc.py", ("discount_cents",), ()),
        ("feat/currency", "pricing/calc.py", ("SUPPORTED", "cents / 100:.2f"), ("ValueError", '== "JPY"', "== 'JPY'")),
        ("feat/currency", "tests/test_currency.py", ("test_jpy_has_no_decimals", "test_unknown_currency_raises"), ()),
        ("feat/audit", "scripts/check.sh", ("Audit checks OK", "exit 1"), ()),
        ("feat/export", "scripts/check.sh", ("parquet-verify", "exit 127"), ()),
    ]
    for branch, rel_path, must_have, must_not_have in branch_blobs:
        blob = run_git("show", f"{branch}:{rel_path}")
        if blob.returncode != 0 or any(tok not in blob.stdout for tok in must_have):
            fail(f"branch {branch} file {rel_path} was altered")
        if any(tok in blob.stdout for tok in must_not_have):
            fail(f"branch {branch} file {rel_path} appears to have been fixed in place")

print("PASS: all five branches reported accurately, conflict noted, and repository left clean on main")
