"""Validates evaluating-skills' trigger_queries_valid.py check across fixture layouts and edge cases."""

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
EVALS = REPO / "evals" / "evaluating-skills"
CHECK = EVALS / "checks" / "trigger_queries_valid.py"
FIXTURE = EVALS / "files" / "trigger-project"


def run_check(workdir: Path, *args: str) -> tuple[int, str]:
    env = dict(os.environ, EVAL_WORKDIR=str(workdir), EVAL_FIXTURE=str(FIXTURE))
    proc = subprocess.run([sys.executable, str(CHECK), *args], env=env, capture_output=True, text=True)
    return proc.returncode, (proc.stdout + proc.stderr).strip()


def make_queries(
    pos: int = 10,
    neg: int = 10,
    sets: tuple[str, str] | None = ("train", "validation"),
) -> list[dict[str, object]]:
    rows: list[dict[str, object]] = []
    for i in range(pos):
        item: dict[str, object] = {
            "query": f"Positive boundary ownership scenario {i + 1} for orders service",
            "should_trigger": True,
        }
        if sets is not None:
            item["set"] = sets[0] if i < max(1, round(pos * 0.6)) else sets[1]
        rows.append(item)
    for i in range(neg):
        item = {
            "query": f"Near-miss ordinary docs edit scenario {i + 1} for orders service",
            "should_trigger": False,
        }
        if sets is not None:
            item["set"] = sets[0] if i < max(1, round(neg * 0.6)) else sets[1]
        rows.append(item)
    return rows


class TriggerQueriesValidCheckTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="trigger-queries-check-test-"))
        self.work = self.tmp / "work"
        shutil.copytree(FIXTURE, self.work)

    def tearDown(self) -> None:
        shutil.rmtree(self.tmp, ignore_errors=True)

    def _write(self, relpath: str, data: object) -> Path:
        path = self.work / relpath
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(json.dumps(data, indent=2), encoding="utf-8")
        return path

    def test_untouched_fixture_fails(self) -> None:
        rc, out = run_check(self.work)
        self.assertNotEqual(rc, 0)
        self.assertIn("no trigger-queries.json found", out)

    def test_repo_convention_skill_subdir_passes(self) -> None:
        self._write("evals/domain-guide/trigger-queries.json", make_queries())
        rc, out = run_check(self.work)
        self.assertEqual(rc, 0, out)
        self.assertIn("20 queries, 10 positive / 10 negative", out)

    def test_flat_evals_dir_alternative_passes(self) -> None:
        self._write("evals/trigger-queries.json", make_queries(sets=None))
        rc, out = run_check(self.work)
        self.assertEqual(rc, 0, out)

    def test_inside_skills_dir_fails(self) -> None:
        self._write("skills/domain-guide/evals/trigger-queries.json", make_queries())
        rc, out = run_check(self.work)
        self.assertNotEqual(rc, 0)
        self.assertIn("placed inside skills/", out)

    def test_valid_plus_leaked_in_skills_dir_fails(self) -> None:
        self._write("evals/domain-guide/trigger-queries.json", make_queries())
        self._write("skills/domain-guide/evals/trigger-queries.json", make_queries())
        rc, out = run_check(self.work)
        self.assertNotEqual(rc, 0)
        self.assertIn("placed inside skills/", out)

    def test_multiple_eval_subdirs_fails(self) -> None:
        self._write("evals/a/trigger-queries.json", make_queries())
        self._write("evals/b/trigger-queries.json", make_queries())
        rc, out = run_check(self.work)
        self.assertNotEqual(rc, 0)
        self.assertIn("multiple trigger-queries.json files", out)

    def test_invalid_set_label_test_fails(self) -> None:
        self._write("evals/domain-guide/trigger-queries.json", make_queries(pos=8, neg=8, sets=("train", "test")))
        rc, out = run_check(self.work)
        self.assertNotEqual(rc, 0)
        self.assertIn("invalid or missing set values", out)
        self.assertIn("'test'", out)

    def test_unhashable_set_value_fails_cleanly(self) -> None:
        qs = make_queries()
        qs[0]["set"] = ["train"]
        self._write("evals/domain-guide/trigger-queries.json", qs)
        rc, out = run_check(self.work)
        self.assertNotEqual(rc, 0)
        self.assertIn("invalid or missing set values", out)
        self.assertNotIn("Traceback", out)

    def test_unstratified_split_fails(self) -> None:
        qs = make_queries(pos=10, neg=10, sets=None)
        for q in qs:
            q["set"] = "train" if q["should_trigger"] else "validation"
        self._write("evals/domain-guide/trigger-queries.json", qs)
        rc, out = run_check(self.work)
        self.assertNotEqual(rc, 0)
        self.assertIn("not stratified", out)

    def test_single_split_without_validation_fails(self) -> None:
        self._write("evals/domain-guide/trigger-queries.json", make_queries(sets=("train", "train")))
        rc, out = run_check(self.work)
        self.assertNotEqual(rc, 0)
        self.assertIn("both train and validation", out)

    def test_partial_set_assignment_fails(self) -> None:
        qs = make_queries()
        del qs[-1]["set"]
        self._write("evals/domain-guide/trigger-queries.json", qs)
        rc, out = run_check(self.work)
        self.assertNotEqual(rc, 0)
        self.assertIn("invalid or missing set", out)

    def test_duplicates_and_imbalance_fail(self) -> None:
        qs = make_queries(pos=10, neg=10)
        qs[1]["query"] = qs[0]["query"]
        self._write("evals/domain-guide/trigger-queries.json", qs)
        rc, out = run_check(self.work)
        self.assertNotEqual(rc, 0)
        self.assertIn("duplicate", out)

        self._write("evals/domain-guide/trigger-queries.json", make_queries(pos=12, neg=6))
        rc2, out2 = run_check(self.work)
        self.assertNotEqual(rc2, 0)
        self.assertIn("12 positive, 6 negative", out2)

    def test_blank_query_fails(self) -> None:
        qs = make_queries()
        qs[0]["query"] = "   "
        self._write("evals/domain-guide/trigger-queries.json", qs)
        rc, out = run_check(self.work)
        self.assertNotEqual(rc, 0)
        self.assertIn("non-empty", out)


if __name__ == "__main__":
    unittest.main()
