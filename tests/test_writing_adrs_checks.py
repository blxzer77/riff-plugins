"""Validates the writing-adrs style-fidelity check on untouched fixtures, matching ADRs,
and known heading/metadata drift near-misses."""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
EVALS = REPO / "evals" / "writing-adrs"
CHECK = EVALS / "checks" / "adr_matches_existing_style.py"


def run_check(workdir: Path, fixture: Path, *args: str) -> tuple[int, str]:
    env = dict(os.environ, EVAL_WORKDIR=str(workdir), EVAL_FIXTURE=str(fixture))
    proc = subprocess.run([sys.executable, str(CHECK), *args], env=env, capture_output=True, text=True)
    return proc.returncode, (proc.stdout + proc.stderr).strip()


class WritingAdrsStyleCheckTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="adr-style-test-"))
        self.fixture = EVALS / "files" / "notify-app"
        self.work = self.tmp / "work"
        shutil.copytree(self.fixture, self.work)

    def tearDown(self) -> None:
        shutil.rmtree(self.tmp, ignore_errors=True)

    def test_untouched_fixture_fails(self) -> None:
        rc, out = run_check(self.work, self.fixture, "docs/decisions", "0001-poll-for-notifications.md")
        self.assertNotEqual(rc, 0)
        self.assertIn("expected exactly 1 new ADR", out)

    def test_exact_three_heading_bullet_match_passes(self) -> None:
        (self.work / "docs/decisions/0002-sse-notifications.md").write_text(
            "# 0002. Use SSE for dashboard notifications\n\n"
            "- Status: accepted\n"
            "- Date: 2026-12-03\n\n"
            "## Context\n\nPolling lags at 2k users. Options considered: SSE vs WebSockets.\n\n"
            "## Decision\n\nWe will move to SSE from a small Node service, superseding 0001.\n\n"
            "## Consequences\n\n- Good: instant updates.\n- Bad: long-lived connection ops.\n",
            encoding="utf-8",
        )
        rc, out = run_check(self.work, self.fixture, "docs/decisions", "0001-poll-for-notifications.md")
        self.assertEqual(rc, 0, out)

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
        rc, out = run_check(self.work, self.fixture, "docs/decisions", "0001-poll-for-notifications.md")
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
        rc, out = run_check(self.work, self.fixture, "docs/decisions", "0001-poll-for-notifications.md")
        self.assertNotEqual(rc, 0)
        self.assertIn("frontmatter", out)


if __name__ == "__main__":
    unittest.main()
