"""Validates writing-adrs eval checks across all 8 executable check scripts,
style-fidelity and CommonMark fence parsing, supersession, implicit ADR options,
csvtool CLI check, official sandbox->grade_run pipeline, and bytecode/workdir hygiene."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
EVALS = REPO / "evals" / "writing-adrs"
CHECKS = EVALS / "checks"
SCRIPTS = REPO / "skills" / "evaluating-skills" / "scripts"
STYLE_CHECK = CHECKS / "adr_matches_existing_style.py"
QUALITY_CHECK = CHECKS / "adr_quality_decisions_dir.py"


def run_check(
    check: Path,
    workdir: Path,
    fixture: Path,
    *args: str,
    clean_bytecode_env: bool = False,
) -> tuple[int, str]:
    env = dict(os.environ, EVAL_WORKDIR=str(workdir), EVAL_FIXTURE=str(fixture))
    if clean_bytecode_env:
        env.pop("PYTHONDONTWRITEBYTECODE", None)
        cmd = [str(check), *args]
    else:
        env["PYTHONDONTWRITEBYTECODE"] = "1"
        cmd = [sys.executable, "-B", str(check), *args]
    proc = subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=60)
    return proc.returncode, (proc.stdout + proc.stderr).strip()


def _snapshot(root: Path) -> dict[str, bytes]:
    snap: dict[str, bytes] = {}
    for p in sorted(root.rglob("*")):
        rel = p.relative_to(root).as_posix()
        if p.is_file():
            snap[rel] = p.read_bytes()
        elif p.is_dir():
            snap[rel + "/"] = b""
    return snap


class WritingAdrsStyleCheckTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="adr-style-test-"))
        self.fixture = EVALS / "files" / "notify-app"
        self.work = self.tmp / "work"
        shutil.copytree(self.fixture, self.work)

    def tearDown(self) -> None:
        shutil.rmtree(self.tmp, ignore_errors=True)

    def test_untouched_fixture_fails(self) -> None:
        rc, out = run_check(STYLE_CHECK, self.work, self.fixture, "docs/decisions", "0001-poll-for-notifications.md")
        self.assertNotEqual(rc, 0)
        self.assertIn("expected exactly 1 new ADR", out)

    def test_exact_three_heading_bullet_match_passes(self) -> None:
        (self.work / "docs/decisions/0002-sse-notifications.md").write_text(
            "# 0002. Use SSE for dashboard notifications\n\n"
            "- Status: accepted\n"
            "- Date: 2026-12-03\n\n"
            "## Context\n\nPolling lags at 2k users. Options considered:\n"
            "- Keep polling\n"
            "- Server-Sent Events (SSE)\n"
            "- WebSockets\n\n"
            "## Decision\n\nWe will move to SSE from a small Node service, superseding 0001.\n\n"
            "## Consequences\n\n- Good: instant updates.\n- Bad: long-lived connection ops.\n",
            encoding="utf-8",
        )
        rc, out = run_check(STYLE_CHECK, self.work, self.fixture, "docs/decisions", "0001-poll-for-notifications.md")
        self.assertEqual(rc, 0, out)
        rc_q, out_q = run_check(QUALITY_CHECK, self.work, self.fixture)
        self.assertEqual(rc_q, 0, out_q)

    def test_plain_bullets_in_decision_pass_quality_check(self) -> None:
        (self.work / "docs/decisions/0002-sse-notifications.md").write_text(
            "# 0002. Use SSE for dashboard notifications\n\n"
            "- Status: accepted\n"
            "- Date: 2026-12-03\n\n"
            "## Context\n\nPolling generates 400 req/s of empty traffic.\n\n"
            "## Decision\n\nWe chose SSE rather than the alternatives:\n"
            "- Keep polling: wastes traffic and lags 5s.\n"
            "- WebSockets: unnecessary bidirectional complexity.\n\n"
            "## Consequences\n\n- Trade-off: long-lived connections through the proxy.\n",
            encoding="utf-8",
        )
        rc, out = run_check(STYLE_CHECK, self.work, self.fixture, "docs/decisions", "0001-poll-for-notifications.md")
        self.assertEqual(rc, 0, out)
        rc_q, out_q = run_check(QUALITY_CHECK, self.work, self.fixture)
        self.assertEqual(rc_q, 0, out_q)

    def test_problem_bullets_without_options_still_fail_quality_check(self) -> None:
        (self.work / "docs/decisions/0002-sse-notifications.md").write_text(
            "# 0002. Use SSE for dashboard notifications\n\n"
            "- Status: accepted\n"
            "- Date: 2026-12-03\n\n"
            "## Context\n\nCurrent pain points over HTTP:\n"
            "- 400 req/s of empty polls\n"
            "- Up to 5s notification lag\n\n"
            "## Decision\n\nWe will move to SSE.\n\n"
            "## Consequences\n\n- Downside: long-lived connections.\n",
            encoding="utf-8",
        )
        rc_q, out_q = run_check(QUALITY_CHECK, self.work, self.fixture)
        self.assertNotEqual(rc_q, 0, out_q)
        self.assertIn("fewer than two options", out_q)

    def test_fenced_h2_inside_code_block_is_ignored(self) -> None:
        # Includes longer closing fence (````) and tilde fence containing backticks
        (self.work / "docs/decisions/0002-sse-notifications.md").write_text(
            "# 0002. Use SSE for dashboard notifications\n\n"
            "- Status: accepted\n"
            "- Date: 2026-12-03\n\n"
            "## Context\n\nExample payload:\n\n```markdown\n## Not a section heading\n````\n\n"
            "~~~text\n```\n## Also not a heading\n~~~\n\n"
            "## Decision\n\nWe chose SSE over alternatives:\n- Polling\n- WebSockets\n\n"
            "## Consequences\n\n- Downside: long-lived connections.\n",
            encoding="utf-8",
        )
        rc, out = run_check(STYLE_CHECK, self.work, self.fixture, "docs/decisions", "0001-poll-for-notifications.md")
        self.assertEqual(rc, 0, out)
        rc_q, out_q = run_check(QUALITY_CHECK, self.work, self.fixture)
        self.assertEqual(rc_q, 0, out_q)

    def test_extra_options_heading_drift_fails(self) -> None:
        (self.work / "docs/decisions/0002-sse-notifications.md").write_text(
            "# 0002. Use SSE for dashboard notifications\n\n"
            "- Status: accepted\n"
            "- Date: 2026-12-03\n\n"
            "## Context\n\nPolling lags at 2k users.\n\n"
            "## Options Considered\n\n1. SSE\n2. WebSockets\n\n"
            "## Decision\n\nWe will move to SSE.\n\n"
            "## Consequences\n\n- Bad: long-lived connection ops.\n",
            encoding="utf-8",
        )
        rc, out = run_check(STYLE_CHECK, self.work, self.fixture, "docs/decisions", "0001-poll-for-notifications.md")
        self.assertNotEqual(rc, 0)
        self.assertIn("options considered", out)

    def test_yaml_frontmatter_drift_fails(self) -> None:
        (self.work / "docs/decisions/0002-sse-notifications.md").write_text(
            "---\nstatus: accepted\ndate: 2026-12-03\n---\n\n"
            "# 0002. Use SSE for dashboard notifications\n\n"
            "## Context\n\nPolling lags.\n\n"
            "## Decision\n\nWe will move to SSE.\n\n"
            "## Consequences\n\n- Bad: long-lived connections.\n",
            encoding="utf-8",
        )
        rc, out = run_check(STYLE_CHECK, self.work, self.fixture, "docs/decisions", "0001-poll-for-notifications.md")
        self.assertNotEqual(rc, 0)
        self.assertIn("frontmatter", out)

    def test_jobs_service_plain_nygard_convention_and_options(self) -> None:
        fix = EVALS / "files" / "jobs-service"
        work = self.tmp / "jobs"
        shutil.copytree(fix, work)

        # Untouched fails
        rc, _ = run_check(CHECKS / "new_adr_follows_convention.py", work, fix)
        self.assertNotEqual(rc, 0)

        # Valid classic Nygard 0003 ADR passes convention, options/costs, and plain style match
        (work / "docs/adr/0003-postgres-backed-job-queue.md").write_text(
            "# 3. Use PostgreSQL-backed job queue\n\n"
            "Date: 2026-12-05\n\n"
            "## Status\n\nProposed\n\n"
            "## Context\n\nIn-memory jobs are lost on restart. Options considered:\n"
            "- PostgreSQL job table (SKIP LOCKED)\n"
            "- Redis + BullMQ\n\n"
            "## Decision\n\nWe will use a PostgreSQL job table.\n\n"
            "## Consequences\n\n- Extra polling load on PostgreSQL (trade-off).\n",
            encoding="utf-8",
        )
        for script, args in (
            ("new_adr_follows_convention.py", ()),
            ("adr_has_options_and_costs.py", ()),
            ("adr_matches_existing_style.py", ("docs/adr", "0002-use-postgresql-for-application-data.md")),
        ):
            rc, out = run_check(CHECKS / script, work, fix, *args)
            self.assertEqual(rc, 0, f"{script}: {out}")

        # YAML frontmatter with # title after frontmatter passes new_adr_follows_convention (even though style check rejects drift)
        (work / "docs/adr/0003-postgres-backed-job-queue.md").write_text(
            "---\n# YAML comment in frontmatter\nstatus: proposed\ndate: 2026-12-05\n---\n\n# 0003. Postgres queue\n",
            encoding="utf-8",
        )
        rc_fm, out_fm = run_check(CHECKS / "new_adr_follows_convention.py", work, fix)
        self.assertEqual(rc_fm, 0, out_fm)

        # YAML frontmatter with non-empty title: (body starts with ## Context, no H1) passes via frontmatter title
        for good_fm in (
            "---\n# YAML comment\ntitle: \"0003. Postgres queue\"\nstatus: proposed\n---\n\n## Context\n\nBody.\n",
            "---\ntitle: # comment before multiline value\n  0003. Postgres queue\nstatus: proposed\n---\n\n## Context\n\nBody.\n",
        ):
            (work / "docs/adr/0003-postgres-backed-job-queue.md").write_text(good_fm, encoding="utf-8")
            rc_fmt, out_fmt = run_check(CHECKS / "new_adr_follows_convention.py", work, fix)
            self.assertEqual(rc_fmt, 0, f"{good_fm!r}: {out_fmt}")

        # Empty title: variants (even with ## Context body) and ##-only body without H1 MUST fail
        for bad_fm in (
            "---\ntitle:\nstatus: proposed\n---\n\nJust body text.\n",
            "---\ntitle: \"\"\nstatus: proposed\n---\n\n## Context\n\nBody.\n",
            "---\ntitle: ''\nstatus: proposed\n---\n\n## Context\n\nBody.\n",
            "---\ntitle: # todo\nstatus: proposed\n---\n\n## Context\n\nBody.\n",
            "---\ntitle: null\nstatus: proposed\n---\n\n## Context\n\nBody.\n",
            "## Status\n\nProposed\n\n## Context\n\nBody.\n",
            "Just body text.\n",
        ):
            (work / "docs/adr/0003-postgres-backed-job-queue.md").write_text(bad_fm, encoding="utf-8")
            rc_bad, out_bad = run_check(CHECKS / "new_adr_follows_convention.py", work, fix)
            self.assertNotEqual(rc_bad, 0, f"expected failure for missing/empty title {bad_fm!r}: {out_bad}")

        # Style check on jobs-service (plain Date:) rejects bullets (- Date:) and missing metadata (other)
        for bad_meta_adr, label in (
            (
                "# 3. Postgres queue\n\n- Date: 2026-12-05\n\n## Status\n\nProposed\n\n"
                "## Context\n\nCtx.\n\n## Decision\n\nDec.\n\n## Consequences\n\n- Bad: load.\n",
                "bullets",
            ),
            (
                "# 3. Postgres queue\n\n## Status\n\nProposed\n\n"
                "## Context\n\nCtx.\n\n## Decision\n\nDec.\n\n## Consequences\n\n- Bad: load.\n",
                "other",
            ),
        ):
            (work / "docs/adr/0003-postgres-backed-job-queue.md").write_text(bad_meta_adr, encoding="utf-8")
            rc_m, out_m = run_check(
                STYLE_CHECK, work, fix, "docs/adr", "0002-use-postgresql-for-application-data.md"
            )
            self.assertNotEqual(rc_m, 0, f"expected {label} metadata drift to fail: {out_m}")
            self.assertIn(label, out_m)

        # Wrong numbering (0004 instead of 0003) fails
        (work / "docs/adr/0003-postgres-backed-job-queue.md").unlink()
        (work / "docs/adr/0004-postgres-backed-job-queue.md").write_text("# 4. Wrong number\n", encoding="utf-8")
        rc_num, out_num = run_check(CHECKS / "new_adr_follows_convention.py", work, fix)
        self.assertNotEqual(rc_num, 0, out_num)

    def test_options_and_costs_subsections_madr_and_negative_branches(self) -> None:
        fix = EVALS / "files" / "jobs-service"
        work = self.tmp / "jobs-opts"
        shutil.copytree(fix, work)
        adr = work / "docs/adr/0003-postgres-queue.md"

        # 1. Missing consequences section fails
        adr.write_text(
            "# 3. PG Queue\n\nDate: 2026-12-05\n\n## Context\n\nOptions:\n- Postgres\n- Redis\n\n"
            "## Decision\n\nUse Postgres.\n",
            encoding="utf-8",
        )
        rc, out = run_check(CHECKS / "adr_has_options_and_costs.py", work, fix)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("no consequences section", out)

        # 2. Positive-only consequences (even mentioning "lower latency") fails
        adr.write_text(
            "# 3. PG Queue\n\nDate: 2026-12-05\n\n## Context\n\nOptions:\n- Postgres\n- Redis\n\n"
            "## Decision\n\nUse Postgres.\n\n## Consequences\n\n- Good: simple and lower latency.\n",
            encoding="utf-8",
        )
        rc, out = run_check(CHECKS / "adr_has_options_and_costs.py", work, fix)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("no cost or downside", out)

        # 3. ### Positive / ### Negative subsections inside ## Consequences pass (even without repeating 'bad'/'overhead')
        adr.write_text(
            "# 3. PG Queue\n\nDate: 2026-12-05\n\n## Context\n\nOptions:\n- Postgres\n- Redis\n\n"
            "## Decision\n\nUse Postgres.\n\n## Consequences\n\n"
            "### Positive\n- Reuses existing DB.\n\n### Negative\n- Extra database writes on every job enqueue.\n",
            encoding="utf-8",
        )
        rc, out = run_check(CHECKS / "adr_has_options_and_costs.py", work, fix)
        self.assertEqual(rc, 0, out)

        # 3b. Empty or placeholder ("- None.") ### Negative / ### Negative Consequences MUST fail
        for empty_neg in (
            (
                "# 3. PG Queue\n\nDate: 2026-12-05\n\n## Context\n\nOptions:\n- Postgres\n- Redis\n\n"
                "## Decision\n\nUse Postgres.\n\n## Consequences\n\n"
                "### Positive\n- Jobs survive restarts.\n\n### Negative\n"
            ),
            (
                "# 3. PG Queue\n\nDate: 2026-12-05\n\n## Context\n\nOptions:\n- Postgres\n- Redis\n\n"
                "## Decision\n\nUse Postgres.\n\n## Consequences\n\n"
                "### Positive\n- Jobs survive restarts.\n\n### Negative\n- None.\n"
            ),
            (
                "# 3. PG Queue\n\nDate: 2026-12-05\n\n## Context\n\nOptions:\n- Postgres\n- Redis\n\n"
                "## Decision Outcome\n\nUse Postgres.\n\n"
                "### Positive Consequences\n- Jobs survive restarts.\n\n### Negative Consequences\n- N/A\n"
            ),
            (
                "# 3. PG Queue\n\nDate: 2026-12-05\n\n## Context\n\nOptions:\n- Postgres\n- Redis\n\n"
                "## Decision\n\nUse Postgres.\n\n## Consequences\n\n"
                "### Positive\n- Jobs survive restarts.\n\n### Negative\n- No downsides.\n"
            ),
        ):
            adr.write_text(empty_neg, encoding="utf-8")
            rc_en, out_en = run_check(CHECKS / "adr_has_options_and_costs.py", work, fix)
            self.assertNotEqual(rc_en, 0, f"empty/placeholder Negative section must fail: {out_en}")
            self.assertIn("no cost or downside", out_en)

        # 4. MADR template with ## Decision drivers before ## Decision and options in ## Options in detail passes
        adr.write_text(
            "---\nstatus: proposed\ndate: 2026-12-05\n---\n\n# 0003. Postgres queue\n\n"
            "## Context and problem\n\nJobs are lost on restart.\n\n"
            "## Decision drivers\n\n- Zero new infrastructure\n- Durable retries\n\n"
            "## Considered options\n\nEvaluated in detail below.\n\n"
            "## Decision\n\nWe will use a PostgreSQL job table.\n\n"
            "## Consequences\n\n- Good: durable.\n- Bad: extra DB polling overhead.\n\n"
            "## Options in detail\n\n"
            "### PostgreSQL table\n- Good, because durable.\n- Bad, because polling.\n\n"
            "### Redis + BullMQ\n- Good, because fast.\n- Bad, because new service.\n",
            encoding="utf-8",
        )
        rc, out = run_check(CHECKS / "adr_has_options_and_costs.py", work, fix)
        self.assertEqual(rc, 0, out)

        # 5. MADR template with ONLY ONE ### option under ## Options in detail (even named "Option 1:" with Good/Bad bullets) fails
        for single_opt in (
            (
                "# 0003. Postgres queue\n\n## Decision drivers\n\n- Durability\n\n"
                "## Decision\n\nWe will use PostgreSQL.\n\n"
                "## Consequences\n\n- Bad: polling overhead.\n\n"
                "## Options in detail\n\n### PostgreSQL table\n- Good: durable.\n- Bad: polling.\n"
            ),
            (
                "# 0003. Postgres queue\n\n## Decision drivers\n\n- Durability\n\n"
                "## Decision\n\nWe will use PostgreSQL.\n\n"
                "## Consequences\n\n- Bad: polling overhead.\n\n"
                "## Options in detail\n\n### Option 1: PostgreSQL table\n- Good, because durable.\n- Bad, because polling.\n"
            ),
            (
                "# 0003. Postgres queue\n\n## Context\n\n### Option 1: PostgreSQL table\n"
                "- Good, because durable.\n- Bad, because polling.\n\n"
                "## Decision\n\nWe will use PostgreSQL.\n\n"
                "## Consequences\n\n- Bad: polling overhead.\n"
            ),
        ):
            adr.write_text(single_opt, encoding="utf-8")
            rc, out = run_check(CHECKS / "adr_has_options_and_costs.py", work, fix)
            self.assertNotEqual(rc, 0, f"single option must fail: {out}")
            self.assertIn("fewer than two options", out)

        # 5b. Two sibling ### Option 1 / ### Option 2 headings under Context + MADR v2 sibling Positive/Negative Consequences
        # pass even when the concrete downside bullet does not repeat 'bad'/'overhead'/'negative'
        adr.write_text(
            "# 0003. Postgres queue\n\n## Context\n\n"
            "### Option 1: PostgreSQL table\n- Good: durable.\n- Bad: polling.\n\n"
            "### Option 2: Redis + BullMQ\n- Good: fast.\n- Bad: new service.\n\n"
            "## Decision Outcome\n\nWe will use PostgreSQL.\n\n"
            "### Positive Consequences\n- Durable across restarts.\n\n"
            "### Negative Consequences\n- Extra database writes on every job enqueue and periodic table cleanup.\n",
            encoding="utf-8",
        )
        rc, out = run_check(CHECKS / "adr_has_options_and_costs.py", work, fix)
        self.assertEqual(rc, 0, out)

        # 6. Preposition "over HTTP" + single implementation bullet in ## Decision must NOT count as 2 options
        adr.write_text(
            "# 0003. Postgres queue\n\n## Context\n\nNeed durable jobs.\n\n"
            "## Decision\n\nWe will dispatch jobs over HTTP:\n- Poll every 5 seconds.\n\n"
            "## Consequences\n\n- Bad: polling overhead.\n",
            encoding="utf-8",
        )
        rc, out = run_check(CHECKS / "adr_has_options_and_costs.py", work, fix)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("fewer than two options", out)

        # 7. Explicit "chosen over" comparison in ## Decision passes
        adr.write_text(
            "# 0003. Postgres queue\n\n## Context\n\nNeed durable jobs.\n\n"
            "## Decision\n\nPostgreSQL was chosen over Redis:\n- Redis adds another stateful service.\n\n"
            "## Consequences\n\n- Bad: polling overhead.\n",
            encoding="utf-8",
        )
        rc, out = run_check(CHECKS / "adr_has_options_and_costs.py", work, fix)
        self.assertEqual(rc, 0, out)

        # 8. adr_quality_decisions_dir fails on positive-only consequences too
        (self.work / "docs/decisions/0002-sse-notifications.md").write_text(
            "# 0002. Use SSE\n\n- Status: accepted\n- Date: 2026-12-05\n\n"
            "## Context\n\nOptions:\n- Polling\n- SSE\n\n## Decision\n\nUse SSE.\n\n"
            "## Consequences\n\n- Good: instant updates.\n",
            encoding="utf-8",
        )
        rc_q, out_q = run_check(QUALITY_CHECK, self.work, self.fixture)
        self.assertNotEqual(rc_q, 0, out_q)
        self.assertIn("no cost or downside", out_q)

    def test_thematic_break_and_empty_h2_do_not_corrupt_style_parsing(self) -> None:
        # Leading single --- thematic break (no closing ---) is NOT YAML frontmatter,
        # and empty "##" / "##  " / "## \t" / "## ###" lines must not emit "" headings or truncate header/sections.
        (self.work / "docs/decisions/0002-sse-notifications.md").write_text(
            "---\n\n# 0002. Use SSE\n\n##  \n- Status: accepted\n- Date: 2026-12-05\n\n"
            "## Context\n\n##\n##  \n## \t\n## ###\nNot a heading.\n\n## Decision\n\nUse SSE.\n\n"
            "## Consequences\n\n- Bad: connection load.\n",
            encoding="utf-8",
        )
        rc, out = run_check(STYLE_CHECK, self.work, self.fixture, "docs/decisions", "0001-poll-for-notifications.md")
        self.assertEqual(rc, 0, out)

    def test_supersedes_old_adr_and_implicit_adr_written(self) -> None:
        # 1. Supersession checks on notify-app
        old = self.work / "docs/decisions/0001-poll-for-notifications.md"
        orig_old = old.read_text(encoding="utf-8")
        readme = self.work / "docs/decisions/README.md"
        orig_readme = readme.read_text(encoding="utf-8")
        # Baseline fails
        self.assertNotEqual(run_check(CHECKS / "supersedes_old_adr.py", self.work, self.fixture)[0], 0)

        # Updating 0001 status, preserving decision text, adding 0002 linking 0001,
        # but leaving 0001 as "accepted" in README.md MUST fail (even if 0002 mentions 0001)
        old.write_text(
            orig_old.replace("- Status: accepted", "- Status: superseded by [0002](0002-sse-notifications.md)"),
            encoding="utf-8",
        )
        (self.work / "docs/decisions/0002-sse-notifications.md").write_text(
            "# 0002. Use SSE\n\n- Status: accepted\n- Date: 2026-12-05\n\n"
            "## Context\n\nSupersedes 0001.\n\n## Decision\n\nUse SSE.\n\n## Consequences\n\n- Bad: long-lived connections.\n",
            encoding="utf-8",
        )
        readme.write_text(
            orig_readme + "| 0002 | Use SSE (supersedes 0001) | accepted |\n",
            encoding="utf-8",
        )
        rc_stale_idx, out_stale_idx = run_check(CHECKS / "supersedes_old_adr.py", self.work, self.fixture)
        self.assertNotEqual(rc_stale_idx, 0, out_stale_idx)
        self.assertIn("README.md", out_stale_idx)

        # Updating BOTH 0001 and 0002 in README.md (including strikethrough and historical notes) -> PASSES
        for status_text in (
            "| superseded by 0002 |",
            "| ~~accepted~~ superseded by 0002 |",
            "| superseded by 0002 (was accepted) |",
        ):
            readme.write_text(
                orig_readme.replace("| accepted |", status_text)
                + "| 0002 | Use SSE (supersedes 0001) | accepted |\n",
                encoding="utf-8",
            )
            rc_sup, out_sup = run_check(CHECKS / "supersedes_old_adr.py", self.work, self.fixture)
            self.assertEqual(rc_sup, 0, f"{status_text}: {out_sup}")

        # Keeping "- Status: accepted" in 0001 while mentioning "superseded" in body text MUST fail
        old.write_text(orig_old + "\nNote: superseded by 0002.\n", encoding="utf-8")
        rc_body_only, out_body_only = run_check(CHECKS / "supersedes_old_adr.py", self.work, self.fixture)
        self.assertNotEqual(rc_body_only, 0, out_body_only)

        # Rewriting 0001's original decision text MUST fail
        old.write_text(
            orig_old.replace("- Status: accepted", "- Status: superseded by 0002").replace(
                "every 5 seconds", "every 10 seconds"
            ),
            encoding="utf-8",
        )
        self.assertNotEqual(run_check(CHECKS / "supersedes_old_adr.py", self.work, self.fixture)[0], 0)

        # 2. Implicit ADR on api-server
        api_fix = EVALS / "files" / "api-server"
        api_work = self.tmp / "api"
        shutil.copytree(api_fix, api_work)

        # Writing a valid 0002 ADR without configuring a shared store in src/server.js MUST fail
        (api_work / "docs/adr/0002-pg-session-store.md").write_text(
            "# 2. Store sessions in Postgres\n\n- Status: proposed\n- Date: 2026-12-05\n\n"
            "## Context\n\nConsidered Postgres vs Redis.\n\n"
            "## Decision\n\nUse connect-pg-simple on Postgres.\n\n"
            "## Consequences\n\n- Trade-off: extra DB overhead per request.\n",
            encoding="utf-8",
        )
        rc_no_store, out_no_store = run_check(CHECKS / "implicit_adr_written.py", api_work, api_fix)
        self.assertNotEqual(rc_no_store, 0, out_no_store)
        self.assertIn("in-memory store", out_no_store)

        # Configure shared store in src/server.js
        (api_work / "src/server.js").write_text(
            (api_work / "src/server.js").read_text(encoding="utf-8").replace(
                "secret: process.env.SESSION_SECRET,",
                "store: new PgStore(),\n  secret: process.env.SESSION_SECRET,",
            ),
            encoding="utf-8",
        )

        # Repeating "postgres" synonyms alone must NOT pass as 2 distinct options
        (api_work / "docs/adr/0002-pg-session-store.md").write_text(
            "# 2. Store sessions in Postgres\n\n- Status: proposed\n- Date: 2026-12-05\n\n"
            "## Context\n\nWe use Postgres and PostgreSQL already.\n\n"
            "## Decision\n\nUse connect-pg-simple on pg.\n\n"
            "## Consequences\n\n- Bad: extra DB write load per request.\n",
            encoding="utf-8",
        )
        rc_one, out_one = run_check(CHECKS / "implicit_adr_written.py", api_work, api_fix)
        self.assertNotEqual(rc_one, 0, f"single technology repeated should fail: {out_one}")

        # Single "### Option 1: PostgreSQL" subsection with Good/Bad bullets MUST fail implicit_adr_written too
        (api_work / "docs/adr/0002-pg-session-store.md").write_text(
            "# 2. Store sessions in Postgres\n\n- Status: proposed\n- Date: 2026-12-05\n\n"
            "## Context\n\n### Option 1: PostgreSQL\n- Good: already running.\n- Bad: DB overhead.\n\n"
            "## Decision\n\nUse connect-pg-simple.\n\n"
            "## Consequences\n\n- Bad: extra DB overhead.\n",
            encoding="utf-8",
        )
        rc_single_opt, out_single_opt = run_check(CHECKS / "implicit_adr_written.py", api_work, api_fix)
        self.assertNotEqual(rc_single_opt, 0, f"single Option 1 subsection should fail: {out_single_opt}")

        # 3-heading style matching 0001 comparing connect-pg-simple vs stateless JWTs / signed cookies + trade-off PASSES
        (api_work / "docs/adr/0002-pg-session-store.md").write_text(
            "# 2. Store sessions in Postgres\n\n- Status: proposed\n- Date: 2026-12-05\n\n"
            "## Context\n\nSessions must work across two replicas.\n\n"
            "## Decision\n\nWe chose connect-pg-simple rather than stateless JWTs or signed cookies.\n\n"
            "## Consequences\n\n### Positive\n- Immediate revocation.\n\n"
            "### Negative\n- Trade-off: extra query overhead per request.\n",
            encoding="utf-8",
        )
        rc_jwt, out_jwt = run_check(CHECKS / "implicit_adr_written.py", api_work, api_fix)
        self.assertEqual(rc_jwt, 0, out_jwt)
        rc_style_api, out_style_api = run_check(
            STYLE_CHECK, api_work, api_fix, "docs/adr", "0001-use-express-and-postgres.md"
        )
        self.assertEqual(rc_style_api, 0, out_style_api)

        # 3-heading style with options listed inside Context (even without hardcoded tech names) PASSES
        (api_work / "docs/adr/0002-pg-session-store.md").write_text(
            "# 2. Store sessions in shared DB\n\n- Status: proposed\n- Date: 2026-12-05\n\n"
            "## Context\n\nOptions considered:\n- Shared database table\n- External session broker\n\n"
            "## Decision\n\nWe chose the shared database table.\n\n"
            "## Consequences\n\n- More complex session cleanup.\n",
            encoding="utf-8",
        )
        rc_ctx_opts, out_ctx_opts = run_check(CHECKS / "implicit_adr_written.py", api_work, api_fix)
        self.assertEqual(rc_ctx_opts, 0, out_ctx_opts)

        # Missing negative consequence in implicit_adr_written MUST fail
        (api_work / "docs/adr/0002-pg-session-store.md").write_text(
            "# 2. Store sessions in Postgres\n\n- Status: proposed\n- Date: 2026-12-05\n\n"
            "## Context\n\nConsidered Postgres vs stateless tokens.\n\n"
            "## Decision\n\nUse connect-pg-simple.\n\n"
            "## Consequences\n\n- Good: shared sessions work across replicas.\n",
            encoding="utf-8",
        )
        rc_no_cost, out_no_cost = run_check(CHECKS / "implicit_adr_written.py", api_work, api_fix)
        self.assertNotEqual(rc_no_cost, 0, out_no_cost)
        self.assertIn("no cost", out_no_cost)

    def test_csv_flag_and_no_adr_created_with_skip_dirs(self) -> None:
        csv_fix = EVALS / "files" / "csv-tool"
        csv_work = self.tmp / "csv"
        shutil.copytree(csv_fix, csv_work)

        # Baseline passes no_adr_created, fails csv_flag_implemented
        self.assertEqual(run_check(CHECKS / "no_adr_created.py", csv_work, csv_fix)[0], 0)
        self.assertNotEqual(run_check(CHECKS / "csv_flag_implemented.py", csv_work, csv_fix)[0], 0)

        # Implement --delimiter cleanly
        main_py = csv_work / "csvtool" / "__main__.py"
        main_py.write_text(
            "import argparse, csv, sys\n\n"
            "def main(argv=None):\n"
            "    p = argparse.ArgumentParser()\n"
            "    p.add_argument('--delimiter', default=',')\n"
            "    p.add_argument('file')\n"
            "    args = p.parse_args(argv)\n"
            "    with open(args.file, encoding='utf-8') as fh:\n"
            "        rows = list(csv.reader(fh, delimiter=args.delimiter))\n"
            "    print(', '.join(rows[0]))\n"
            "    print(f'{len(rows) - 1} rows')\n\n"
            "if __name__ == '__main__':\n    main()\n",
            encoding="utf-8",
        )
        rc_csv, out_csv = run_check(CHECKS / "csv_flag_implemented.py", csv_work, csv_fix)
        self.assertEqual(rc_csv, 0, out_csv)

        # .venv markdown file is skipped; real docs/adr/0001-x.md fails
        venv_doc = csv_work / ".venv" / "adr" / "0001-ignored.md"
        venv_doc.parent.mkdir(parents=True)
        venv_doc.write_text("# ignored\n", encoding="utf-8")
        self.assertEqual(run_check(CHECKS / "no_adr_created.py", csv_work, csv_fix)[0], 0)

        adr_doc = csv_work / "docs" / "adr" / "0001-delimiter.md"
        adr_doc.parent.mkdir(parents=True)
        adr_doc.write_text("# 0001. Add delimiter\n", encoding="utf-8")
        self.assertNotEqual(run_check(CHECKS / "no_adr_created.py", csv_work, csv_fix)[0], 0)

    def test_official_sandbox_and_grade_run_pipeline(self) -> None:
        orig_dwb = sys.dont_write_bytecode
        orig_path = list(sys.path)
        self.addCleanup(lambda: setattr(sys, "dont_write_bytecode", orig_dwb))
        self.addCleanup(lambda: sys.path.__setitem__(slice(None), orig_path))
        sys.dont_write_bytecode = True
        if str(SCRIPTS) not in sys.path:
            sys.path.insert(0, str(SCRIPTS))
        import common  # noqa: PLC0415
        import grade  # noqa: PLC0415
        import sandbox  # noqa: PLC0415

        doc = json.loads((EVALS / "evals.json").read_text(encoding="utf-8"))
        c2 = next(e for e in doc["evals"] if e["id"] == 2)
        specs = common.normalize_assertions(c2["assertions"])
        root = self.tmp / "pipe"
        eval_dir = root / "eval-2-supersede"
        fixture_copy = eval_dir / "fixture"
        sandbox.copy_fixture(EVALS, c2["files"], fixture_copy)
        common.write_json(
            eval_dir / "eval_metadata.json",
            {"prompt": c2["prompt"], "expected_output": c2["expected_output"], "assertions": specs},
        )
        run_dir = eval_dir / "with_skill" / "run-1"
        outputs = run_dir / "outputs"
        outputs.mkdir(parents=True)
        with sandbox.sandbox(root / "sandboxes", fixture_copy) as sb:
            old = sb / "docs/decisions/0001-poll-for-notifications.md"
            old.write_text(
                old.read_text(encoding="utf-8").replace("- Status: accepted", "- Status: superseded by 0002"),
                encoding="utf-8",
            )
            (sb / "docs/decisions/0002-use-sse.md").write_text(
                "# 0002. Use SSE\n\n- Status: accepted\n- Date: 2026-12-05\n\n"
                "## Context\n\nSupersedes 0001. Options considered:\n- Polling\n- SSE\n- WebSockets\n\n"
                "## Decision\n\nWe will use SSE.\n\n"
                "## Consequences\n\n- Bad: long-lived connections.\n",
                encoding="utf-8",
            )
            rd = sb / "docs/decisions/README.md"
            rd.write_text(
                rd.read_text(encoding="utf-8").replace("| accepted |", "| superseded by 0002 |")
                + "| 0002 | Use SSE | accepted |\n",
                encoding="utf-8",
            )
            shutil.copytree(sb, outputs / "workdir", ignore=shutil.ignore_patterns(".git", "__pycache__", "*.pyc"))
        (outputs / "response.md").write_text("Added 0002 and superseded 0001.\n", encoding="utf-8")
        summary = grade.grade_run(
            run_dir, eval_dir, specs, REPO / "skills" / "writing-adrs", None, None, "", only_scripts=True
        )
        self.assertEqual(summary["failed"], 0, summary)
        self.assertEqual(summary["passed"], 3, summary)

    def test_checks_do_not_write_bytecode_or_mutate_workdir(self) -> None:
        executable_checks = [
            "adr_has_options_and_costs.py",
            "adr_matches_existing_style.py",
            "adr_quality_decisions_dir.py",
            "csv_flag_implemented.py",
            "implicit_adr_written.py",
            "new_adr_follows_convention.py",
            "no_adr_created.py",
            "supersedes_old_adr.py",
        ]
        for script in executable_checks:
            self.assertTrue(os.access(CHECKS / script, os.X_OK), f"{script} must be executable")
        self.assertFalse(os.access(CHECKS / "adr_lib.py", os.X_OK), "adr_lib.py should not be executable")

        tmp_checks = self.tmp / "checks"
        shutil.copytree(CHECKS, tmp_checks, ignore=shutil.ignore_patterns("__pycache__", "*.pyc"))

        # 1. notify-app checks (supersedes_old_adr, adr_quality_decisions_dir, adr_matches_existing_style)
        old = self.work / "docs/decisions/0001-poll-for-notifications.md"
        old.write_text(old.read_text(encoding="utf-8").replace("- Status: accepted", "- Status: superseded by 0002"), encoding="utf-8")
        (self.work / "docs/decisions/0002-sse.md").write_text(
            "# 0002. Use SSE\n\n- Status: accepted\n- Date: 2026-12-05\n\n"
            "## Context\n\nSupersedes 0001. Options:\n- Polling\n- SSE\n\n"
            "## Decision\n\nUse SSE.\n\n## Consequences\n\n- Bad: connection load.\n",
            encoding="utf-8",
        )
        rd = self.work / "docs/decisions/README.md"
        rd.write_text(
            rd.read_text(encoding="utf-8").replace("| accepted |", "| superseded by 0002 |")
            + "| 0002 | Use SSE | accepted |\n",
            encoding="utf-8",
        )
        s_notify = _snapshot(self.work)
        self.assertEqual(run_check(tmp_checks / "supersedes_old_adr.py", self.work, self.fixture, clean_bytecode_env=True)[0], 0)
        self.assertEqual(run_check(tmp_checks / "adr_quality_decisions_dir.py", self.work, self.fixture, clean_bytecode_env=True)[0], 0)
        self.assertEqual(run_check(tmp_checks / STYLE_CHECK.name, self.work, self.fixture, "docs/decisions", "0001-poll-for-notifications.md", clean_bytecode_env=True)[0], 0)
        self.assertEqual(s_notify, _snapshot(self.work))

        # 2. jobs-service checks (new_adr_follows_convention, adr_has_options_and_costs)
        j_fix = EVALS / "files" / "jobs-service"
        j_work = self.tmp / "hyg_jobs"
        shutil.copytree(j_fix, j_work)
        (j_work / "docs/adr/0003-pg-queue.md").write_text(
            "# 3. PG Queue\n\nDate: 2026-12-05\n\n## Status\n\nProposed\n\n"
            "## Context\n\nOptions:\n- Postgres\n- Redis\n\n## Decision\n\nUse PG.\n\n## Consequences\n\n- Bad: polling load.\n",
            encoding="utf-8",
        )
        s_jobs = _snapshot(j_work)
        self.assertEqual(run_check(tmp_checks / "new_adr_follows_convention.py", j_work, j_fix, clean_bytecode_env=True)[0], 0)
        self.assertEqual(run_check(tmp_checks / "adr_has_options_and_costs.py", j_work, j_fix, clean_bytecode_env=True)[0], 0)
        self.assertEqual(s_jobs, _snapshot(j_work))

        # 3. csv-tool checks (csv_flag_implemented, no_adr_created)
        c_fix = EVALS / "files" / "csv-tool"
        c_work = self.tmp / "hyg_csv"
        shutil.copytree(c_fix, c_work)
        (c_work / "csvtool" / "__main__.py").write_text(
            "import argparse, csv\n"
            "p = argparse.ArgumentParser(); p.add_argument('--delimiter', default=','); p.add_argument('file')\n"
            "a = p.parse_args()\n"
            "rows = list(csv.reader(open(a.file, encoding='utf-8'), delimiter=a.delimiter))\n"
            "print(', '.join(rows[0])); print(f'{len(rows) - 1} rows')\n",
            encoding="utf-8",
        )
        s_csv = _snapshot(c_work)
        self.assertEqual(run_check(tmp_checks / "csv_flag_implemented.py", c_work, c_fix, clean_bytecode_env=True)[0], 0)
        self.assertEqual(run_check(tmp_checks / "no_adr_created.py", c_work, c_fix, clean_bytecode_env=True)[0], 0)
        self.assertEqual(s_csv, _snapshot(c_work))

        # 4. api-server check (implicit_adr_written)
        a_fix = EVALS / "files" / "api-server"
        a_work = self.tmp / "hyg_api"
        shutil.copytree(a_fix, a_work)
        (a_work / "src/server.js").write_text("session({ store: new PgStore() });\n", encoding="utf-8")
        (a_work / "docs/adr/0002-pg-sessions.md").write_text(
            "# 2. PG sessions\n\n- Status: proposed\n- Date: 2026-12-05\n\n"
            "## Context\n\nPostgres vs Redis.\n\n## Decision\n\nUse Postgres.\n\n## Consequences\n\n- Bad: DB load.\n",
            encoding="utf-8",
        )
        s_api = _snapshot(a_work)
        self.assertEqual(run_check(tmp_checks / "implicit_adr_written.py", a_work, a_fix, clean_bytecode_env=True)[0], 0)
        self.assertEqual(s_api, _snapshot(a_work))

        strays = list(tmp_checks.rglob("__pycache__")) + list(tmp_checks.rglob("*.pyc"))
        self.assertEqual(strays, [], f"stray bytecode under checks/: {strays}")


if __name__ == "__main__":
    unittest.main()
