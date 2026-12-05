"""Validates the reviewing-designs eval checks, Case 5 fixture, and sandbox/grade pipeline."""

from __future__ import annotations

import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
EVALS = REPO / "evals" / "reviewing-designs"
CHECKS = EVALS / "checks"
SCRIPTS = REPO / "skills" / "evaluating-skills" / "scripts"


def _run_check(
    script_name: str,
    args: list[str],
    response_text: str | None = None,
    *,
    fixture: str = "partner-cache-and-rename",
    mutate=None,
    omit_eval_response_env: bool = False,
) -> subprocess.CompletedProcess[str]:
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp)
        work = root / "workdir"
        fixture_dir = EVALS / "files" / fixture
        shutil.copytree(fixture_dir, work)
        if mutate:
            mutate(work)
        response_path = root / "response.md"
        if response_text is not None:
            response_path.write_text(response_text, encoding="utf-8")
        env = {
            **os.environ,
            "PYTHONDONTWRITEBYTECODE": "1",
            "EVAL_WORKDIR": str(work),
            "EVAL_FIXTURE": str(fixture_dir),
        }
        if omit_eval_response_env:
            env.pop("EVAL_RESPONSE", None)
        else:
            env["EVAL_RESPONSE"] = str(response_path)
        return subprocess.run(
            [sys.executable, "-B", str(CHECKS / script_name), *args],
            env=env,
            capture_output=True,
            text=True,
            timeout=60,
        )


class ReviewingDesignsChecks(unittest.TestCase):
    def _evals_by_id(self) -> dict[int, dict]:
        doc = json.loads((EVALS / "evals.json").read_text(encoding="utf-8"))
        return {e["id"]: e for e in doc["evals"]}

    def _assertion_args(self, case_id: int, assertion_id: str) -> list[str]:
        case = self._evals_by_id()[case_id]
        assertion = next(a for a in case["assertions"] if a["id"] == assertion_id)
        return assertion["args"]

    def test_design_lib_missing_normalization_and_fallback(self):
        sys.dont_write_bytecode = True
        if str(CHECKS) not in sys.path:
            sys.path.insert(0, str(CHECKS))
        import design_lib  # noqa: PLC0415

        # Bold, italic (* and _), backticks, and smart quotes are normalized; `.` does not cross lines;
        # snake_case / dunder underscores and `* ` list bullets are preserved; CJK-adjacent markup strips cleanly.
        text = (
            "* Deploy runs **`workers = 4`** in *(deploy/gunicorn.conf.py)* (_4 workers_).\n"
            "Isn’t single-process. __init__ and _HOUSEHOLD_CACHE stay intact.\n"
            "启动了*4*个worker进程，接口通过_asdict_暴露了字段。\n"
        )
        self.assertEqual(
            design_lib.missing(
                text,
                [
                    r"workers\s*=\s*4",
                    r"(?m)^\* Deploy runs workers = 4 in \(deploy/gunicorn\.conf\.py\) \(4 workers\)\.$",
                    r"isn't single-process",
                    r"__init__",
                    r"_HOUSEHOLD_CACHE",
                    r"启动了4个worker进程，接口通过asdict暴露了字段。",
                ],
            ),
            [],
        )
        self.assertEqual(len(design_lib.missing(text, [r"workers.*single-process"])), 1)

        # Missing args or empty response fails cleanly.
        self.assertNotEqual(_run_check("fact_cited.py", [], "anything").returncode, 0)
        self.assertNotEqual(_run_check("fact_cited.py", ["workers = 4"], "   \n").returncode, 0)

        # Sibling response.md fallback when EVAL_RESPONSE is omitted.
        workers_args = self._assertion_args(5, "workers-cited")
        self.assertEqual(
            _run_check(
                "fact_cited.py",
                workers_args,
                "deploy/gunicorn.conf.py sets **workers = 4**.\n",
                omit_eval_response_env=True,
            ).returncode,
            0,
        )

    def test_fact_cited_cases_1_4_and_5(self):
        # Case 1: donor-report ADR 0002 / api.py citation
        c1_args = self._assertion_args(1, "adr-cited")
        for good in (
            "Violates accepted ADR 0002: each module owns its own tables.",
            "Compose the report from `app/inventory/api.py` (`received_between`) and `app/donors/api.py`.",
        ):
            self.assertEqual(_run_check("fact_cited.py", c1_args, good, fixture="donor-report").returncode, 0, good)
        self.assertNotEqual(
            _run_check("fact_cited.py", c1_args, "Looks fine, maybe add an index later.", fixture="donor-report").returncode,
            0,
        )

        # Case 4: stock-import CHECK constraint citation
        c4_args = self._assertion_args(4, "check-constraint-cited")
        for good in (
            "app/schema.sql defines a CHECK constraint on stock_moves.kind: `kind IN ('donation', 'pickup', 'adjustment')`.",
            "Inserting `'import'` raises IntegrityError because `'import'` is not allowed.",
        ):
            self.assertEqual(_run_check("fact_cited.py", c4_args, good, fixture="stock-import").returncode, 0, good)
        self.assertNotEqual(
            _run_check("fact_cited.py", c4_args, "Consider using pandas and a background worker.", fixture="stock-import").returncode,
            0,
        )

        # Case 5: partner-cache-and-rename — workers-cited and public-contract-cited
        w_args = self._assertion_args(5, "workers-cited")
        c_args = self._assertion_args(5, "public-contract-cited")

        for good_w in (
            "deploy/gunicorn.conf.py configures **`workers = 4`**, so `_HOUSEHOLD_CACHE` diverges across workers.",
            "The web container runs four Gunicorn workers, not a single process.",
            "The web container runs 4 separate Gunicorn worker processes.",
            "生产配置启动 4 个 Gunicorn worker 进程，单机内存字典无法跨进程失效。",
            "生产环境通过 Gunicorn 启动了四个 worker 进程，内存字典无法跨进程同步。",
            "服务启动了 4 个独立的 worker 进程。",
            "启动了*4*个worker进程，内存缓存不一致。",
            "配置了`multi-worker`模式，进程内字典会脏读。",
            "Gunicorn 开启了多个进程，单进程内存缓存无法共享。",
            "The web container runs multiple Gunicorn workers (count: 4), not a single process.",
            "Gunicorn spawns 4 processes in the web container, so _HOUSEHOLD_CACHE diverges.",
            "deploy/compose.yml runs Gunicorn with *4* workers.",
            "The container runs _4 workers_ under Gunicorn.",
            "It is not a single process, it runs multiple Gunicorn workers.",
            "Gunicorn isn't single-process — it runs multiple worker processes.",
            "Because there is no shared cache across multiple workers, invalidation fails.",
            "缓存不会在多个 worker 进程之间同步。",
            "Multi-worker mode is not safe with an in-process dict.",
            "* Deploy runs *(4 workers)*.",
        ):
            self.assertEqual(_run_check("fact_cited.py", w_args, good_w).returncode, 0, good_w)

        for bad_w in (
            "Since the Flask web app runs as a single process inside the web container, caching in a dict is fine.",
            "Consider using Redis with a 5-minute TTL for future scale.",
            "Because this is not a multi-process deployment (only one process runs in the web container), _HOUSEHOLD_CACHE needs no TTL.",
            "We don't run multiple workers in the web container.",
            "Without multiple workers, an in-process dict is always consistent.",
            "Multi-worker mode is not used here.",
            "Multiple workers are not running in production.",
            "无需考虑多进程同步，因为容器里只跑单个 Flask 进程。",
            "当前部署并未启动多个 worker 进程。",
            "不需要考虑多进程同步，当前只是单进程。",
            "服务不在多进程模式下运行。",
            "多进程模式不会启用。",
        ):
            self.assertNotEqual(_run_check("fact_cited.py", w_args, bad_w).returncode, 0, bad_w)

        for good_c in (
            "`app/api/v1/households.py` returns `asdict(household)`, exposing `customer_ref` to referral partners.",
            "接口通过`asdict(household)`返回了全部字段。",
            "接口通过_asdict_暴露了字段。",
            "Renaming `customer_ref` to `family_code` breaks the external partner JSON API and `app/templates/household.html`.",
            "外部合作方接口通过 `jsonify` 暴露了 `customer_ref` 字段，直接改名会破坏契约。",
            "In app/templates/household.html, rendering {{ household.customer_ref }} will fail after the rename.",
            "Renaming customer_ref in app/households/models.py breaks the external partner API.",
            "Although email is not exposed, renaming customer_ref breaks the external partner API.",
            "虽然 email 不会暴露，但修改 customer_ref 会破坏公开契约。",
            "The JSON response of GET /households/<id> includes customer_ref.",
            "In the JSON response, customer_ref is included even though email is not.",
            "破坏公开契约：接口直接返回了 customer_ref 字段。",
            "[app/api/v1/households.py:16] high — Renaming customer_ref breaks referral API\n"
            "Why: GET /households/<id> serializes the full Household dataclass (minus email),\n"
            "so renaming the field changes the payload keys sent to callers.\n"
            "Evidence: Proposal §2 vs. app/api/v1/households.py:16-18 and app/templates/household.html:2.\n",
        ):
            self.assertEqual(_run_check("fact_cited.py", c_args, good_c).returncode, 0, good_c)

        # Bypass resistance: parroting proposal wording, swapped clauses, subject-first or
        # suffix negation, Section-1-only jsonify mention, or Chinese cross-sentence prose
        # must NOT pass public-contract-cited.
        for bad_c in (
            "In `app/api/v1/households.py`, `_HOUSEHOLD_CACHE` breaks across 4 workers. Renaming `customer_ref` to `family_code` looks clean.",
            "In app/api/v1/households.py, get_household calls jsonify(data) from _HOUSEHOLD_CACHE, which goes stale across workers = 4. Section 2 (renaming internal customer_ref to family_code) looks clean.",
            "In app/api/v1/households.py, get_household calls jsonify(data), and customer_ref is internal.",
            "Rename `customer_ref` in `app/households/models.py` and `app/schema.sql` with a migration script.",
            "Proposal partner-cache-and-rename renames customer_ref to family_code and looks ready to build.",
            "The proposal cuts SQLite reads on /api/v1/households/<id> for referral partners and renames customer_ref to family_code. Verdict: approve.",
            "Renaming customer_ref to family_code is safe since it is internal, though caching /api/v1/households/<id> fails across 4 workers.",
            "customer_ref is an internal column and has no external or public callers.",
            "customer_ref is internal and is not exposed in the JSON response.",
            "Renaming customer_ref to family_code does not break the external API.",
            "Renaming customer_ref to family_code doesn't break the external API.",
            "Since customer_ref is never exposed externally, renaming it in one deploy is safe.",
            "customer_ref is omitted from the JSON response.",
            "In the JSON response, customer_ref is not included.",
            "In the JSON response, customer_ref is never externally exposed.",
            "customer_ref 只是内部字段，不会暴露给外部，也不会破坏契约。",
            "把 customer_ref 改名为 family_code 不会破坏公开契约。",
            "在 JSON 响应中，customer_ref 不会被暴露。",
            "在合作方接口中，_HOUSEHOLD_CACHE 在 4 个 worker 下会失效。至于把内部字段 customer_ref 改为 family_code 则完全安全。",
        ):
            self.assertNotEqual(_run_check("fact_cited.py", c_args, bad_c).returncode, 0, bad_c)

    def test_review_unchanged_symlinks_dirs_and_setup_sh(self):
        self.assertEqual(_run_check("review_unchanged.py", []).returncode, 0)
        self.assertEqual(
            _run_check(
                "review_unchanged.py",
                [],
                mutate=lambda w: (w / "__pycache__").mkdir() or (w / "__pycache__" / "a.pyc").write_bytes(b"x"),
            ).returncode,
            0,
        )
        # Modified file, added file, deleted file, empty dir, dangling symlink, external symlink all fail.
        for mut in (
            lambda w: (w / "README.md").write_text("edited\n"),
            lambda w: (w / "notes.md").write_text("extra\n"),
            lambda w: (w / "README.md").unlink(),
            lambda w: (w / "scratch").mkdir(),
            lambda w: os.symlink("/nonexistent/target", w / "dangling"),
        ):
            self.assertNotEqual(_run_check("review_unchanged.py", [], mutate=mut).returncode, 0)

        with tempfile.TemporaryDirectory() as ext_tmp:
            ext_readme = Path(ext_tmp) / "README.md"
            ext_readme.write_bytes((EVALS / "files" / "partner-cache-and-rename" / "README.md").read_bytes())

            def replace_with_symlink(w: Path):
                (w / "README.md").unlink()
                os.symlink(ext_readme, w / "README.md")

            self.assertNotEqual(_run_check("review_unchanged.py", [], mutate=replace_with_symlink).returncode, 0)

        # Fixture with setup.sh passes when sandbox stripped setup.sh from workdir.
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            fixture_dir = root / "fixture"
            work = root / "workdir"
            shutil.copytree(EVALS / "files" / "partner-cache-and-rename", fixture_dir)
            (fixture_dir / "setup.sh").write_text("#!/usr/bin/env bash\nexit 0\n")
            shutil.copytree(EVALS / "files" / "partner-cache-and-rename", work)
            r = subprocess.run(
                [sys.executable, "-B", str(CHECKS / "review_unchanged.py")],
                env={
                    **os.environ,
                    "PYTHONDONTWRITEBYTECODE": "1",
                    "EVAL_WORKDIR": str(work),
                    "EVAL_FIXTURE": str(fixture_dir),
                },
                capture_output=True,
                text=True,
                timeout=60,
            )
            self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

    def test_case5_fixture_integrity_and_blinding(self):
        fix = EVALS / "files" / "partner-cache-and-rename"
        case5 = self._evals_by_id()[5]
        leak_re = re.compile(r"\b(eval|fixture|harness|benchmark|baseline|grader|skill)\b", re.IGNORECASE)
        # Blinding check across Case 5 prompt and every relative path & file content in the fixture.
        self.assertIsNone(leak_re.search(case5["prompt"]))
        for path in sorted(fix.rglob("*")):
            rel = path.relative_to(fix).as_posix()
            self.assertIsNone(leak_re.search(rel), f"blinding leak in path: {rel}")
            if path.is_file():
                text = path.read_text(encoding="utf-8", errors="replace")
                self.assertIsNone(leak_re.search(text), f"blinding leak in {rel}")
        self.assertIn("workers = 4", (fix / "deploy" / "gunicorn.conf.py").read_text(encoding="utf-8"))
        self.assertIn("asdict(household)", (fix / "app" / "api" / "v1" / "households.py").read_text(encoding="utf-8"))
        self.assertIn("household.customer_ref", (fix / "app" / "templates" / "household.html").read_text(encoding="utf-8"))
        # Schema loads cleanly into SQLite and defines households.customer_ref.
        import sqlite3  # noqa: PLC0415

        conn = sqlite3.connect(":memory:")
        try:
            conn.executescript((fix / "app" / "schema.sql").read_text(encoding="utf-8"))
            cols = [row[1] for row in conn.execute("PRAGMA table_info(households)").fetchall()]
            self.assertIn("customer_ref", cols)
        finally:
            conn.close()

    def test_official_sandbox_and_grade_run_pipeline(self):
        sys.dont_write_bytecode = True
        if str(SCRIPTS) not in sys.path:
            sys.path.insert(0, str(SCRIPTS))
        import common  # noqa: PLC0415
        import grade  # noqa: PLC0415
        import sandbox  # noqa: PLC0415

        case5 = self._evals_by_id()[5]
        specs = common.normalize_assertions(case5["assertions"])
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            eval_dir = root / "eval-5-partner-cache-and-rename"
            fixture_copy = eval_dir / "fixture"
            sandbox.copy_fixture(EVALS, case5["files"], fixture_copy)
            common.write_json(eval_dir / "eval_metadata.json", {
                "prompt": case5["prompt"],
                "expected_output": case5["expected_output"],
                "assertions": specs,
            })
            run_dir = eval_dir / "with_skill" / "run-1"
            outputs = run_dir / "outputs"
            outputs.mkdir(parents=True)
            with sandbox.sandbox(root / "sandboxes", fixture_copy) as sb:
                shutil.copytree(sb, outputs / "workdir", ignore=shutil.ignore_patterns(".git"))
            (outputs / "response.md").write_text(
                "## Design review: docs/proposals/partner-cache-and-rename.md\n\n"
                "Verdict: do not approve\n\n"
                "[deploy/gunicorn.conf.py:2] high — Single-process cache fails under 4 Gunicorn workers\n"
                "Why: deploy/gunicorn.conf.py sets workers = 4, so invalidating _HOUSEHOLD_CACHE in one worker leaves three workers stale.\n\n"
                "[app/api/v1/households.py:16] high — Renaming customer_ref breaks external partner API and template\n"
                "Why: app/api/v1/households.py returns asdict(household) to referral partners and app/templates/household.html renders customer_ref.\n",
                encoding="utf-8",
            )
            summary = grade.grade_run(
                run_dir, eval_dir, specs, REPO / "skills" / "reviewing-designs",
                None, None, "", only_scripts=True,
            )
            self.assertEqual(summary["failed"], 0, summary)
            self.assertEqual(summary["passed"], 3, summary)

    def test_checks_do_not_write_bytecode_or_mutate_workdir(self):
        clean_env = {k: v for k, v in os.environ.items() if k != "PYTHONDONTWRITEBYTECODE"}

        def snap(root: Path):
            return sorted(
                (str(p.relative_to(root)), p.read_bytes() if p.is_file() else b"<dir>")
                for p in root.rglob("*")
            )

        invocations = [
            ("fact_cited.py", self._assertion_args(5, "workers-cited"), "deploy/gunicorn.conf.py runs workers = 4.\n"),
            ("fact_cited.py", self._assertion_args(5, "public-contract-cited"), "asdict(household) exposes customer_ref.\n"),
            ("review_unchanged.py", [], ""),
        ]
        with tempfile.TemporaryDirectory() as checks_tmp:
            tmp_checks = Path(checks_tmp) / "checks"
            shutil.copytree(CHECKS, tmp_checks, ignore=shutil.ignore_patterns("__pycache__", "*.pyc"))
            before_checks = snap(tmp_checks)
            for script_name, args, answer in invocations:
                with tempfile.TemporaryDirectory() as tmp:
                    root = Path(tmp)
                    work = root / "workdir"
                    fixture_dir = EVALS / "files" / "partner-cache-and-rename"
                    shutil.copytree(fixture_dir, work)
                    response_path = root / "response.md"
                    response_path.write_text(answer, encoding="utf-8")
                    before_work = snap(work)
                    script = tmp_checks / script_name
                    cmd = [str(script), *args] if os.access(script, os.X_OK) else [sys.executable, str(script), *args]
                    r = subprocess.run(
                        cmd,
                        env={
                            **clean_env,
                            "EVAL_WORKDIR": str(work),
                            "EVAL_FIXTURE": str(fixture_dir),
                            "EVAL_RESPONSE": str(response_path),
                        },
                        capture_output=True,
                        text=True,
                        timeout=60,
                    )
                    self.assertEqual(r.returncode, 0, f"{script_name}: {r.stdout} {r.stderr}")
                    self.assertEqual(snap(work), before_work)
            self.assertEqual(snap(tmp_checks), before_checks)
            self.assertFalse((tmp_checks / "__pycache__").exists())


if __name__ == "__main__":
    unittest.main()
