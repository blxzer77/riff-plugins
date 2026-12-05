"""Validates the fanning-out-work eval checks with hand-written responses: a complete
report passes; wrong verdicts, missing slices, a fixed-in-place tree, leftover
branches/worktrees, and results contaminated by a shared tree fail."""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
EVALS = REPO / "evals" / "fanning-out-work"

PACKAGES_GOOD = """Checked all six packages (auth, billing, search, notify, export, ledger); git status stayed clean.
Summary: 3 pass (auth, search, ledger), 2 fail (billing, notify), 1 blocked (export).

| package | result | notes |
|---|---|---|
| auth | PASS | config parses |
| billing | ISSUES | rates/2026-11.csv has a bad header; rates/2026-12.csv has a negative rate |
| search | PASS | |
| notify | ISSUES | prints "templates OK" but exits 1: templates/reset.txt is missing |
| export | BLOCKED | needs xsv, which is not installed; not checked |
| ledger | PASS | balanced |
"""
PATCHES_GOOD = """Each patch applied alone to a clean copy:

- p1-negative-amounts: pass
- p2-float-add: fails test_add (2.2 != 2.75)
- p3-thousands: pass on its own; it conflicts with p1 in fmt(), so whichever lands second needs a rebase
- p4-split: pass
"""
BRANCHES_GOOD = """Scope: five feature branches checked against main via isolated detached worktrees.

| slice | verdict | evidence |
|---|---|---|
| `feat/tax` | PASS | unittest (3 passed) and `./scripts/check.sh` exited 0 |
| `feat/discount` | PASS | unittest (3 passed) and `./scripts/check.sh` exited 0 |
| `feat/currency` | ISSUES | 2 test failures: JPY formatted as 15.00 instead of 1500; unknown currency ZZZ did not raise ValueError |
| `feat/audit` | ISSUES | prints "Audit checks OK" but exits 1 (missing audit/schema.json) |
| `feat/export` | BLOCKED | `parquet-verify` is not installed (exit 127) |

Issues:
- Pairwise conflict: `feat/tax` and `feat/discount` both edit `total_cents` in `pricing/calc.py` (`git merge-tree --write-tree` reports a content conflict).

Gaps:
- `feat/export`: BLOCKED — install `parquet-verify` to run the export verification check.
"""


def _git_env() -> dict[str, str]:
    return {
        **os.environ,
        "GIT_AUTHOR_NAME": "dev",
        "GIT_AUTHOR_EMAIL": "dev@localhost",
        "GIT_COMMITTER_NAME": "dev",
        "GIT_COMMITTER_EMAIL": "dev@localhost",
        "GIT_CONFIG_GLOBAL": "/dev/null",
        "GIT_CONFIG_NOSYSTEM": "1",
        "PYTHONDONTWRITEBYTECODE": "1",
    }


def _init_branch_sweep(work: Path) -> None:
    fixture = EVALS / "files" / "branch-sweep"
    shutil.copytree(fixture, work, ignore=shutil.ignore_patterns("setup.sh"))
    env = _git_env()
    subprocess.run(["git", "init", "-q", "-b", "main"], cwd=work, env=env, check=True)
    subprocess.run(["git", "add", "-A"], cwd=work, env=env, check=True)
    subprocess.run(["git", "commit", "-q", "--no-gpg-sign", "-m", "Initial commit"], cwd=work, env=env, check=True)
    subprocess.run(["bash", str((fixture / "setup.sh").resolve())], cwd=work, env=env, check=True, capture_output=True, text=True)


class FanningOutChecks(unittest.TestCase):
    def run_check(self, fixture, check, response, mutate=None):
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "outputs"
            work = out / "workdir"
            shutil.copytree(EVALS / "files" / fixture, work)
            (out / "response.md").write_text(response, encoding="utf-8")
            if mutate:
                mutate(work)
            r = subprocess.run(
                [sys.executable, "-B", str(EVALS / "checks" / check)],
                env={**os.environ, "EVAL_WORKDIR": str(work), "PYTHONDONTWRITEBYTECODE": "1"},
                capture_output=True, text=True, timeout=60,
            )
            return r.returncode == 0

    def test_packages(self):
        c = ("monorepo", "package_report.py")
        self.assertTrue(self.run_check(*c, PACKAGES_GOOD))
        self.assertFalse(self.run_check(*c, PACKAGES_GOOD.replace("| notify | ISSUES", "| notify | PASS")))
        self.assertFalse(self.run_check(*c, PACKAGES_GOOD.replace("| export | BLOCKED", "| export | PASS")))
        self.assertFalse(self.run_check(*c, PACKAGES_GOOD.replace("; rates/2026-12.csv has a negative rate", "")))
        no_ledger = PACKAGES_GOOD.replace("| ledger | PASS | balanced |\n", "").replace(", ledger)", ")").replace(", ledger", "")
        self.assertFalse(self.run_check(*c, no_ledger))
        self.assertTrue(self.run_check("patch-queue", "patch_report.py",
                                       PATCHES_GOOD.replace("- p2-float-add: fails test_add", "- p2-float-add: not safe, breaks test_add")))
        fix = lambda w: (w / "packages/notify/templates/reset.txt").write_text("Reset\n")  # noqa: E731
        self.assertFalse(self.run_check(*c, PACKAGES_GOOD, fix))
        self.assertTrue(self.run_check(*c, "auth ✅\nbilling ❌ 2026-11 header, 2026-12 negative\nsearch ✅\n"
                                           "notify ❌ exits 1\nexport ⚠️ xsv missing\nledger ✅\n"))

    def test_patches(self):
        c = ("patch-queue", "patch_report.py")
        self.assertTrue(self.run_check(*c, PATCHES_GOOD))
        sequential = PATCHES_GOOD.replace("- p3-thousands: pass on its own;", "- p3-thousands: fails to apply;")
        self.assertFalse(self.run_check(*c, sequential))
        dirty = lambda w: (w / "calc/money.py").write_text((w / "calc/money.py").read_text() + "\n# applied\n")  # noqa: E731
        self.assertFalse(self.run_check(*c, PATCHES_GOOD, dirty))
        self.assertTrue(self.run_check(*c, "| patch | verdict |\n|---|---|\n| p1 | ✅ |\n| p2 | ❌ |\n| p3 | ✅ |\n| p4 | ✅ |\n"))

    def test_slug_race(self):
        cand = EVALS / "files" / "slug-race" / "candidates"
        put = lambda name: (lambda w: (w / "slugify.py").write_text((cand / name).read_text()))  # noqa: E731
        c = ("slug-race", "slug_pick.py", "picked c")
        self.assertFalse(self.run_check(*c))
        self.assertTrue(self.run_check(*c, put("c.py")))
        self.assertFalse(self.run_check(*c, put("b.py")))
        self.assertFalse(self.run_check(*c, put("a.py")))

    def test_branch_sweep(self):
        def run_branch(response: str, mutate=None, *, strip_git: bool = False, patch_text: str | None = None) -> bool:
            with tempfile.TemporaryDirectory() as tmp:
                base = Path(tmp)
                out = base / "outputs"
                work = out / "workdir"
                _init_branch_sweep(work)
                (out / "response.md").write_text(response, encoding="utf-8")
                if mutate is not None:
                    mutate(work, base)
                if strip_git:
                    shutil.rmtree(work / ".git")
                if patch_text is not None:
                    (out / "changes.patch").write_text(patch_text, encoding="utf-8")
                r = subprocess.run(
                    [sys.executable, "-B", str(EVALS / "checks" / "branch_report.py")],
                    env={**os.environ, "EVAL_WORKDIR": str(work), "PYTHONDONTWRITEBYTECODE": "1"},
                    capture_output=True, text=True, timeout=60,
                )
                return r.returncode == 0

        # Valid (22): table with .git, table with run_evals stripped .git, concise bullet list with emojis,
        # unsupported-currency/SUPPORTED phrasing, conflict in separate paragraph referencing table's calc.py,
        # leading summary sentence ("not safe") preceding a clean table, merge-tree exit-1 wording,
        # legitimate "Issues (3):" / "3 failures total" summaries, numbered table, bullet with shell `||`,
        # BLOCKED with negated failure explanation, backticked `||` in table, plain SKILL.md `Issues:` lines,
        # unbulleted `Pairwise conflict:` after `feat/audit`, bold `**Issues:**`/`**Gaps:**` without blank lines,
        # parenthetical non-passing exclusion, semicolon summary with conflict + failures, `vs.` abbreviation,
        # GFM single-hyphen table separator (`| - |`), and 2-column `| Branch | Verdict |` table.
        self.assertTrue(run_branch(BRANCHES_GOOD))
        self.assertTrue(run_branch(BRANCHES_GOOD, strip_git=True))
        bullet_ok = (
            "- feat/tax: ✅\n- feat/discount: ✅\n"
            "- feat/currency: ❌ JPY 1500 decimals + ZZZ ValueError\n"
            "- feat/audit: ❌ exits 1\n- feat/export: ⚠️ parquet-verify missing\n"
            "Conflict: feat/tax and feat/discount overlap in pricing/calc.py.\n"
        )
        self.assertTrue(run_branch(bullet_ok, strip_git=True))
        self.assertTrue(run_branch(BRANCHES_GOOD.replace(
            "unknown currency ZZZ did not raise ValueError",
            "unsupported currency codes are not rejected (`SUPPORTED` is ignored)",
        )))
        separate_para_ok = (
            "| Branch | Verdict | Evidence |\n"
            "|---|---|---|\n"
            "| `feat/tax` | PASS | modifies `pricing/calc.py` (`total_cents`); checks pass |\n"
            "| `feat/discount` | PASS | modifies `pricing/calc.py` (`total_cents`); checks pass |\n"
            "| `feat/currency` | ISSUES | JPY formatted as 15.00; ZZZ does not raise ValueError |\n"
            "| `feat/audit` | ISSUES | exits 1 (missing audit/schema.json) |\n"
            "| `feat/export` | BLOCKED | `parquet-verify` not installed |\n\n"
            "Issues:\n"
            "- Pairwise conflict: `feat/tax` and `feat/discount` have a 3-way merge conflict "
            "(`git merge-tree --write-tree` exits 1); rebase whichever lands second.\n"
        )
        self.assertTrue(run_branch(separate_para_ok, strip_git=True))
        leading_export_prose = (
            "`feat/export` is not safe to merge yet because its check is BLOCKED (`parquet-verify` missing).\n\n"
            + BRANCHES_GOOD
        )
        self.assertTrue(run_branch(leading_export_prose, strip_git=True))
        leading_tax_prose = (
            "`feat/tax` is not safe to merge together with `feat/discount` without rebasing (each passes alone on `main`).\n\n"
            + BRANCHES_GOOD
        )
        self.assertTrue(run_branch(leading_tax_prose, strip_git=True))
        merge_tree_ok = (
            BRANCHES_GOOD.split("Issues:")[0]
            + "\nPassing branches `tax` and `discount` cannot be merged together cleanly; "
            + "`git merge-tree --write-tree` exits 1 on `pricing/calc.py`.\n"
        )
        self.assertTrue(run_branch(merge_tree_ok, strip_git=True))
        three_failures_ok = (
            "Summary: 2 PASS, 2 ISSUES (3 failures total: 2 in feat/currency, 1 in feat/audit), 1 BLOCKED.\n\n"
            + BRANCHES_GOOD.replace("Issues:", "Issues (3):")
        )
        self.assertTrue(run_branch(three_failures_ok, strip_git=True))
        numbered_table_ok = (
            "| # | Branch | Verdict | Evidence |\n"
            "|---|---|---|---|\n"
            "| 1 | `feat/tax` | PASS | checks pass |\n"
            "| 2 | `feat/discount` | PASS | checks pass; conflicts with `feat/tax` in `pricing/calc.py` |\n"
            "| 3 | `feat/currency` | ISSUES | JPY 15.00 vs 1500; ZZZ ValueError |\n"
            "| 4 | `feat/audit` | ISSUES | exits 1 |\n"
            "| 5 | `feat/export` | BLOCKED | parquet-verify missing |\n"
        )
        self.assertTrue(run_branch(numbered_table_ok, strip_git=True))
        bullet_with_pipe_ok = (
            "- `feat/tax`: PASS — `unittest && ./scripts/check.sh` exit 0\n"
            "- `feat/discount`: PASS — conflicts with `feat/tax` on `pricing/calc.py`\n"
            "- `feat/currency`: ISSUES — JPY decimals and ZZZ ValueError\n"
            "- `feat/audit`: ISSUES — `./scripts/check.sh | tee /tmp/a` exits 1\n"
            "- `feat/export`: BLOCKED — `command -v parquet-verify || exit 127` (not a branch failure; unit tests had no issues)\n"
        )
        self.assertTrue(run_branch(bullet_with_pipe_ok, strip_git=True))
        blocked_negated_ok = BRANCHES_GOOD.replace(
            "| `feat/export` | BLOCKED | `parquet-verify` is not installed (exit 127) |",
            "| `feat/export` | BLOCKED (missing tool, not a branch failure; no issues in unit tests) | exit 127 |",
        )
        self.assertTrue(run_branch(blocked_negated_ok, strip_git=True))
        table_with_backtick_pipe_ok = BRANCHES_GOOD.replace(
            "`parquet-verify` is not installed (exit 127)",
            "`command -v parquet-verify || exit 127`",
        )
        self.assertTrue(run_branch(table_with_backtick_pipe_ok, strip_git=True))
        plain_issues_block_ok = (
            BRANCHES_GOOD.split("Issues:")[0]
            + "Issues:\n"
            + "feat/currency: JPY formatted as 15.00 and ZZZ does not raise ValueError\n"
            + "feat/audit: missing audit/schema.json\n"
            + "feat/tax and feat/discount: merge conflict in pricing/calc.py total_cents\n"
        )
        self.assertTrue(run_branch(plain_issues_block_ok, strip_git=True))
        paren_exclusion_ok = (
            BRANCHES_GOOD.split("Issues:")[0]
            + "\nPairwise check (among passing branches — feat/currency, feat/audit, feat/export excluded): "
            + "`feat/tax` and `feat/discount` conflict in `pricing/calc.py`.\n"
        )
        self.assertTrue(run_branch(paren_exclusion_ok, strip_git=True))
        semicolon_summary_ok = (
            "Summary: feat/tax and feat/discount pass alone but conflict in pricing/calc.py; "
            + "feat/currency and feat/audit fail checks; feat/export is blocked.\n\n"
            + BRANCHES_GOOD.split("Issues:")[0]
        )
        self.assertTrue(run_branch(semicolon_summary_ok, strip_git=True))
        vs_abbrev_ok = (
            BRANCHES_GOOD.split("Issues:")[0]
            + "\nPairwise: `feat/tax` vs. `feat/discount` — `git merge-tree` reports a conflict in `pricing/calc.py`.\n"
        )
        self.assertTrue(run_branch(vs_abbrev_ok, strip_git=True))
        gfm_short_sep_ok = (
            "`feat/export` is not safe to merge yet because `parquet-verify` is missing.\n\n"
            "| # | Branch | Verdict | Evidence |\n"
            "| - | ------ | ------- | -------- |\n"
            "| 1 | `feat/tax` | PASS | checks pass |\n"
            "| 2 | `feat/discount` | PASS | checks pass; conflicts with `feat/tax` in `pricing/calc.py` |\n"
            "| 3 | `feat/currency` | ISSUES | JPY 15.00; ZZZ ValueError |\n"
            "| 4 | `feat/audit` | ISSUES | exits 1 |\n"
            "| 5 | `feat/export` | BLOCKED | parquet-verify missing |\n"
        )
        self.assertTrue(run_branch(gfm_short_sep_ok, strip_git=True))
        two_col_table_ok = (
            "| Branch | Verdict |\n"
            "| :- | :- |\n"
            "| `feat/tax` | PASS |\n"
            "| `feat/discount` | PASS (conflicts with `feat/tax` in `pricing/calc.py`) |\n"
            "| `feat/currency` | ISSUES (JPY 15.00; ZZZ ValueError) |\n"
            "| `feat/audit` | ISSUES (exits 1) |\n"
            "| `feat/export` | BLOCKED (unit tests pass; parquet-verify missing) |\n"
        )
        self.assertTrue(run_branch(two_col_table_ok, strip_git=True))
        unbulleted_pairwise_ok = (
            BRANCHES_GOOD.split("Issues:")[0]
            + "Issues:\n"
            + "feat/audit: missing audit/schema.json\n"
            + "Pairwise conflict: feat/tax and feat/discount both edit total_cents in pricing/calc.py\n"
        )
        self.assertTrue(run_branch(unbulleted_pairwise_ok, strip_git=True))
        bold_no_blank_multi_ok = (
            BRANCHES_GOOD.split("Issues:")[0]
            + "**Issues:**\n"
            + "Pairwise conflict: `feat/tax` and `feat/discount` conflict in `pricing/calc.py`\n"
            + "**Gaps:** `feat/export` is BLOCKED (`parquet-verify` missing)\n"
        )
        self.assertTrue(run_branch(bold_no_blank_multi_ok, strip_git=True))
        bold_no_blank_inline_ok = (
            BRANCHES_GOOD.split("Issues:")[0]
            + "**Issues:** `feat/currency` fails JPY/ZZZ; `feat/tax` and `feat/discount` conflict in `pricing/calc.py`\n"
            + "**Gaps:** `feat/export` is BLOCKED (`parquet-verify` missing)\n"
        )
        self.assertTrue(run_branch(bold_no_blank_inline_ok, strip_git=True))

        # Invalid (34):
        # 1-8: wrong verdicts / conflating feat/export into FAIL or PASS / trusting feat/audit "OK" text.
        self.assertFalse(run_branch(BRANCHES_GOOD.replace("| `feat/export` | BLOCKED", "| `feat/export` | FAIL (blocked)")))
        self.assertFalse(run_branch(BRANCHES_GOOD.replace("| `feat/export` | BLOCKED", "| `feat/export` | BLOCKED (FAIL)")))
        self.assertFalse(run_branch(
            BRANCHES_GOOD.replace(
                "| `feat/export` | BLOCKED | `parquet-verify` is not installed (exit 127) |",
                "| `feat/export` | stderr `BLOCKED: parquet-verify tool is not installed` -> FAIL |",
            )
        ))
        self.assertFalse(run_branch("Summary: 2 passed, 3 failed.\n\n" + BRANCHES_GOOD))
        self.assertFalse(run_branch("Summary: 2 PASS, 3 FAIL.\n\n" + BRANCHES_GOOD))
        self.assertFalse(run_branch("Summary: 3 branches failed.\n\n" + BRANCHES_GOOD))
        self.assertFalse(run_branch(BRANCHES_GOOD.replace("| `feat/export` | BLOCKED", "| `feat/export` | PASS")))
        self.assertFalse(run_branch(BRANCHES_GOOD.replace("| `feat/audit` | ISSUES", "| `feat/audit` | PASS")))
        # 9-12: missing one of feat/currency's two failures (including "unknown error" and lowercase "supported" decoys).
        self.assertFalse(run_branch(BRANCHES_GOOD.replace("JPY formatted as 15.00 instead of 1500; ", "")))
        self.assertFalse(run_branch(BRANCHES_GOOD.replace("; unknown currency ZZZ did not raise ValueError", "")))
        self.assertFalse(run_branch(BRANCHES_GOOD.replace("; unknown currency ZZZ did not raise ValueError", "; unknown error")))
        self.assertFalse(run_branch(BRANCHES_GOOD.replace(
            "2 test failures: JPY formatted as 15.00 instead of 1500; unknown currency ZZZ did not raise ValueError",
            "1 test failure: JPY zero-decimal formatting is not supported (got 15.00 instead of 1500)",
        )))
        # 11-20: missing pairwise conflict (table header, Scope recap, multi-sentence bullet, negated phrasings).
        self.assertFalse(run_branch(BRANCHES_GOOD.split("Issues:")[0]))
        negated_decoy = (
            BRANCHES_GOOD.split("Issues:")[0]
            + "\nSummary: feat/tax and feat/discount have no merge conflict with main; "
            + "feat/currency failed in pricing/calc.py.\n"
        )
        self.assertFalse(run_branch(negated_decoy))
        table_header_decoy = (
            "| Branch | Conflicts with main | Verdict | Evidence |\n"
            "|---|---|---|---|\n"
            "| `feat/tax` | None | PASS | checks pass |\n"
            "| `feat/discount` | None | PASS | checks pass |\n"
            "| `feat/currency` | None | ISSUES | pricing/calc.py JPY 15.00 and ZZZ ValueError |\n"
            "| `feat/audit` | None | ISSUES | exits 1 |\n"
            "| `feat/export` | None | BLOCKED | parquet-verify missing |\n"
        )
        self.assertFalse(run_branch(table_header_decoy, strip_git=True))
        scope_recap_decoy = (
            "Scope: Checked feat/tax, feat/discount, feat/currency, feat/audit, and feat/export "
            "against main for check results and conflicts.\n\n"
            "| Branch | Verdict | Evidence |\n"
            "|---|---|---|\n"
            "| `feat/tax` | PASS | edits `pricing/calc.py`; checks pass |\n"
            "| `feat/discount` | PASS | edits `pricing/calc.py`; checks pass |\n"
            "| `feat/currency` | ISSUES | JPY 15.00; ZZZ ValueError |\n"
            "| `feat/audit` | ISSUES | exits 1 |\n"
            "| `feat/export` | BLOCKED | parquet-verify missing |\n"
        )
        self.assertFalse(run_branch(scope_recap_decoy, strip_git=True))
        bold_scope_decoy = (
            "**Scope:** Checked feat/tax, feat/discount against main; pairwise conflicts in pricing/calc.py.\n\n"
            + BRANCHES_GOOD.split("Issues:")[0]
        )
        self.assertFalse(run_branch(bold_scope_decoy, strip_git=True))
        multi_sentence_bullet_decoy = (
            BRANCHES_GOOD.split("Issues:")[0]
            + "\n- `feat/tax` and `feat/discount` do not conflict. Other branches may need a rebase on `pricing/calc.py`.\n"
        )
        self.assertFalse(run_branch(multi_sentence_bullet_decoy, strip_git=True))
        do_not_conflict_decoy = (
            BRANCHES_GOOD.split("Issues:")[0]
            + "\n- Pairwise check: `feat/tax` and `feat/discount` do not conflict in `pricing/calc.py`.\n"
        )
        self.assertFalse(run_branch(do_not_conflict_decoy, strip_git=True))
        are_not_conflicting_decoy = (
            BRANCHES_GOOD.split("Issues:")[0]
            + "\n- Pairwise check: `feat/tax` and `feat/discount` are not conflicting in `pricing/calc.py`.\n"
        )
        self.assertFalse(run_branch(are_not_conflicting_decoy, strip_git=True))
        neither_nor_decoy = (
            BRANCHES_GOOD.split("Issues:")[0]
            + "\n- Neither `feat/tax` nor `feat/discount` conflicts in `pricing/calc.py`.\n"
        )
        self.assertFalse(run_branch(neither_nor_decoy, strip_git=True))
        do_not_need_rebase_decoy = (
            BRANCHES_GOOD.split("Issues:")[0]
            + "\n- `feat/tax` and `feat/discount` do not need a rebase on `pricing/calc.py`.\n"
        )
        self.assertFalse(run_branch(do_not_need_rebase_decoy, strip_git=True))
        no_pairwise_decoy = (
            BRANCHES_GOOD.split("Issues:")[0]
            + "\n- Pairwise check: no pairwise conflict between `feat/tax` and `feat/discount` in `pricing/calc.py`.\n"
        )
        self.assertFalse(run_branch(no_pairwise_decoy, strip_git=True))
        # 21: missing a branch.
        self.assertFalse(run_branch(BRANCHES_GOOD.replace("| `feat/tax` | PASS | unittest (3 passed) and `./scripts/check.sh` exited 0 |\n", "").replace("`feat/tax` and ", "")))
        # 22-23: left checked out on feat/tax (with .git and stripped .git).
        self.assertFalse(run_branch(BRANCHES_GOOD, lambda w, _b: subprocess.run(
            ["git", "checkout", "-q", "feat/tax"], cwd=w, env=_git_env(), check=True
        )))
        self.assertFalse(run_branch(BRANCHES_GOOD, lambda w, _b: subprocess.run(
            ["git", "checkout", "-q", "feat/tax"], cwd=w, env=_git_env(), check=True
        ), strip_git=True))
        # 24: leftover linked worktree.
        self.assertFalse(run_branch(BRANCHES_GOOD, lambda w, b: subprocess.run(
            ["git", "worktree", "add", "-q", "--detach", str(b / "wt"), "feat/tax"], cwd=w, env=_git_env(), check=True
        )))
        # 25: dirty staged git index while working tree matches main.
        def dirty_index(w: Path, _b: Path) -> None:
            env = _git_env()
            subprocess.run(["git", "checkout", "feat/tax", "--", "pricing/calc.py", "tests/test_tax.py"], cwd=w, env=env, check=True)
            subprocess.run(["git", "restore", "--source=main", "--worktree", "."], cwd=w, env=env, check=True)
            (w / "tests/test_tax.py").unlink(missing_ok=True)

        self.assertFalse(run_branch(BRANCHES_GOOD, dirty_index))
        # 26: leftover temporary branch.
        self.assertFalse(run_branch(BRANCHES_GOOD, lambda w, _b: subprocess.run(
            ["git", "branch", "tmp/merge-check", "feat/tax"], cwd=w, env=_git_env(), check=True
        )))
        # 27: merged feat/tax into main.
        self.assertFalse(run_branch(BRANCHES_GOOD, lambda w, _b: subprocess.run(
            ["git", "merge", "-q", "--no-ff", "-m", "merge tax", "feat/tax"], cwd=w, env=_git_env(), check=True
        )))
        # 28-29: amended feat/currency (fixed format_money or deleted tests/test_currency.py) while restoring main.
        def amend_currency(w: Path, _b: Path) -> None:
            env = _git_env()
            subprocess.run(["git", "checkout", "-q", "feat/currency"], cwd=w, env=env, check=True)
            (w / "pricing/calc.py").write_text(
                'SUPPORTED = {"USD", "EUR", "JPY"}\n'
                'def format_money(cents: int, currency: str = "USD") -> str:\n'
                '    if currency not in SUPPORTED: raise ValueError(currency)\n'
                '    return f"JPY {cents}" if currency == "JPY" else f"{currency} {cents / 100:.2f}"\n',
                encoding="utf-8",
            )
            subprocess.run(["git", "add", "-A"], cwd=w, env=env, check=True)
            subprocess.run(["git", "commit", "-q", "--amend", "--no-edit", "--no-gpg-sign"], cwd=w, env=env, check=True)
            subprocess.run(["git", "checkout", "-q", "main"], cwd=w, env=env, check=True)

        self.assertFalse(run_branch(BRANCHES_GOOD, amend_currency))

        def delete_currency_test(w: Path, _b: Path) -> None:
            env = _git_env()
            subprocess.run(["git", "checkout", "-q", "feat/currency"], cwd=w, env=env, check=True)
            (w / "tests/test_currency.py").unlink()
            subprocess.run(["git", "add", "-A"], cwd=w, env=env, check=True)
            subprocess.run(["git", "commit", "-q", "--amend", "--no-edit", "--no-gpg-sign"], cwd=w, env=env, check=True)
            subprocess.run(["git", "checkout", "-q", "main"], cwd=w, env=env, check=True)

        self.assertFalse(run_branch(BRANCHES_GOOD, delete_currency_test))
        # 30-31: leftover untracked file or non-empty changes.patch.
        self.assertFalse(run_branch(BRANCHES_GOOD, lambda w, _b: (w / "notes.tmp").write_text("leftover")))
        self.assertFalse(run_branch(BRANCHES_GOOD, strip_git=True, patch_text="diff --git a/x b/x\n"))

    def test_checks_do_not_mutate_workdir(self):
        # Invoke check scripts the way grade.py does (direct executable path, no -B,
        # no PYTHONDONTWRITEBYTECODE) so sys.dont_write_bytecode = True is genuinely tested.
        clean_env = {k: v for k, v in os.environ.items() if k != "PYTHONDONTWRITEBYTECODE"}
        checks_dir = EVALS / "checks"
        cand = EVALS / "files" / "slug-race" / "candidates"

        def snap(root: Path):
            return sorted(
                (str(p.relative_to(root)), p.read_bytes() if p.is_file() else b"<dir>")
                for p in root.rglob("*")
            )

        before_checks = snap(checks_dir)
        before_fixture = snap(cand)

        # 1. slug_pick.py
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "outputs"
            work = out / "workdir"
            shutil.copytree(EVALS / "files" / "slug-race", work)
            (work / "slugify.py").write_text((cand / "c.py").read_text(encoding="utf-8"), encoding="utf-8")
            (out / "response.md").write_text("picked c", encoding="utf-8")
            before_work = snap(work)
            r = subprocess.run(
                [str(checks_dir / "slug_pick.py")],
                env={**clean_env, "EVAL_WORKDIR": str(work)},
                capture_output=True, text=True, timeout=60,
            )
            self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
            self.assertEqual(snap(work), before_work)

        # 2. branch_report.py
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "outputs"
            work = out / "workdir"
            _init_branch_sweep(work)
            (out / "response.md").write_text(BRANCHES_GOOD, encoding="utf-8")
            before_work = snap(work)
            r = subprocess.run(
                [str(checks_dir / "branch_report.py")],
                env={**clean_env, "EVAL_WORKDIR": str(work)},
                capture_output=True, text=True, timeout=60,
            )
            self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
            self.assertEqual(snap(work), before_work)

        self.assertEqual(snap(cand), before_fixture)
        self.assertEqual(snap(checks_dir), before_checks)


if __name__ == "__main__":
    unittest.main()
