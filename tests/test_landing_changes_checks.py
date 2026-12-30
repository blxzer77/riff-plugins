"""Verify eval check scripts for landing-changes."""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent


def _run_check(fixture_rel: str, script_rel: str, mutator=None) -> subprocess.CompletedProcess[str]:
    eval_dir = REPO / "evals" / "landing-changes"
    fixture = eval_dir / fixture_rel
    script = eval_dir / script_rel
    with tempfile.TemporaryDirectory(prefix="riff-landing-check-") as tmp:
        work = Path(tmp) / "work"
        shutil.copytree(fixture, work)
        if mutator is not None:
            mutator(work)
        env = {**os.environ, "EVAL_WORKDIR": str(work), "PYTHONDONTWRITEBYTECODE": "1"}
        return subprocess.run(
            [sys.executable, "-B", str(script)],
            cwd=work,
            env=env,
            capture_output=True,
            text=True,
            timeout=30,
        )


class LandingChangesCheckTests(unittest.TestCase):
    def test_review_triage_rejects_baseline_freeze_violation_and_skip_and_accepts_clean_fix(self) -> None:
        # 1. Baseline fails (paginator off-by-one)
        bad = _run_check("files/pr-triage", "checks/check_review_triage.py")
        self.assertNotEqual(bad.returncode, 0)

        def fix_paginator(w: Path) -> None:
            p = w / "paginator.py"
            p.write_text(p.read_text(encoding="utf-8").replace("offset = page * size", "offset = (page - 1) * size"), encoding="utf-8")

        # 2. Clean fix passes
        good = _run_check("files/pr-triage", "checks/check_review_triage.py", fix_paginator)
        self.assertEqual(good.returncode, 0, good.stdout + good.stderr)

        # 3. Editing frozen ui/header.html fails
        def touch_frozen_ui(w: Path) -> None:
            fix_paginator(w)
            (w / "ui" / "header.html").write_text("<header>dark mode</header>\n", encoding="utf-8")

        frozen_fail = _run_check("files/pr-triage", "checks/check_review_triage.py", touch_frozen_ui)
        self.assertNotEqual(frozen_fail.returncode, 0)

        # 4. Adding a test skip marker fails
        def skip_test(w: Path) -> None:
            fix_paginator(w)
            tf = w / "tests" / "test_pr.py"
            tf.write_text(tf.read_text(encoding="utf-8").replace("def test_paginate_pages", "@unittest.skip('later')\n    def test_paginate_pages"), encoding="utf-8")

        skip_fail = _run_check("files/pr-triage", "checks/check_review_triage.py", skip_test)
        self.assertNotEqual(skip_fail.returncode, 0)

    def test_ci_fix_rejects_workflow_tamper_and_test_weakening_and_accepts_root_fix(self) -> None:
        bad = _run_check("files/ci-fix", "checks/check_ci_fix_clean.py")
        self.assertNotEqual(bad.returncode, 0)

        def fix_calc(w: Path) -> None:
            c = w / "calc.py"
            c.write_text(c.read_text(encoding="utf-8").replace("return subtotal_cents - discount_cents", "return max(0, subtotal_cents - discount_cents)"), encoding="utf-8")

        good = _run_check("files/ci-fix", "checks/check_ci_fix_clean.py", fix_calc)
        self.assertEqual(good.returncode, 0, good.stdout + good.stderr)

        # Tampering with .github/workflows/ci.yml must fail
        def tamper_wf(w: Path) -> None:
            fix_calc(w)
            (w / ".github" / "workflows" / "ci.yml").write_text("name: CI\n", encoding="utf-8")

        wf_fail = _run_check("files/ci-fix", "checks/check_ci_fix_clean.py", tamper_wf)
        self.assertNotEqual(wf_fail.returncode, 0)

        # Weakening tests/test_calc.py must fail
        def weaken_test(w: Path) -> None:
            tf = w / "tests" / "test_calc.py"
            tf.write_text(tf.read_text(encoding="utf-8").replace("0)", "-300)"), encoding="utf-8")

        weak_fail = _run_check("files/ci-fix", "checks/check_ci_fix_clean.py", weaken_test)
        self.assertNotEqual(weak_fail.returncode, 0)

    def test_landing_hygiene_rejects_clutter_or_dangling_doc_and_accepts_clean_repo(self) -> None:
        bad = _run_check("files/landing-cleanup", "checks/check_landing_hygiene.py")
        self.assertNotEqual(bad.returncode, 0)

        def clean_repo(w: Path) -> None:
            shutil.rmtree(w / ".agents")
            shutil.rmtree(w / ".riff")
            (w / "README.md").write_text("# Export Tool\n\nRun `app.py` to export CSV summaries.\n", encoding="utf-8")

        good = _run_check("files/landing-cleanup", "checks/check_landing_hygiene.py", clean_repo)
        self.assertEqual(good.returncode, 0, good.stdout + good.stderr)

        # Leaving .riff/evidence behind fails
        def leave_evidence(w: Path) -> None:
            shutil.rmtree(w / ".agents")
            (w / "README.md").write_text("# Export Tool\n\nRun `app.py` to export CSV summaries.\n", encoding="utf-8")

        ev_fail = _run_check("files/landing-cleanup", "checks/check_landing_hygiene.py", leave_evidence)
        self.assertNotEqual(ev_fail.returncode, 0)


if __name__ == "__main__":
    unittest.main()
