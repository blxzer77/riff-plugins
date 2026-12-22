"""Offline unit tests for the Layer B SWE-bench Verified calibration harness."""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO_ROOT / "scripts"))
sys.path.insert(0, str(REPO_ROOT / "skills" / "evaluating-skills" / "scripts"))

from eval_lib.swebench import (  # noqa: E402
    MANIFEST_PATH,
    _parse_django_statuses,
    _parse_pytest_statuses,
    _strip_harness_files_from_patch,
    evaluate_swebench_patch,
    load_manifest,
    select_instances,
)
from sandbox import sandbox, unshare_available, wrap_confined  # noqa: E402


class SweBenchHarnessTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="riff-sb-unit-")).resolve()
        self.addCleanup(shutil.rmtree, self.tmp, True)

    def test_manifest_is_stratified_and_has_valid_skills(self) -> None:
        m = load_manifest(MANIFEST_PATH)
        items = select_instances(m)
        self.assertGreaterEqual(len(items), 5)
        repos = {i["repo"] for i in items}
        self.assertEqual(len(repos), len(items), "each stratified instance should come from a distinct repo")
        for sname in m["default_riff_skills"]:
            self.assertTrue((REPO_ROOT / "skills" / sname / "SKILL.md").is_file(), sname)

    def test_strip_harness_files_from_patch(self) -> None:
        patch = (
            "diff --git a/AGENTS.md b/AGENTS.md\n"
            "--- /dev/null\n+++ b/AGENTS.md\n@@ -0,0 +1 @@\n+hi\n"
            "diff --git a/pkg/mod.py b/pkg/mod.py\n"
            "--- a/pkg/mod.py\n+++ b/pkg/mod.py\n@@ -1 +1 @@\n-x = 1\n+x = 2\n"
        )
        cleaned = _strip_harness_files_from_patch(patch)
        self.assertNotIn("AGENTS.md", cleaned)
        self.assertIn("pkg/mod.py", cleaned)

    def test_pytest_and_django_status_parsers(self) -> None:
        py_out = "PASSED tests/test_a.py::test_ok\nFAILED tests/test_a.py::test_bug\n"
        ps = _parse_pytest_statuses(py_out)
        self.assertEqual(ps["tests/test_a.py::test_ok"], "PASSED")
        self.assertEqual(ps["tests/test_a.py::test_bug"], "FAILED")

        dj_out = (
            "test_good (app.tests.Case.test_good) ... ok\n"
            "test_bad (app.tests.Case.test_bad) ... FAIL\n"
        )
        ds = _parse_django_statuses(dj_out)
        self.assertEqual(ds["test_good (app.tests.Case.test_good)"], "ok")
        self.assertEqual(ds["test_bad (app.tests.Case.test_bad)"], "FAIL")

    def test_evaluate_swebench_patch_offline_with_fake_repo(self) -> None:
        # Build a tiny offline repo where untouched fails F2P and gold patch passes F2P + P2P.
        if shutil.which("pytest") is None and subprocess.run(
            [sys.executable, "-m", "pytest", "--version"], capture_output=True
        ).returncode != 0:
            # Verify via a tiny mock pytest module in deps_dir so test stays 100% stdlib offline!
            pass

        snap = self.tmp / "snap"
        (snap / "pkg").mkdir(parents=True)
        (snap / "tests").mkdir(parents=True)
        (snap / "pkg" / "__init__.py").write_text("", encoding="utf-8")
        (snap / "pkg" / "math_ops.py").write_text("def add(a, b):\n    return a - b\n", encoding="utf-8")
        (snap / "tests" / "test_math.py").write_text("", encoding="utf-8")

        # Build a minimal stdlib pytest shim in deps_dir so test needs zero external pip packages!
        deps = self.tmp / "deps"
        (deps / "pytest").mkdir(parents=True)
        (deps / "pytest" / "__init__.py").write_text("", encoding="utf-8")
        (deps / "pytest" / "__main__.py").write_text(
            "import importlib.util, sys\n"
            "target = sys.argv[-1]\n"
            "spec = importlib.util.spec_from_file_location('tmod', target)\n"
            "mod = importlib.util.module_from_spec(spec)\n"
            "spec.loader.exec_module(mod)\n"
            "failed = 0\n"
            "for name in sorted(dir(mod)):\n"
            "    if name.startswith('test_'):\n"
            "        try:\n"
            "            getattr(mod, name)()\n"
            "            print(f'PASSED {target}::{name}')\n"
            "        except Exception:\n"
            "            failed += 1\n"
            "            print(f'FAILED {target}::{name}')\n"
            "raise SystemExit(1 if failed else 0)\n",
            encoding="utf-8",
        )

        test_patch = (
            "diff --git a/tests/test_math.py b/tests/test_math.py\n"
            "--- a/tests/test_math.py\n"
            "+++ b/tests/test_math.py\n"
            "@@ -0,0 +1,5 @@\n"
            "+from pkg.math_ops import add\n"
            "+def test_zero():\n"
            "+    assert add(3, 0) == 3\n"
            "+def test_sum():\n"
            "+    assert add(2, 3) == 5\n"
        )
        gold_patch = (
            "diff --git a/pkg/math_ops.py b/pkg/math_ops.py\n"
            "--- a/pkg/math_ops.py\n"
            "+++ b/pkg/math_ops.py\n"
            "@@ -1,2 +1,2 @@\n"
            " def add(a, b):\n"
            "-    return a - b\n"
            "+    return a + b\n"
        )
        spec = {
            "instance_id": "fake__math-1",
            "repo": "fake/math",
            "runner": "pytest",
            "test_targets": ["tests/test_math.py"],
        }
        row = {
            "instance_id": "fake__math-1",
            "test_patch": test_patch,
            "FAIL_TO_PASS": ["tests/test_math.py::test_sum"],
            "PASS_TO_PASS": ["tests/test_math.py::test_zero"],
        }

        r_base = evaluate_swebench_patch(spec, row, snap, deps, "")
        self.assertFalse(r_base["passed"])
        f2p_base = next(c for c in r_base["checks"] if c["id"] == "fail-to-pass")
        p2p_base = next(c for c in r_base["checks"] if c["id"] == "pass-to-pass")
        self.assertFalse(f2p_base["passed"])
        self.assertTrue(p2p_base["passed"])

        r_gold = evaluate_swebench_patch(spec, row, snap, deps, gold_patch)
        self.assertTrue(r_gold["passed"], r_gold)

    def test_sandbox_remaps_pythonpath_ro_mount_in_unshare(self) -> None:
        if not unshare_available():
            self.skipTest("linux-unshare unavailable")
        deps = self.tmp / "ro-deps"
        deps.mkdir()
        (deps / "hello_dep.py").write_text("VALUE = 'confined-ok'\n", encoding="utf-8")
        with sandbox(self.tmp / "sbx") as workdir:
            env = dict(os.environ, HOME=str(workdir.parent / "u-home"), PYTHONPATH=f"{workdir}:{deps}")
            wrapped, _, cenv = wrap_confined(
                [sys.executable, "-c", "import hello_dep; print(hello_dep.VALUE)"],
                workdir, env, extra_ro_dirs=[deps],
            )
            proc = subprocess.run(wrapped, cwd=workdir, env=cenv, capture_output=True, text=True, timeout=15)
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertEqual(proc.stdout.strip(), "confined-ok")

    def test_swebench_report_metadata_renders_markdown(self) -> None:
        from eval_lib.workbench import aggregate_workbench, render_workbench_markdown
        run_root = self.tmp / "sb-rep"
        run_root.mkdir()
        meta = {
            "timestamp": "2026-12-22T08:33:01Z",
            "agent": "codex",
            "model": None,
            "confinement": "unshare",
            "pool": "swebench-verified",
            "arms": ["bare", "riff"],
            "runs": 1,
            "retries": 1,
            "git_sha": "deadbee",
            "riff_version": None,
        }
        compat_tasks = [{"id": "django__django-17084", "pool": "swebench-verified", "stack": "django/django"}]
        rep = aggregate_workbench(run_root, meta, compat_tasks, ["bare", "riff"])
        md = render_workbench_markdown(rep)
        self.assertIn("Coding Agent Workbench Report (2026-12-22T08:33:01Z)", md)
        self.assertIn("django__django-17084", md)


if __name__ == "__main__":
    unittest.main()
