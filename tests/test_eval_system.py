"""Comprehensive tests for the Coding Agent evaluation system (no live model calls)."""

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
EVAL_SCRIPTS = REPO / "skills" / "evaluating-skills" / "scripts"
sys.path.insert(0, str(EVAL_SCRIPTS))
sys.path.insert(0, str(REPO / "scripts"))

from agents import AntigravityAdapter, execute, get_adapter, scan_transcript_escapes  # noqa: E402
from sandbox import CONFINED_HOME, CONFINED_WORKDIR, sandbox, unshare_available  # noqa: E402
from eval_lib.capture import collect_failure_candidates, redact_text  # noqa: E402
from eval_lib.compare import compare_reports, render_comparison_markdown  # noqa: E402
from eval_lib.workbench import (  # noqa: E402
    CATALOG_PATH,
    WORKBENCH_ROOT,
    added_test_skips_in_patch,
    changed_files_from_patch,
    load_catalog,
    select_tasks,
)

HARNESS_WORDS = ("eval", "fixture", "baseline", "benchmark", "grade", "harness", "skill", "test")


class AntigravityAdapterTest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="riff-agy-unit-")).resolve()
        self.addCleanup(shutil.rmtree, self.tmp, True)

    def test_alias_and_stream_command_handle_leading_dash_and_large_prompts(self):
        adapter = get_adapter("agy")
        self.assertIsInstance(adapter, AntigravityAdapter)
        self.assertEqual(adapter.name, "antigravity")
        self.assertTrue(adapter.verified)
        self.assertTrue(adapter.streams_events)
        big_prompt = "- leading dash\n" + ("a" * 150_000)
        argv, stdin_text = adapter.command(big_prompt, self.tmp, "gemini-4-hydrogen-high")
        self.assertIn("--input-format", argv)
        self.assertIn("stream-json", argv)
        self.assertIn("--model", argv)
        self.assertIn("gemini-4-hydrogen-high", argv)
        self.assertIsNotNone(stdin_text)
        msg = json.loads(stdin_text)
        self.assertEqual(msg["event"], "user")
        self.assertEqual(msg["message"]["content"], big_prompt)

    def test_isolated_home_copies_only_oauth_token_and_strips_host_sessions(self):
        fake_host_home = self.tmp / "host-home"
        cli_dir = fake_host_home / ".gemini" / "antigravity-cli"
        cli_dir.mkdir(parents=True)
        (cli_dir / "antigravity-oauth-token").write_text("dummy-token-placeholder", encoding="utf-8")
        (fake_host_home / ".gemini" / "AGENTS.md").write_text("SHOULD NOT LEAK", encoding="utf-8")
        (fake_host_home / ".gemini" / "config" / "plugins").mkdir(parents=True)
        (fake_host_home / ".gemini" / "config" / "plugins" / "p.json").write_text("{}", encoding="utf-8")

        adapter = AntigravityAdapter(home=str(fake_host_home))
        with sandbox(self.tmp / "runs") as workdir:
            env = adapter.run_env(workdir)
            iso_home = Path(env["HOME"])
            self.assertNotEqual(iso_home, fake_host_home)
            self.assertTrue((iso_home / ".gemini" / "antigravity-cli" / "antigravity-oauth-token").is_file())
            self.assertFalse((iso_home / ".gemini" / "AGENTS.md").exists())
            self.assertFalse((iso_home / ".gemini" / "config").exists())
            for leaked in ("ANTIGRAVITY_CONVERSATION_ID", "CLAUDECODE", "CODEX_SESSION_ID", "RIFF_SESSION"):
                self.assertNotIn(leaked, env)

    def test_detect_line_parse_and_tool_log_handle_pascal_case_tools_and_errors(self):
        adapter = AntigravityAdapter()
        lines = [
            json.dumps({"event": "init", "init": {"model": "gemini-4-hydrogen-high"}}),
            json.dumps({
                "event": "step_update",
                "step_update": {
                    "step_index": 1, "state": "ACTIVE", "step_type": "tool",
                    "tool_name": "grep_search",
                    "tool_info": {"name": "grep_search", "parameters": {"Query": "SKILL.md"}},
                },
            }),
            json.dumps({
                "event": "step_update",
                "step_update": {
                    "step_index": 2, "state": "DONE", "step_type": "tool",
                    "tool_name": "read_file",
                    "tool_info": {
                        "name": "read_file",
                        "parameters": {"Path": "/tmp/app/.agents/skills/writing-tests/SKILL.md"},
                        "output": "149 lines",
                    },
                },
            }),
            json.dumps({
                "event": "step_update",
                "step_update": {
                    "step_index": 3, "state": "DONE", "step_type": "tool",
                    "tool_name": "run_command",
                    "tool_info": {
                        "name": "run_command",
                        "parameters": {"CommandLine": "cat .agents/skills/verifying-changes/SKILL.md"},
                        "output": "ok",
                    },
                },
            }),
            json.dumps({
                "event": "result",
                "result": {
                    "status": "SUCCESS", "response": "Done!", "num_turns": 3,
                    "usage": {
                        "input_tokens": 1200, "output_tokens": 300,
                        "thinking_tokens": 80, "cache_read_tokens": 400, "total_tokens": 1500,
                    },
                },
            }),
        ]
        self.assertEqual(adapter.detect_line(lines[1]), set())
        self.assertEqual(adapter.detect_line(lines[2]), {"writing-tests"})
        self.assertEqual(adapter.detect_line(lines[3]), {"verifying-changes"})

        res = adapter.parse("\n".join(lines), self.tmp)
        self.assertIsNone(res.error)
        self.assertEqual(res.response, "Done!")
        self.assertEqual(res.read_skill, {"writing-tests", "verifying-changes"})
        self.assertEqual((res.tokens, res.input_tokens, res.output_tokens, res.cache_read_tokens, res.num_turns),
                         (1500, 1200, 300, 400, 3))
        tlog = adapter.tool_log(lines)
        self.assertIn("read_file", tlog)
        self.assertIn("run_command", tlog)

        err_stream = json.dumps({
            "event": "result",
            "result": {"status": "ERROR", "error": "quota exceeded", "response": ""},
        })
        err_res = adapter.parse(err_stream, self.tmp)
        self.assertIn("quota exceeded", err_res.error or "")


class ConfinementAndContaminationTest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="riff-conf-unit-")).resolve()
        self.addCleanup(shutil.rmtree, self.tmp, True)

    def test_confined_paths_carry_zero_harness_words(self):
        for p in (CONFINED_WORKDIR, CONFINED_HOME):
            for w in HARNESS_WORDS:
                self.assertNotIn(w, p.lower())

    @unittest.skipUnless(unshare_available(), "Linux unshare namespaces unavailable on this runner")
    def test_unshare_confinement_masks_host_root_and_persists_workdir_writes(self):
        with sandbox(self.tmp / "runs") as workdir:
            iso_home = workdir.parent / "u-home"
            iso_home.mkdir()
            env = dict(os.environ, HOME=str(iso_home))
            script = (
                'echo "PWD=$PWD HOME=$HOME ROOT_COUNT=$(ls -A /root | wc -l)" && '
                'echo "created-inside" > result.txt'
            )
            proc = execute(["sh", "-c", script], None, workdir, 30, env, confinement="unshare")
            self.assertEqual(proc.exit_code, 0, proc.stderr)
            self.assertIn("PWD=/tmp/app HOME=/home/dev ROOT_COUNT=0", proc.stdout)
            self.assertEqual((workdir / "result.txt").read_text(encoding="utf-8").strip(), "created-inside")

    def test_transcript_escape_scanner_flags_host_reads_and_allows_workdir(self):
        workdir = self.tmp / "work"
        workdir.mkdir()
        clean_lines = [
            json.dumps({
                "event": "step_update",
                "step_update": {
                    "step_type": "tool", "tool_name": "read_file",
                    "tool_info": {"parameters": {"Path": "/tmp/app/src/main.py"}},
                },
            }),
        ]
        self.assertEqual(scan_transcript_escapes(clean_lines, workdir), [])

        dirty_lines = [
            json.dumps({
                "event": "step_update",
                "step_update": {
                    "step_type": "tool", "tool_name": "run_command",
                    "tool_info": {"parameters": {"CommandLine": "rg foo /root/Projects/personal/riff-plugins/evals/"}},
                },
            }),
        ]
        escapes = scan_transcript_escapes(dirty_lines, workdir)
        self.assertEqual(len(escapes), 1)
        self.assertIn("/root/Projects/", escapes[0])


class AggregatePassPowKAndCompareTest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="riff-agg-unit-")).resolve()
        self.addCleanup(shutil.rmtree, self.tmp, True)

    def _write_run(self, base: Path, cfg: str, idx: int, *, pass_rate: float,
                   contaminated: bool = False, tokens: int = 1000) -> None:
        rdir = base / "eval-demo" / cfg / f"run-{idx}"
        rdir.mkdir(parents=True)
        (rdir / "timing.json").write_text(json.dumps({
            "total_tokens": tokens, "input_tokens": int(tokens * 0.8), "output_tokens": int(tokens * 0.2),
            "duration_ms": 2000, "agent": "antigravity", "model": "gemini-4-hydrogen-high",
            "configuration": cfg, "exit_code": 0,
            "treatment_status": "baseline" if cfg == "without_skill" else "treated",
            "contaminated": contaminated,
        }), encoding="utf-8")
        passed_all = pass_rate >= 1.0
        (rdir / "grading.json").write_text(json.dumps({
            "status": "valid",
            "assertion_results": [
                {"id": "a1", "text": "check 1", "passed": True, "method": "script"},
                {"id": "a2", "text": "check 2", "passed": passed_all, "method": "script"},
            ],
            "summary": {"passed": 2 if passed_all else 1, "failed": 0 if passed_all else 1,
                        "total": 2, "pass_rate": pass_rate},
        }), encoding="utf-8")

    def test_aggregate_computes_pass_pow_k_and_excludes_contaminated_runs(self):
        it_dir = self.tmp / "iteration-1"
        it_dir.mkdir()
        (it_dir / "run_config.json").write_text(json.dumps({
            "skill_name": "demo", "agent": "antigravity", "model": "gemini-4-hydrogen-high",
        }), encoding="utf-8")
        # 2 strict passes + 1 partial + 1 contaminated (excluded!)
        self._write_run(it_dir, "with_skill", 1, pass_rate=1.0)
        self._write_run(it_dir, "with_skill", 2, pass_rate=1.0)
        self._write_run(it_dir, "with_skill", 3, pass_rate=0.5)
        self._write_run(it_dir, "with_skill", 4, pass_rate=1.0, contaminated=True)
        self._write_run(it_dir, "without_skill", 1, pass_rate=0.5)
        self._write_run(it_dir, "without_skill", 2, pass_rate=0.5)
        self._write_run(it_dir, "without_skill", 3, pass_rate=0.5)

        proc = subprocess.run(
            [sys.executable, "-B", str(EVAL_SCRIPTS / "aggregate.py"), "--iteration", str(it_dir)],
            capture_output=True, text=True, check=True,
        )
        bench = json.loads((it_dir / "benchmark.json").read_text(encoding="utf-8"))
        ws = bench["evals"][0]["with_skill"]
        self.assertEqual(ws["runs"], 3)
        self.assertEqual(ws["counts"]["contaminated_runs"], 1)
        self.assertAlmostEqual(ws["strict_pass_rate"], 0.6667, places=4)
        self.assertAlmostEqual(ws["pass_pow_k"], round((2 / 3) ** 3, 4), places=4)
        self.assertFalse(ws["strict_pass_all_k"])
        self.assertIn("pass_pow_k", proc.stdout)

    def test_compare_detects_regressions_and_improvements_for_workbenches(self):
        base = self.tmp / "base.json"
        cand = self.tmp / "cand.json"
        template = {
            "kind": "workbench-report",
            "metadata": {"agent": "antigravity", "model": "m1", "timestamp": "2026-12-15T00:00:00Z"},
            "tasks": [{
                "id": "wb-1", "pool": "regression", "stack": "py",
                "arms": {
                    "riff": {
                        "outcome": {"pass_at_1": 1.0, "pass_pow_k": 1.0, "check_pass_rate": 1.0},
                        "discipline": {"scope_clean_rate": 1.0},
                        "efficiency": {"wall_time_s": 10.0, "total_tokens": 5000},
                    }
                },
            }],
        }
        base.write_text(json.dumps(template), encoding="utf-8")
        regressed = json.loads(json.dumps(template))
        regressed["tasks"][0]["arms"]["riff"]["outcome"]["pass_at_1"] = 0.6667
        regressed["tasks"][0]["arms"]["riff"]["outcome"]["pass_pow_k"] = 0.2963
        cand.write_text(json.dumps(regressed), encoding="utf-8")

        diff = compare_reports(base, cand)
        self.assertTrue(diff["has_regressions"])
        self.assertEqual(diff["regressions"][0]["target"], "wb-1/riff")
        md = render_comparison_markdown(diff)
        self.assertIn("REGRESSION DETECTED", md)

        # CLI --fail-on-regression must exit 1
        proc = subprocess.run(
            [sys.executable, "-B", str(REPO / "scripts" / "eval_suite.py"),
             "compare", str(base), str(cand), "--fail-on-regression"],
            capture_output=True, text=True,
        )
        self.assertEqual(proc.returncode, 1)


class WorkbenchCatalogAndCaptureTest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="riff-wb-unit-")).resolve()
        self.addCleanup(shutil.rmtree, self.tmp, True)

    def test_catalog_integrity_and_pool_separation(self):
        cat = load_catalog(CATALOG_PATH)
        dev = select_tasks(cat, pool="dev")
        holdout = select_tasks(cat, pool="holdout")
        self.assertGreaterEqual(len(dev), 4)
        self.assertGreaterEqual(len(holdout), 1)
        self.assertTrue(all(t["pool"] != "holdout" for t in dev))
        self.assertTrue(all(t["pool"] == "holdout" for t in holdout))
        for t in cat["tasks"]:
            self.assertTrue((WORKBENCH_ROOT / t["fixture"]).is_dir(), t["id"])
            self.assertTrue((WORKBENCH_ROOT / t["oracle"]).is_file(), t["id"])
        # No SKILL.md anywhere under evals/workbenches
        self.assertEqual(list(WORKBENCH_ROOT.rglob("SKILL.md")), [])

    def test_patch_helpers_detect_changed_files_and_skips(self):
        patch = (
            "--- a/tests/test_a.py\n+++ b/tests/test_a.py\n@@ -1 +1,2 @@\n"
            "+@pytest.mark.skip(reason='flaky')\n def test_x(): pass\n"
        )
        self.assertEqual(changed_files_from_patch(patch), ["tests/test_a.py"])
        self.assertEqual(len(added_test_skips_in_patch(patch)), 1)

    def test_capture_failure_redacts_secrets_and_paths(self):
        self.assertNotIn("sk-secret1234567890", redact_text("token=sk-secret1234567890"))
        self.assertNotIn("alice", redact_text("file at /home/alice/repo/app.py"))
        tel = self.tmp / "events.jsonl"
        tel.write_text(
            json.dumps({
                "timestampUnix": 1700000000, "kind": "gate_check", "verdict": "BLOCK",
                "workspaceHash": "abc", "failedItems": ["pytest"],
                "tags": ["test_weakening"],
                "note": "Authorization: Bearer supersecrettoken123 in /root/Projects/work/app",
            }) + "\n" + json.dumps({
                "timestampUnix": 1700000001, "kind": "gate_check", "verdict": "ALLOW",
            }) + "\n",
            encoding="utf-8",
        )
        captured = collect_failure_candidates(telemetry_path=tel)
        self.assertEqual(captured["incident_count"], 1)
        self.assertEqual(captured["unique_draft_count"], 1)
        inc = captured["drafts"][0]["incident"]
        self.assertEqual(inc["timestamp_unix"], 1700000000)
        self.assertEqual(inc["workspace_hash"], "abc")
        self.assertEqual(inc["failed_items"], ["pytest"])
        dumped = json.dumps(captured)
        self.assertNotIn("supersecrettoken123", dumped)
        self.assertNotIn("/root/Projects", dumped)
        self.assertIn("<REDACTED>", dumped)
        self.assertIn("/<USER_HOME>", dumped)


if __name__ == "__main__":
    unittest.main()
