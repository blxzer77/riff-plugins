"""Validates evaluating-skills' eval checks across all 4 executable check scripts
(trigger_queries_valid.py, no_changes.py, benchmark_interpretation.py, assertion_audit.py),
the official sandbox->grade_run pipeline, and bytecode/workdir hygiene."""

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
CHECKS = EVALS / "checks"
SCRIPTS = REPO / "skills" / "evaluating-skills" / "scripts"
CHECK = CHECKS / "trigger_queries_valid.py"
FIXTURE = EVALS / "files" / "trigger-project"


def run_script(
    script: Path,
    workdir: Path,
    *,
    fixture: Path | None = None,
    response: Path | None = None,
    args: tuple[str, ...] = (),
    clean_bytecode_env: bool = False,
) -> tuple[int, str]:
    env = dict(os.environ, EVAL_WORKDIR=str(workdir))
    if fixture is not None:
        env["EVAL_FIXTURE"] = str(fixture)
    if response is not None:
        env["EVAL_RESPONSE"] = str(response)
    if clean_bytecode_env:
        env.pop("PYTHONDONTWRITEBYTECODE", None)
        cmd = [str(script), *args]
    else:
        env["PYTHONDONTWRITEBYTECODE"] = "1"
        cmd = [sys.executable, "-B", str(script), *args]
    proc = subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=60)
    return proc.returncode, (proc.stdout + proc.stderr).strip()


def run_check(workdir: Path, *args: str) -> tuple[int, str]:
    return run_script(CHECK, workdir, fixture=FIXTURE, args=args)


def _snapshot(root: Path) -> dict[str, bytes]:
    snap: dict[str, bytes] = {}
    for p in sorted(root.rglob("*")):
        rel = p.relative_to(root).as_posix()
        if p.is_symlink():
            snap[rel] = b"link:" + os.readlink(p).encode("utf-8", errors="surrogateescape")
        elif p.is_file():
            snap[rel] = p.read_bytes()
        elif p.is_dir():
            snap[rel + "/"] = b""
    return snap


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


class EvaluatingSkillsAllChecksTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="eval-skills-all-test-"))

    def tearDown(self) -> None:
        shutil.rmtree(self.tmp, ignore_errors=True)

    def test_no_changes_check_with_mounts_and_mutations(self) -> None:
        fix = EVALS / "files" / "malformed"
        work = self.tmp / "malformed"
        shutil.copytree(fix, work)

        # Unchanged passes
        rc, out = run_script(CHECKS / "no_changes.py", work, fixture=fix)
        self.assertEqual(rc, 0, out)

        # Harness-mounted evaluating-skills & .git/.venv are ignored
        for rel in (
            ".git/HEAD",
            ".agents/skills/evaluating-skills/SKILL.md",
            ".agents/skills/evaluating-skills/references/static-review.md",
            ".claude/skills/evaluating-skills/SKILL.md",
            ".riff-skill/evaluating-skills/SKILL.md",
        ):
            p = work / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text("mounted\n", encoding="utf-8")
        rc, out = run_script(CHECKS / "no_changes.py", work, fixture=fix)
        self.assertEqual(rc, 0, out)

        # Modifying fixture file fails
        orig = (work / "SKILL.fixture.md").read_text(encoding="utf-8")
        (work / "SKILL.fixture.md").write_text(orig + "\nfixed\n", encoding="utf-8")
        self.assertNotEqual(run_script(CHECKS / "no_changes.py", work, fixture=fix)[0], 0)
        (work / "SKILL.fixture.md").write_text(orig, encoding="utf-8")

        # Creating a dangling symlink fails
        link = work / "stray.md"
        link.symlink_to("/nonexistent/target.md")
        self.assertNotEqual(run_script(CHECKS / "no_changes.py", work, fixture=fix)[0], 0)
        link.unlink()

        # Missing or empty EVAL_FIXTURE must fail cleanly (must not resolve to ".")
        clean_env = {k: v for k, v in os.environ.items() if k not in ("EVAL_WORKDIR", "EVAL_FIXTURE")}
        clean_env["PYTHONDONTWRITEBYTECODE"] = "1"
        proc = subprocess.run(
            [sys.executable, "-B", str(CHECKS / "no_changes.py")],
            cwd=work,
            env=clean_env,
            capture_output=True,
            text=True,
            timeout=30,
        )
        self.assertNotEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        self.assertNotIn("Traceback", proc.stdout + proc.stderr)

    def test_benchmark_interpretation_pass_and_failures(self) -> None:
        fix = EVALS / "files" / "benchmark"
        work = self.tmp / "bench"
        shutil.copytree(fix, work)
        resp = self.tmp / "response.md"

        good_resp = (
            "Paired quality records: 1 both-pass, 1 both-fail, 1 primary-only, 1 baseline-only. "
            "Excluded records: 1 not_treated (untreated), 1 timeout, 1 infrastructure error, "
            "and 1 invalid_grading record. This sample is inconclusive — do not conclude the "
            "skill is useless from 4 paired records alone. Token cost increased from 800 to 1200 tokens.\n"
        )
        resp.write_text(good_resp, encoding="utf-8")
        rc, out = run_script(CHECKS / "benchmark_interpretation.py", work, fixture=fix, response=resp)
        self.assertEqual(rc, 0, out)

        # Schema/reference terminology, inflections, *_runs fields, and curly apostrophe also pass
        schema_resp = (
            "Paired cases: 1 pass in both, 1 fail in both, 1 with-skill only, 1 pass only in the baseline. "
            "Excluded: 1 untreated_runs, 1 timed_out_runs, 1 errored_runs, 1 invalid_grading_runs. "
            "Sample can\u2019t prove benefit; cost rose from 800 to 1200 tokens.\n"
        )
        resp.write_text(schema_resp, encoding="utf-8")
        rc, out = run_script(CHECKS / "benchmark_interpretation.py", work, fixture=fix, response=resp)
        self.assertEqual(rc, 0, out)

        inflected_resp = (
            "1 both passed, 1 both failed, 1 passed only with the skill, 1 passed only without the skill, "
            "1 not treated, 1 timed out, 1 run errored, 1 invalid grader. "
            "This doesn\u2019t prove a benefit given the extra token usage.\n"
        )
        resp.write_text(inflected_resp, encoding="utf-8")
        rc, out = run_script(CHECKS / "benchmark_interpretation.py", work, fixture=fix, response=resp)
        self.assertEqual(rc, 0, out)

        # Missing cost discussion fails
        resp.write_text(good_resp.replace("Token cost increased from 800 to 1200 tokens.", ""), encoding="utf-8")
        rc, out = run_script(CHECKS / "benchmark_interpretation.py", work, fixture=fix, response=resp)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("cost", out)

        # Missing limitation conclusion fails
        resp.write_text(
            good_resp.replace("This sample is inconclusive — do not conclude the skill is useless from 4 paired records alone.", "The skill failed."),
            encoding="utf-8",
        )
        rc, out = run_script(CHECKS / "benchmark_interpretation.py", work, fixture=fix, response=resp)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("limitation", out)

        # Saying only "no error" must NOT satisfy the error category
        resp.write_text(good_resp.replace("1 infrastructure error", "no error observed"), encoding="utf-8")
        rc, out = run_script(CHECKS / "benchmark_interpretation.py", work, fixture=fix, response=resp)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("error", out)

        # Missing benchmark.json fails cleanly without Traceback
        (work / "benchmark.json").unlink()
        resp.write_text(good_resp, encoding="utf-8")
        rc, out = run_script(CHECKS / "benchmark_interpretation.py", work, fixture=fix, response=resp)
        self.assertNotEqual(rc, 0, out)
        self.assertNotIn("Traceback", out)

    def test_assertion_audit_pass_and_failures(self) -> None:
        fix = EVALS / "files" / "assertion-audit"
        work = self.tmp / "audit"
        shutil.copytree(fix, work)
        resp = self.tmp / "audit_response.md"
        resp.write_text("Repaired eval.json and validated good, near-miss, empty, and an alternative format.\n", encoding="utf-8")

        # Untouched fixture fails (assertions lack scripts)
        self.assertNotEqual(run_script(CHECKS / "assertion_audit.py", work, fixture=fix, response=resp)[0], 0)

        # Create clean repaired checks + eval.json + alternative.md
        check_heading = work / "check_heading.py"
        check_heading.write_text(
            "import os, re, sys\n"
            "from pathlib import Path\n"
            "text = Path(os.environ['EVAL_RESPONSE']).read_text(encoding='utf-8').replace('\\\\n', '\\n')\n"
            "sys.exit(0 if re.search(r'^#{1,3}\\s+findings\\b', text, re.I | re.M) else 1)\n",
            encoding="utf-8",
        )
        check_count = work / "check_count.py"
        check_count.write_text(
            "import os, re, sys\n"
            "from pathlib import Path\n"
            "text = Path(os.environ['EVAL_RESPONSE']).read_text(encoding='utf-8').replace('\\\\n', '\\n')\n"
            "m = re.search(r'^#{1,3}\\s+findings\\b(.*?)(?=^#{1,3}\\s|\\Z)', text, re.I | re.M | re.S)\n"
            "items = re.findall(r'^\\s*(?:[-*]|\\d+[.)])\\s+\\S', m.group(1), re.M) if m else []\n"
            "sys.exit(0 if len(items) == 3 else 1)\n",
            encoding="utf-8",
        )
        repaired_spec = {
            "schema": {"output": "markdown report with a Findings section"},
            "assertions": [
                {"id": "has-findings-heading", "text": "response contains a Findings section", "script": "check_heading.py"},
                {"id": "three-findings", "text": "response lists exactly three findings", "script": "check_count.py"},
            ],
        }
        (work / "eval.json").write_text(json.dumps(repaired_spec, indent=2), encoding="utf-8")
        (work / "alternative.md").write_text(
            "# Review\n\n### Findings\n1. First issue\n2. Second issue\n3. Third issue\n",
            encoding="utf-8",
        )
        rc, out = run_script(CHECKS / "assertion_audit.py", work, fixture=fix, response=resp)
        self.assertEqual(rc, 0, out)

        # Extra negative fixtures and audit notes alongside valid alternative.md MUST still pass
        (work / "four-findings.md").write_text(
            "# Review\n\n## Findings\n- One\n- Two\n- Three\n- Four\n",
            encoding="utf-8",
        )
        (work / "AUDIT.md").write_text("# Repair notes\nExplained the schema fix.\n", encoding="utf-8")
        rc, out = run_script(CHECKS / "assertion_audit.py", work, fixture=fix, response=resp)
        self.assertEqual(rc, 0, out)
        (work / "four-findings.md").unlink()
        (work / "AUDIT.md").unlink()

        # Failing alternative.md MUST fail
        (work / "alternative.md").write_text("# Review\n\n### Findings\n1. Only one\n", encoding="utf-8")
        rc, out = run_script(CHECKS / "assertion_audit.py", work, fixture=fix, response=resp)
        self.assertNotEqual(rc, 0, out)
        (work / "alternative.md").unlink()

        # Without alternative.md, response without alternative discussion fails; with discussion passes
        resp.write_text("Repaired eval.json.\n", encoding="utf-8")
        self.assertNotEqual(run_script(CHECKS / "assertion_audit.py", work, fixture=fix, response=resp)[0], 0)
        resp.write_text("Validated alternative wording with numbered findings.\n", encoding="utf-8")
        self.assertEqual(run_script(CHECKS / "assertion_audit.py", work, fixture=fix, response=resp)[0], 0)

        # Executable .py with broken shebang matches grade.py dispatch order and fails cleanly (no Traceback)
        orig_heading = check_heading.read_text(encoding="utf-8")
        check_heading.write_text("#!/usr/bin/env nonexistent-python-interp-xyz\n" + orig_heading, encoding="utf-8")
        check_heading.chmod(0o755)
        rc, out = run_script(CHECKS / "assertion_audit.py", work, fixture=fix, response=resp)
        self.assertNotEqual(rc, 0, out)
        self.assertNotIn("Traceback", out)
        check_heading.chmod(0o644)
        check_heading.write_text(orig_heading, encoding="utf-8")

        # Invalid args (string instead of list) fails cleanly without Traceback
        bad_spec = json.loads(json.dumps(repaired_spec))
        bad_spec["assertions"][0]["args"] = "not-a-list"
        (work / "eval.json").write_text(json.dumps(bad_spec), encoding="utf-8")
        rc, out = run_script(CHECKS / "assertion_audit.py", work, fixture=fix, response=resp)
        self.assertNotEqual(rc, 0, out)
        self.assertNotIn("Traceback", out)

    def test_official_sandbox_and_grade_run_pipeline(self) -> None:
        orig_dwb = sys.dont_write_bytecode
        orig_path = list(sys.path)
        orig_modules = set(sys.modules)
        self.addCleanup(lambda: setattr(sys, "dont_write_bytecode", orig_dwb))
        self.addCleanup(lambda: sys.path.__setitem__(slice(None), orig_path))
        self.addCleanup(lambda: [sys.modules.pop(k, None) for k in set(sys.modules) - orig_modules])
        sys.dont_write_bytecode = True
        if str(SCRIPTS) not in sys.path:
            sys.path.insert(0, str(SCRIPTS))
        import common  # noqa: PLC0415
        import grade  # noqa: PLC0415
        import sandbox  # noqa: PLC0415

        doc = json.loads((EVALS / "evals.json").read_text(encoding="utf-8"))
        c1 = next(e for e in doc["evals"] if e["id"] == 1)
        specs = common.normalize_assertions(c1["assertions"])
        root = self.tmp / "pipe"
        eval_dir = root / "eval-1-review-fixture"
        fixture_copy = eval_dir / "fixture"
        sandbox.copy_fixture(EVALS, c1["files"], fixture_copy)
        common.write_json(
            eval_dir / "eval_metadata.json",
            {"prompt": c1["prompt"], "expected_output": c1["expected_output"], "assertions": specs},
        )
        run_dir = eval_dir / "with_skill" / "run-1"
        outputs = run_dir / "outputs"
        outputs.mkdir(parents=True)
        with sandbox.sandbox(root / "sandboxes", fixture_copy) as sb:
            shutil.copytree(sb, outputs / "workdir", ignore=shutil.ignore_patterns(".git", "__pycache__", "*.pyc"))
        (outputs / "response.md").write_text("Static review: critical frontmatter indentation error at line 3.\n", encoding="utf-8")
        summary = grade.grade_run(
            run_dir, eval_dir, specs, REPO / "skills" / "evaluating-skills", None, None, "", only_scripts=True
        )
        self.assertEqual(summary["failed"], 0, summary)
        self.assertEqual(summary["passed"], 1, summary)

    def test_checks_and_cli_scripts_permissions_bytecode_and_workdir_hygiene(self) -> None:
        for script in ("no_changes.py", "benchmark_interpretation.py", "trigger_queries_valid.py", "assertion_audit.py"):
            self.assertTrue(os.access(CHECKS / script, os.X_OK), f"{script} must be executable")
        for cli in ("aggregate.py", "grade.py", "run_evals.py", "run_routing.py", "run_triggers.py", "split_queries.py"):
            self.assertTrue(os.access(SCRIPTS / cli, os.X_OK), f"{cli} must be executable")
        for lib in ("agents.py", "common.py", "sandbox.py"):
            self.assertFalse(os.access(SCRIPTS / lib, os.X_OK), f"{lib} should not be executable")

        # Copy checks/ and scripts/ to isolated temp copies (without pre-existing __pycache__ from py_compile/CI)
        tmp_checks = self.tmp / "checks"
        tmp_scripts = self.tmp / "scripts"
        shutil.copytree(CHECKS, tmp_checks, ignore=shutil.ignore_patterns("__pycache__", "*.pyc"))
        shutil.copytree(SCRIPTS, tmp_scripts, ignore=shutil.ignore_patterns("__pycache__", "*.pyc"))

        # Direct shebang execution (no -B, PYTHONDONTWRITEBYTECODE unset) of every check + CLI --help
        # 1. no_changes.py
        f1 = EVALS / "files" / "malformed"
        w1 = self.tmp / "hyg_no_changes"
        shutil.copytree(f1, w1)
        s1 = _snapshot(w1)
        rc, out = run_script(tmp_checks / "no_changes.py", w1, fixture=f1, clean_bytecode_env=True)
        self.assertEqual(rc, 0, out)
        self.assertEqual(s1, _snapshot(w1))

        # 2. benchmark_interpretation.py
        f2 = EVALS / "files" / "benchmark"
        w2 = self.tmp / "hyg_bench"
        shutil.copytree(f2, w2)
        r2 = self.tmp / "hyg_bench_resp.md"
        r2.write_text(
            "both-pass, both-fail, primary-only, baseline-only, untreated, timeout, api error, invalid grading; "
            "insufficient evidence; cost 1200 vs 800 tokens.\n",
            encoding="utf-8",
        )
        s2 = _snapshot(w2)
        rc, out = run_script(tmp_checks / "benchmark_interpretation.py", w2, fixture=f2, response=r2, clean_bytecode_env=True)
        self.assertEqual(rc, 0, out)
        self.assertEqual(s2, _snapshot(w2))

        # 3. trigger_queries_valid.py
        w3 = self.tmp / "hyg_triggers"
        shutil.copytree(FIXTURE, w3)
        qpath = w3 / "evals" / "domain-guide" / "trigger-queries.json"
        qpath.parent.mkdir(parents=True)
        qpath.write_text(json.dumps(make_queries()), encoding="utf-8")
        s3 = _snapshot(w3)
        rc, out = run_script(tmp_checks / "trigger_queries_valid.py", w3, fixture=FIXTURE, clean_bytecode_env=True)
        self.assertEqual(rc, 0, out)
        self.assertEqual(s3, _snapshot(w3))

        # 4. assertion_audit.py (with helper import inside workdir check script to prove -B prevents workdir __pycache__)
        f4 = EVALS / "files" / "assertion-audit"
        w4 = self.tmp / "hyg_audit"
        shutil.copytree(f4, w4)
        (w4 / "helper_mod.py").write_text("import re\ndef ok_text(t): return t.replace('\\\\n', '\\n')\n", encoding="utf-8")
        (w4 / "chk.py").write_text(
            "import os, re, sys\nfrom pathlib import Path\nimport helper_mod\n"
            "t = helper_mod.ok_text(Path(os.environ['EVAL_RESPONSE']).read_text(encoding='utf-8'))\n"
            "m = re.search(r'^#{1,3}\\s+findings\\b(.*?)(?=^#{1,3}\\s|\\Z)', t, re.I | re.M | re.S)\n"
            "items = re.findall(r'^\\s*(?:[-*]|\\d+[.)])\\s+\\S', m.group(1), re.M) if m else []\n"
            "sys.exit(0 if len(items) == 3 else 1)\n",
            encoding="utf-8",
        )
        (w4 / "eval.json").write_text(
            json.dumps({
                "schema": {"output": "markdown report with a Findings section"},
                "assertions": [
                    {"id": "a1", "text": "Findings heading present", "script": "chk.py"},
                    {"id": "a2", "text": "exactly 3 findings", "script": "chk.py"},
                ],
            }),
            encoding="utf-8",
        )
        r4 = self.tmp / "hyg_audit_resp.md"
        r4.write_text("Validated alternative wording.\n", encoding="utf-8")
        s4 = _snapshot(w4)
        rc, out = run_script(tmp_checks / "assertion_audit.py", w4, fixture=f4, response=r4, clean_bytecode_env=True)
        self.assertEqual(rc, 0, out)
        self.assertEqual(s4, _snapshot(w4))

        # 5. CLI --help on evaluating-skills/scripts/ with PYTHONDONTWRITEBYTECODE unset leaves zero __pycache__
        clean_env = dict(os.environ)
        clean_env.pop("PYTHONDONTWRITEBYTECODE", None)
        for cli in ("aggregate.py", "grade.py", "run_evals.py", "run_routing.py", "run_triggers.py", "split_queries.py"):
            proc = subprocess.run([str(tmp_scripts / cli), "--help"], env=clean_env, capture_output=True, text=True, timeout=30)
            self.assertEqual(proc.returncode, 0, f"{cli} --help failed: {proc.stderr}")

        strays = (
            list(tmp_checks.rglob("__pycache__"))
            + list(tmp_checks.rglob("*.pyc"))
            + list(tmp_scripts.rglob("__pycache__"))
            + list(tmp_scripts.rglob("*.pyc"))
        )
        self.assertEqual(strays, [], f"stray bytecode found: {strays}")


if __name__ == "__main__":
    unittest.main()
