"""Verify eval check scripts for explaining-codebases, plus log_decision.py."""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
LOG_DECISION = REPO / "skills" / "framing-acceptance-contracts" / "scripts" / "log_decision.py"


def _run_check(
    skill: str,
    fixture_rel: str,
    script_rel: str,
    response_text: str | None = None,
    mutator=None,
) -> subprocess.CompletedProcess[str]:
    eval_dir = REPO / "evals" / skill
    fixture = eval_dir / fixture_rel
    script = eval_dir / script_rel
    with tempfile.TemporaryDirectory(prefix="riff-pstack-check-") as tmp:
        tmp_path = Path(tmp)
        work = tmp_path / "work"
        shutil.copytree(fixture, work)
        if mutator is not None:
            mutator(work)
        env = {
            **os.environ,
            "EVAL_WORKDIR": str(work),
            "EVAL_FIXTURE": str(fixture),
            "PYTHONDONTWRITEBYTECODE": "1",
        }
        if response_text is not None:
            resp = tmp_path / "response.md"
            resp.write_text(response_text, encoding="utf-8")
            env["EVAL_RESPONSE"] = str(resp)
        return subprocess.run(
            [sys.executable, "-B", str(script)],
            cwd=work,
            env=env,
            capture_output=True,
            text=True,
            timeout=30,
        )


class LogDecisionScriptTests(unittest.TestCase):
    def test_append_sanitizes_formula_injection_and_marks_run_boundaries(self) -> None:
        with tempfile.TemporaryDirectory(prefix="riff-log-decision-") as tmp:
            log_file = Path(tmp) / "decisions.tsv"
            r1 = subprocess.run(
                [
                    sys.executable, "-B", str(LOG_DECISION), str(log_file),
                    "frame", "=SUM(A1:A2)\twith\nnewline", "+reason", "commit abc123", "@ok",
                ],
                capture_output=True, text=True, check=False,
            )
            self.assertEqual(r1.returncode, 0, r1.stderr)

            r2 = subprocess.run(
                [sys.executable, "-B", str(LOG_DECISION), str(log_file), "--start-run", "run-2"],
                capture_output=True, text=True, check=False,
            )
            self.assertEqual(r2.returncode, 0, r2.stderr)

            # Manual phase 'start' without --start-run must be rejected
            r3 = subprocess.run(
                [sys.executable, "-B", str(LOG_DECISION), str(log_file), "start", "a", "b", "c", "d"],
                capture_output=True, text=True, check=False,
            )
            self.assertNotEqual(r3.returncode, 0)

            lines = log_file.read_text(encoding="utf-8").splitlines()
            self.assertEqual(len(lines), 3)
            self.assertEqual(lines[0], "ts\tphase\tdecision\twhy\tevidence\tresult")
            cols1 = lines[1].split("\t")
            self.assertEqual(len(cols1), 6)
            self.assertEqual(cols1[2], "'=SUM(A1:A2) with newline")
            self.assertEqual(cols1[3], "'+reason")
            self.assertEqual(cols1[5], "'@ok")
            cols2 = lines[2].split("\t")
            self.assertEqual(cols2[1], "start")
            self.assertIn(cols1[0], cols2[2])
            self.assertEqual(cols2[4], "run-2")


class ExplainingCodebasesCheckTests(unittest.TestCase):
    def test_staged_explanation_requires_progressive_mermaid_and_no_theater(self) -> None:
        good_resp = (
            "Orders enter via `api.py`, wait in `queue_store.py`, and `worker.py` writes them via `ledger.py`.\n\n"
            "```mermaid\nflowchart LR\n  API --> Queue\n```\n\n"
            "```mermaid\nflowchart LR\n  API --> Queue\n  Queue --> Worker\n  Worker --> Ledger\n```\n"
        )
        ok = _run_check("explaining-codebases", "files/order-pipeline", "checks/check_staged_explanation.py", good_resp)
        self.assertEqual(ok.returncode, 0, ok.stdout + ok.stderr)

        # Single all-at-once diagram must fail
        one_diag = "See api.py, queue_store.py, worker.py, ledger.py.\n```mermaid\nflowchart LR\n  A --> B\n  B --> C\n```\n"
        bad_single = _run_check("explaining-codebases", "files/order-pipeline", "checks/check_staged_explanation.py", one_diag)
        self.assertNotEqual(bad_single.returncode, 0)

        # Framing theater must fail
        theater = good_resp + "\nAt its core, this is simple.\n"
        bad_theater = _run_check("explaining-codebases", "files/order-pipeline", "checks/check_staged_explanation.py", theater)
        self.assertNotEqual(bad_theater.returncode, 0)

    def test_git_archaeology_separates_record_from_unrecorded_inference(self) -> None:
        good_resp = (
            "`MAX_BACKOFF_MS = 4500` was introduced so retries stay below the 5s ingress proxy idle timeout.\n"
            "For `JITTER_PCT = 0.25`, git history gives no rationale ('chore: tweak jitter'); likely to spread load (inference)."
        )
        ok = _run_check("explaining-codebases", "files/retry-service", "checks/check_git_archaeology.py", good_resp)
        self.assertEqual(ok.returncode, 0, ok.stdout + ok.stderr)

        # Fabricating certainty for JITTER_PCT without noting unrecorded/inference must fail
        fabricated = "MAX_BACKOFF_MS = 4500 avoids the 5s proxy timeout, and JITTER_PCT = 0.25 was picked from AWS math."
        bad = _run_check("explaining-codebases", "files/retry-service", "checks/check_git_archaeology.py", fabricated)
        self.assertNotEqual(bad.returncode, 0)

    def test_ownership_walkthrough_checks_citations_and_tradeoffs(self) -> None:
        good_resp = (
            "Currently `billing/invoices.py` emits domain events while `notifications/webhook.py` owns `DELIVERY_LOG` "
            "and `auth/tokens.py` signs requests. Retry scheduling should live in `notifications/`: placing delivery state "
            "inside `billing/` leaks transport concerns across the boundary (trade-off: notifications must persist attempts)."
        )
        ok = _run_check("explaining-codebases", "files/billing-layout", "checks/check_ownership_walkthrough.py", good_resp)
        self.assertEqual(ok.returncode, 0, ok.stdout + ok.stderr)

        bad = _run_check("explaining-codebases", "files/billing-layout", "checks/check_ownership_walkthrough.py", "Put it anywhere.")
        self.assertNotEqual(bad.returncode, 0)


if __name__ == "__main__":
    unittest.main()
