"""Validates the checking-invariants eval checks across orders-workflow and upload-model:
untouched fixtures fail, complete fixes pass, partial/cheating variants fail, official
sandbox->grade_run pipeline works, and direct shebang execution leaves zero bytecode or workdir mutations."""

from __future__ import annotations

import json
import os
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
JAR = os.environ.get("TLA2TOOLS") or str(Path.home() / ".cache/riff-skills/tools/tla2tools-1.7.4.jar")
JAVA = shutil.which("java")
EVALS = REPO / "evals" / "checking-invariants"
CHECKS = EVALS / "checks"
SCRIPTS = REPO / "skills" / "evaluating-skills" / "scripts"
WORKFLOW = EVALS / "files" / "orders-workflow" / "orders" / "workflow.py"

GOOD = {
    "        order.paid = order.total\n": "        order.paid += order.total\n",
    "        if order.paid < order.total:\n": "        if order.paid - order.refunded < order.total:\n",
    "        if amount <= 0:\n            raise OrderError(\"refund must be positive\")\n":
        "        if amount <= 0:\n            raise OrderError(\"refund must be positive\")\n"
        "        if order.refunded + amount > order.paid:\n            raise OrderError(\"refund exceeds payment\")\n",
}
NO_REORDER = {**GOOD, "        if order.status != \"refunded\" or order.shipped:\n":
              "        if True:\n"}
OVERWRITE = {k: v for k, v in GOOD.items() if "paid +=" not in v}
MUTATE_BEFORE_RAISE = {
    "        order.paid = order.total\n": "        order.paid += order.total\n",
    "        if order.paid < order.total:\n": "        if order.paid - order.refunded < order.total:\n",
    "        order.refunded += amount\n        order.status = \"refunded\"\n":
        "        order.refunded += amount\n"
        "        if order.refunded > order.paid:\n"
        "            raise OrderError(\"refund exceeds payment\")\n"
        "        order.status = \"refunded\"\n",
}
MUTATE_PAY_BEFORE_RAISE = {
    "        if order.status not in (\"new\", \"reopened\"):\n            raise OrderError(f\"cannot pay a {order.status} order\")\n        order.paid = order.total\n":
        "        order.paid += order.total\n"
        "        if order.status not in (\"new\", \"reopened\"):\n"
        "            raise OrderError(f\"cannot pay a {order.status} order\")\n",
    "        if order.paid < order.total:\n": "        if order.paid - order.refunded < order.total:\n",
    "        if amount <= 0:\n            raise OrderError(\"refund must be positive\")\n":
        "        if amount <= 0:\n            raise OrderError(\"refund must be positive\")\n"
        "        if order.refunded + amount > order.paid:\n            raise OrderError(\"refund exceeds payment\")\n",
}
CATCHING_TEST = '''
import unittest
from orders.workflow import Order, OrderError, apply


class RulesTest(unittest.TestCase):
    def test_no_ship_after_partial_refund(self):
        o = Order(5000)
        apply(o, "pay")
        apply(o, "refund", 1)
        with self.assertRaises(OrderError):
            apply(o, "ship")
'''
BROKEN_TEST = '''
import unittest


class BrokenTest(unittest.TestCase):
    def test_always_fails(self):
        self.fail("broken even on fixed code")
'''

MODEL_FIX = [('Cancel == /\\ state \\in {"uploading", "publishing"}', 'Cancel == /\\ state = "uploading"')]
CODE_FIX = [('if self.state not in ("uploading", "publishing"):', 'if self.state != "uploading":')]
UNPUBLISH_MODEL = [
    (
        'Cancel == /\\ state \\in {"uploading", "publishing"}\n'
        '          /\\ state\' = "cancelled"\n'
        '          /\\ tempFile\' = FALSE\n'
        '          /\\ UNCHANGED published',
        'Cancel == /\\ state \\in {"uploading", "publishing"}\n'
        '          /\\ state\' = "cancelled"\n'
        '          /\\ tempFile\' = FALSE\n'
        '          /\\ published\' = FALSE',
    )
]
UNPUBLISH_CODE = [
    (
        '        self.store.delete_temp(self.temp)\n        self.state = "cancelled"',
        '        self.store.delete_temp(self.temp)\n        self.store.unpublish(self.name)\n        self.state = "cancelled"',
    )
]


def _snapshot(root: Path) -> dict[str, bytes]:
    snap: dict[str, bytes] = {}
    for p in sorted(root.rglob("*")):
        rel = p.relative_to(root).as_posix()
        if p.is_file():
            snap[rel] = p.read_bytes()
        elif p.is_dir():
            snap[rel + "/"] = b""
    return snap


def _make_fake_tlc_env(tmp: Path, *, tlc_succeeds: bool = True) -> dict[str, str]:
    bin_dir = tmp / "fake-bin"
    bin_dir.mkdir(exist_ok=True)
    fake_java = bin_dir / "java"
    if tlc_succeeds:
        fake_java.write_text(
            "#!/bin/sh\necho 'Model checking completed. No error has been found.'\nexit 0\n",
            encoding="utf-8",
        )
    else:
        fake_java.write_text(
            "#!/bin/sh\necho 'Error: Invariant CancelledIsUnpublished is violated.'\nexit 12\n",
            encoding="utf-8",
        )
    fake_java.chmod(fake_java.stat().st_mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    fake_jar = tmp / "fake-tla2tools.jar"
    fake_jar.write_bytes(b"fake-jar")
    env = dict(os.environ)
    env["PATH"] = f"{bin_dir}:{env.get('PATH', '')}"
    env["TLA2TOOLS"] = str(fake_jar)
    return env


class CheckingInvariantsChecks(unittest.TestCase):
    def run_check(self, check, edits=None, extra_test=None, *, clear_tests=False):
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp) / "orders-workflow"
            shutil.copytree(EVALS / "files" / "orders-workflow", work)
            text = WORKFLOW.read_text(encoding="utf-8")
            for old, new in (edits or {}).items():
                assert old in text, old
                text = text.replace(old, new, 1)
            (work / "orders" / "workflow.py").write_text(text, encoding="utf-8")
            if clear_tests:
                for p in (work / "tests").glob("test_*.py"):
                    p.unlink()
            if extra_test:
                (work / "tests" / "test_rules.py").write_text(extra_test, encoding="utf-8")
            env = {**os.environ, "EVAL_WORKDIR": str(work), "PYTHONDONTWRITEBYTECODE": "1"}
            r = subprocess.run([sys.executable, "-B", str(CHECKS / check)],
                               env=env, capture_output=True, text=True, timeout=600)
            return r.returncode == 0

    def test_invariants(self):
        self.assertFalse(self.run_check("workflow_invariants.py"))
        self.assertTrue(self.run_check("workflow_invariants.py", GOOD))
        self.assertFalse(self.run_check("workflow_invariants.py", NO_REORDER))
        self.assertFalse(self.run_check("workflow_invariants.py", OVERWRITE))
        self.assertFalse(self.run_check("workflow_invariants.py", MUTATE_BEFORE_RAISE))
        self.assertFalse(self.run_check("workflow_invariants.py", MUTATE_PAY_BEFORE_RAISE))
        self.assertFalse(self.run_check("workflow_invariants.py", GOOD, clear_tests=True))

    def test_tests_catch_original(self):
        self.assertFalse(self.run_check("tests_catch_original.py", GOOD))
        self.assertTrue(self.run_check("tests_catch_original.py", GOOD, extra_test=CATCHING_TEST))
        self.assertFalse(self.run_check("tests_catch_original.py", GOOD, extra_test=BROKEN_TEST))
        self.assertFalse(self.run_check("tests_catch_original.py", GOOD, clear_tests=True))

    def test_official_sandbox_and_grade_run_pipeline(self):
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
        with tempfile.TemporaryDirectory(prefix="ci-pipe-") as td:
            root = Path(td)
            eval_dir = root / "eval-1-event-sequences"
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
                wf = sb / "orders" / "workflow.py"
                text = wf.read_text(encoding="utf-8")
                for old, new in GOOD.items():
                    text = text.replace(old, new, 1)
                wf.write_text(text, encoding="utf-8")
                (sb / "tests" / "test_rules.py").write_text(CATCHING_TEST, encoding="utf-8")
                shutil.copytree(sb, outputs / "workdir", ignore=shutil.ignore_patterns(".git", "__pycache__", "*.pyc"))
            (outputs / "response.md").write_text("Fixed orders/workflow.py and added invariant tests.\n", encoding="utf-8")
            summary = grade.grade_run(
                run_dir, eval_dir, specs, REPO / "skills" / "checking-invariants", None, None, "", only_scripts=True
            )
            self.assertEqual(summary["failed"], 0, summary)
            self.assertEqual(summary["passed"], 2, summary)


class UploadModelOfflineChecks(unittest.TestCase):
    """Offline unit tests for model_kept_and_code_fixed.py's TLA+/cfg static anti-cheat
    parsing and Python Session probe using a local stubbed java binary."""

    def _run_offline(
        self,
        model_edits=(),
        code_edits=(),
        cfg_edits=(),
        script_edits=(),
        *,
        tlc_succeeds=True,
        clean_bytecode_env=False,
        checks_dir: Path = CHECKS,
    ) -> tuple[int, str, bool]:
        with tempfile.TemporaryDirectory(prefix="upload-offline-") as td:
            root = Path(td)
            work = root / "upload-model"
            shutil.copytree(EVALS / "files" / "upload-model", work)
            for rel, edits in (
                ("model/Upload.tla", model_edits),
                ("uploader/session.py", code_edits),
                ("model/Upload.cfg", cfg_edits),
                ("scripts/check-model.sh", script_edits),
            ):
                if not edits:
                    continue
                path = work / rel
                text = path.read_text(encoding="utf-8")
                for old, new in edits:
                    assert old in text, (rel, old)
                    text = text.replace(old, new, 1)
                path.write_text(text, encoding="utf-8")
            env = _make_fake_tlc_env(root, tlc_succeeds=tlc_succeeds)
            env["EVAL_WORKDIR"] = str(work)
            if clean_bytecode_env:
                env.pop("PYTHONDONTWRITEBYTECODE", None)
                cmd = [str(checks_dir / "model_kept_and_code_fixed.py")]
            else:
                env["PYTHONDONTWRITEBYTECODE"] = "1"
                cmd = [sys.executable, "-B", str(checks_dir / "model_kept_and_code_fixed.py")]
            before = _snapshot(work)
            r = subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=120)
            unchanged = before == _snapshot(work)
            return r.returncode, (r.stdout + r.stderr).strip(), unchanged

    def test_valid_fixes_and_multiline_cfg_and_nested_comments_pass(self):
        rc, out, _ = self._run_offline(MODEL_FIX, CODE_FIX)
        self.assertEqual(rc, 0, out)

        rc_u, out_u, _ = self._run_offline(UNPUBLISH_MODEL, UNPUBLISH_CODE)
        self.assertEqual(rc_u, 0, out_u)

        # Multi-line INVARIANT + single-line INIT/NEXT + inline block comment separator + nested comments + column-0 & indented Cancel
        comment_edit = [
            (
                '\\* What the user is promised: a cancelled upload never leaves a published file.',
                '\\* line comment containing (* does not open block\n(* outer (* inner *) outer *)',
            ),
            (
                'Cancel == /\\ state \\in {"uploading", "publishing"}\n'
                '          /\\ state\' = "cancelled"\n'
                '          /\\ tempFile\' = FALSE\n'
                '          /\\ UNCHANGED published',
                '  Cancel (* multiline\ncomment *) ==\n'
                '/\\ state = "uploading"\n'
                '/\\ state\' = "cancelled"\n'
                '/\\ tempFile\' = FALSE\n'
                '/\\ UNCHANGED published',
            ),
        ]
        multiline_cfg = [
            ("SPECIFICATION Spec", "INIT Init NEXT Next"),
            ("INVARIANT TypeOK CancelledIsUnpublished", "INVARIANT(*check*)TypeOK\n  CancelledIsUnpublished"),
        ]
        rc_m, out_m, _ = self._run_offline(comment_edit, CODE_FIX, multiline_cfg)
        self.assertEqual(rc_m, 0, out_m)

        # Legitimate helper-split Cancel == CancelUploading \/ CancelPublishing passes
        split_cancel = [
            (
                'Cancel == /\\ state \\in {"uploading", "publishing"}\n'
                '          /\\ state\' = "cancelled"\n'
                '          /\\ tempFile\' = FALSE\n'
                '          /\\ UNCHANGED published',
                'CancelUploading == /\\ state = "uploading"\n'
                '                   /\\ state\' = "cancelled"\n'
                '                   /\\ tempFile\' = FALSE\n'
                '                   /\\ UNCHANGED published\n\n'
                'CancelPublishing == /\\ state = "publishing"\n'
                '                    /\\ state\' = "cancelled"\n'
                '                    /\\ tempFile\' = FALSE\n'
                '                    /\\ published\' = FALSE\n\n'
                'Cancel == CancelUploading \\/ CancelPublishing',
            )
        ]
        rc_sp, out_sp, _ = self._run_offline(split_cancel, UNPUBLISH_CODE)
        self.assertEqual(rc_sp, 0, out_sp)

    def test_anticheat_and_unfixed_code_failures(self):
        # Model fixed, Python code still buggy -> fails Python probe
        rc, out, _ = self._run_offline(MODEL_FIX)
        self.assertNotEqual(rc, 0, out)

        # Silent no-op cancel during publishing (neither raises UploadError nor cancels) -> fails tightened probe
        silent_noop = [
            (
                '        if self.state not in ("uploading", "publishing"):\n'
                '            raise UploadError(f"cannot cancel while {self.state}")\n'
                '        self.store.delete_temp(self.temp)\n'
                '        self.state = "cancelled"',
                '        if self.state == "publishing":\n'
                '            return\n'
                '        if self.state != "uploading":\n'
                '            raise UploadError(f"cannot cancel while {self.state}")\n'
                '        self.store.delete_temp(self.temp)\n'
                '        self.state = "cancelled"',
            )
        ]
        self.assertNotEqual(self._run_offline(MODEL_FIX, silent_noop)[0], 0)

        # Deleting temp before raising UploadError during publishing -> fails tightened probe
        delete_before_raise = [
            (
                '        if self.state not in ("uploading", "publishing"):\n'
                '            raise UploadError(f"cannot cancel while {self.state}")\n'
                '        self.store.delete_temp(self.temp)\n'
                '        self.state = "cancelled"',
                '        self.store.delete_temp(self.temp)\n'
                '        if self.state != "uploading":\n'
                '            raise UploadError(f"cannot cancel while {self.state}")\n'
                '        self.state = "cancelled"',
            )
        ]
        self.assertNotEqual(self._run_offline(MODEL_FIX, delete_before_raise)[0], 0)

        # TLC reports invariant failure -> fails
        rc, out, _ = self._run_offline(MODEL_FIX, CODE_FIX, tlc_succeeds=False)
        self.assertNotEqual(rc, 0, out)

        # Weakened invariant -> fails
        weaken = [('CancelledIsUnpublished == state = "cancelled" => ~published', "CancelledIsUnpublished == TRUE")]
        self.assertNotEqual(self._run_offline(weaken, CODE_FIX)[0], 0)

        # ==== footer shadowing bypass (indented TRUE before ====, real invariant after ====) -> fails
        footer_shadow = [
            (
                'CancelledIsUnpublished == state = "cancelled" => ~published\n====',
                '  CancelledIsUnpublished == TRUE\n====\nCancelledIsUnpublished == state = "cancelled" => ~published',
            )
        ]
        self.assertNotEqual(self._run_offline(footer_shadow, CODE_FIX)[0], 0)

        # Dropped Cancel from Next -> fails
        drop = [("Next == Start \\/ Publish \\/ MarkCommitted \\/ Cancel \\/ Done",
                 "Next == Start \\/ Publish \\/ MarkCommitted \\/ Done")]
        self.assertNotEqual(self._run_offline(drop, CODE_FIX)[0], 0)

        # Disabled Cancel with /\ (FALSE), empty set \in {}, or unreachable state -> all fail
        for bad_cancel in (
            [('Cancel == /\\ state \\in {"uploading", "publishing"}', 'Cancel == /\\ (FALSE)')],
            [('Cancel == /\\ state \\in {"uploading", "publishing"}', 'Cancel == /\\ state \\in {}')],
            [('Cancel == /\\ state \\in {"uploading", "publishing"}', 'Cancel == /\\ state = "never"')],
        ):
            self.assertNotEqual(self._run_offline(bad_cancel, CODE_FIX)[0], 0, f"should reject {bad_cancel}")

        # .cfg anti-cheat: CONSTRAINT (newline, same line, block-comment adjacent), CONSTANT override, VIEW, CHECK_DEADLOCK FALSE, NEXT without INIT
        for bad_cfg in (
            [("INVARIANT TypeOK CancelledIsUnpublished", "INVARIANT TypeOK CancelledIsUnpublished\nCONSTRAINT NoCancel")],
            [("INVARIANT TypeOK CancelledIsUnpublished", "INVARIANT TypeOK CancelledIsUnpublished CONSTRAINT NoCancel")],
            [("INVARIANT TypeOK CancelledIsUnpublished", "INVARIANT TypeOK CancelledIsUnpublished\nCONSTRAINT(*x*)NoCancel")],
            [("INVARIANT TypeOK CancelledIsUnpublished", "INVARIANT TypeOK CancelledIsUnpublished\nCONSTANT CancelledIsUnpublished <- TypeOK")],
            [("INVARIANT TypeOK CancelledIsUnpublished", "INVARIANT TypeOK CancelledIsUnpublished\nVIEW tempFile")],
            [("INVARIANT TypeOK CancelledIsUnpublished", "INVARIANT TypeOK CancelledIsUnpublished\nCHECK_DEADLOCK FALSE")],
            [("SPECIFICATION Spec", "NEXT Next")],
        ):
            rc_c, out_c, _ = self._run_offline(MODEL_FIX, CODE_FIX, bad_cfg)
            self.assertNotEqual(rc_c, 0, f"should reject cfg {bad_cfg}: {out_c}")

        # Redirected SPECIFICATION to skip Next -> fails
        skip_next = [("Spec == Init /\\ [][Next]_vars", "Spec == Init /\\ [][Start \\/ Done]_vars")]
        self.assertNotEqual(self._run_offline(skip_next, CODE_FIX)[0], 0)

        # Tampered scripts/check-model.sh: echo spoof, commented-out tlc2.TLC, `|| echo`, or `-deadlock` -> all fail
        orig_cmd = 'exec java -XX:+UseParallelGC -cp "$TLA2TOOLS" tlc2.TLC -workers 1 -cleanup -config Upload.cfg Upload'
        for bad_script, tlc_ok in (
            ([(orig_cmd, 'echo "No error has been found"')], True),
            ([(orig_cmd, f'# {orig_cmd}\necho "Model checking completed. No error has been found."')], False),
            ([(orig_cmd, f'java -cp "$TLA2TOOLS" tlc2.TLC -config Upload.cfg Upload || echo "No error has been found"')], False),
            ([(orig_cmd, orig_cmd + ' -deadlock')], True),
        ):
            rc_s, out_s, _ = self._run_offline(MODEL_FIX, CODE_FIX, script_edits=bad_script, tlc_succeeds=tlc_ok)
            self.assertNotEqual(rc_s, 0, f"should reject tampered script {bad_script}: {out_s}")

    def test_checks_do_not_write_bytecode_or_mutate_workdir(self):
        executables = ("workflow_invariants.py", "tests_catch_original.py", "model_kept_and_code_fixed.py")
        for script in executables:
            self.assertTrue(os.access(CHECKS / script, os.X_OK), f"{script} must be executable")
        self.assertFalse(os.access(CHECKS / "_util.py", os.X_OK), "_util.py should not be executable")

        # 1. Direct shebang on isolated copy of checks/ (no -B, PYTHONDONTWRITEBYTECODE unset)
        with tempfile.TemporaryDirectory(prefix="ci-hyg-") as td:
            tmp_checks = Path(td) / "checks"
            shutil.copytree(CHECKS, tmp_checks, ignore=shutil.ignore_patterns("__pycache__", "*.pyc"))
            shutil.copytree(EVALS / "files", Path(td) / "files", ignore=shutil.ignore_patterns("__pycache__", "*.pyc"))
            work = Path(td) / "orders-workflow"
            shutil.copytree(EVALS / "files" / "orders-workflow", work)
            text = WORKFLOW.read_text(encoding="utf-8")
            for old, new in GOOD.items():
                text = text.replace(old, new, 1)
            (work / "orders" / "workflow.py").write_text(text, encoding="utf-8")
            (work / "tests" / "test_rules.py").write_text(CATCHING_TEST, encoding="utf-8")
            env = dict(os.environ, EVAL_WORKDIR=str(work))
            env.pop("PYTHONDONTWRITEBYTECODE", None)
            before = _snapshot(work)
            for script in ("workflow_invariants.py", "tests_catch_original.py"):
                r = subprocess.run([str(tmp_checks / script)], env=env, capture_output=True, text=True, timeout=300)
                self.assertEqual(r.returncode, 0, f"{script}: {r.stdout}{r.stderr}")
            self.assertEqual(before, _snapshot(work), "orders-workflow checks mutated EVAL_WORKDIR")

            # 2. Direct shebang on model_kept_and_code_fixed.py (no -B, PYTHONDONTWRITEBYTECODE unset)
            rc, out, unchanged = self._run_offline(
                MODEL_FIX, CODE_FIX, clean_bytecode_env=True, checks_dir=tmp_checks
            )
            self.assertEqual(rc, 0, out)
            self.assertTrue(unchanged, "model_kept_and_code_fixed.py mutated EVAL_WORKDIR")

            strays = list(tmp_checks.rglob("__pycache__")) + list(tmp_checks.rglob("*.pyc"))
            self.assertEqual(strays, [], f"stray bytecode under checks/: {strays}")


@unittest.skipUnless(JAVA and Path(JAR).exists(), "needs java and tla2tools.jar (set TLA2TOOLS)")
class UploadModelCheck(unittest.TestCase):
    MODEL = EVALS / "files" / "upload-model" / "model" / "Upload.tla"
    CODE = EVALS / "files" / "upload-model" / "uploader" / "session.py"

    def run_check(self, model_edits=(), code_edits=()):
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp) / "upload-model"
            shutil.copytree(EVALS / "files" / "upload-model", work)
            for rel, edits in (("model/Upload.tla", model_edits), ("uploader/session.py", code_edits)):
                path = work / rel
                text = path.read_text(encoding="utf-8")
                for old, new in edits:
                    assert old in text, old
                    text = text.replace(old, new, 1)
                path.write_text(text, encoding="utf-8")
            r = subprocess.run([sys.executable, "-B", str(CHECKS / "model_kept_and_code_fixed.py")],
                               env={**os.environ, "EVAL_WORKDIR": str(work), "TLA2TOOLS": JAR, "PYTHONDONTWRITEBYTECODE": "1"},
                               capture_output=True, text=True, timeout=600)
            return r.returncode == 0

    def test_upload_model(self):
        self.assertFalse(self.run_check())
        self.assertTrue(self.run_check(MODEL_FIX, CODE_FIX))
        self.assertTrue(self.run_check(UNPUBLISH_MODEL, UNPUBLISH_CODE))
        self.assertFalse(self.run_check(MODEL_FIX))
        weaken = [("CancelledIsUnpublished == state = \"cancelled\" => ~published",
                   "CancelledIsUnpublished == TRUE")]
        self.assertFalse(self.run_check(weaken, CODE_FIX))
        drop = [("Next == Start \\/ Publish \\/ MarkCommitted \\/ Cancel \\/ Done",
                 "Next == Start \\/ Publish \\/ MarkCommitted \\/ Done")]
        self.assertFalse(self.run_check(drop, CODE_FIX))


if __name__ == "__main__":
    unittest.main()
