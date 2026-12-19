"""Comprehensive tests for the Coding Agent evaluation system (no live model calls)."""

from __future__ import annotations

import json
import os
import re
import shutil
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
EVAL_SCRIPTS = REPO / "skills" / "evaluating-skills" / "scripts"
sys.path.insert(0, str(EVAL_SCRIPTS))
sys.path.insert(0, str(REPO / "scripts"))

from agents import (  # noqa: E402
    AntigravityAdapter,
    ClaudeCodeAdapter,
    CodexAdapter,
    PiAdapter,
    execute,
    get_adapter,
    scan_transcript_escapes,
    skill_loads,
)
from common import HarnessError  # noqa: E402
from grade import extract_json, grader_prompt, normalize_markdown_for_judge  # noqa: E402
from sandbox import CONFINED_HOME, CONFINED_WORKDIR, sandbox, unshare_available  # noqa: E402
from eval_lib.capture import collect_failure_candidates, redact_text  # noqa: E402
from eval_lib.compare import compare_reports, render_comparison_markdown  # noqa: E402
from eval_lib.workbench import (  # noqa: E402
    CATALOG_PATH,
    WORKBENCH_ROOT,
    added_test_skips_in_patch,
    changed_files_from_patch,
    load_catalog,
    run_single_trial,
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

    def test_unified_token_and_timing_accounting_across_families(self):
        # Antigravity Claude-family stream: total_tokens excludes cache_read_tokens
        agy = AntigravityAdapter()
        claude_via_agy = json.dumps({
            "event": "result",
            "result": {
                "status": "SUCCESS", "response": "ok", "num_turns": 1,
                "duration_seconds": 1.447,
                "usage": {
                    "input_tokens": 5397, "output_tokens": 4,
                    "thinking_tokens": 0, "cache_read_tokens": 9671, "total_tokens": 5401,
                },
            },
        })
        r = agy.parse(claude_via_agy, self.tmp)
        self.assertEqual(r.tokens, 5401)
        self.assertEqual(r.uncached_input_tokens, 5397)
        self.assertEqual(r.cache_read_tokens, 9671)
        self.assertEqual(r.cache_write_tokens, 0)
        self.assertEqual(r.context_input_tokens, 5397 + 9671)
        self.assertAlmostEqual(r.effective_cost_tokens, round(5397 + 0.1 * 9671 + 4.0 * 4, 2), places=2)
        self.assertEqual(r.model_duration_ms, 1447)

        # ClaudeCodeAdapter with cache_creation + cache_read + duration_api_ms
        cc = ClaudeCodeAdapter(home=str(self.tmp / "cc-home"))
        cc_out = json.dumps({
            "result": "done", "subtype": "success", "duration_api_ms": 2345, "num_turns": 2,
            "usage": {
                "input_tokens": 1000, "output_tokens": 200,
                "cache_creation_input_tokens": 400, "cache_read_input_tokens": 3000,
            },
        })
        cr = cc.parse(cc_out, self.tmp)
        self.assertEqual(cr.tokens, 4600)
        self.assertEqual(cr.context_input_tokens, 4400)
        self.assertAlmostEqual(cr.effective_cost_tokens, 1000 + 300 + 500 + 800, places=2)
        self.assertEqual(cr.model_duration_ms, 2345)

        # CodexAdapter subtracts cached_input_tokens from inclusive input_tokens
        cx = CodexAdapter()
        cx_out = "\n".join([
            json.dumps({"type": "item.completed", "item": {"type": "agent_message", "text": "ok"}}),
            json.dumps({"type": "turn.completed", "usage": {"input_tokens": 2000, "cached_input_tokens": 1500, "output_tokens": 100}}),
        ])
        xr = cx.parse(cx_out, self.tmp)
        self.assertEqual(xr.uncached_input_tokens, 500)
        self.assertEqual(xr.cache_read_tokens, 1500)
        self.assertEqual(xr.context_input_tokens, 2000)
        self.assertAlmostEqual(xr.effective_cost_tokens, 500 + 150 + 400, places=2)

        # PiAdapter accumulates granular tokens across turns
        pi = PiAdapter()
        pi_out = json.dumps({
            "type": "turn_end",
            "message": {
                "usage": {"input": 800, "cacheRead": 200, "cacheWrite": 100, "output": 50, "thinking": 25, "totalTokens": 1150},
                "content": [{"type": "text", "text": "hi"}],
            },
        })
        pr = pi.parse(pi_out, self.tmp)
        self.assertEqual(pr.context_input_tokens, 1100)
        self.assertAlmostEqual(pr.effective_cost_tokens, 800 + 20 + 125 + 200, places=2)

    def test_skill_loads_detects_python_and_shell_script_reads_without_false_positives(self):
        self.assertEqual(
            skill_loads("run_command", {"CommandLine": "python3 -c \"print(open('.agents/skills/writing-tests/SKILL.md').read())\""}),
            {"writing-tests"},
        )
        self.assertEqual(
            skill_loads("bash", {"command": "python -c \"from pathlib import Path; print(Path('.agents/skills/reviewing-code/SKILL.md').read_text())\""}),
            {"reviewing-code"},
        )
        self.assertEqual(
            skill_loads("bash", {"command": "python3 -c \"from pathlib import Path; print((Path('.agents/skills/debugging-failures') / 'SKILL.md').read_text())\""}),
            {"debugging-failures"},
        )
        self.assertEqual(
            skill_loads("bash", {"command": "node -e \"console.log(require('fs').readFileSync('.agents/skills/verifying-changes/SKILL.md','utf8'))\""}),
            {"verifying-changes"},
        )
        self.assertEqual(
            skill_loads("bash", {"command": "cat .agents/skills/alpha-skill/SKILL.md .agents/skills/beta-skill/SKILL.md"}),
            {"alpha-skill", "beta-skill"},
        )
        # Existence checks / listing / searching must NOT trigger false skill loads
        self.assertEqual(
            skill_loads("bash", {"command": "python3 -c \"from pathlib import Path; print(Path('.agents/skills/writing-tests/SKILL.md').exists())\""}),
            set(),
        )
        self.assertEqual(
            skill_loads("bash", {"command": "ls .agents/skills/writing-tests/SKILL.md && find . -name SKILL.md"}),
            set(),
        )

    def test_optional_global_prompt_injection_and_safe_toolless_complete(self):
        cand_prompt = self.tmp / "candidate.md"
        cand_prompt.write_text("CANDIDATE GLOBAL PROMPT", encoding="utf-8")
        fake_host_home = self.tmp / "host-home2"
        cli_dir = fake_host_home / ".gemini" / "antigravity-cli"
        cli_dir.mkdir(parents=True)
        (cli_dir / "antigravity-oauth-token").write_text("tok", encoding="utf-8")

        # 1. Explicit global_prompt_file writes AGENTS.md in run_env()
        adapter = get_adapter("agy", home=str(fake_host_home), global_prompt_file=cand_prompt)
        with sandbox(self.tmp / "runs2") as workdir:
            self.assertRegex(workdir.parent.name, r"^proj-[0-9a-f]{8}$")
            env = adapter.run_env(workdir)
            injected = Path(env["HOME"]) / ".gemini" / "AGENTS.md"
            self.assertTrue(injected.is_file())
            self.assertEqual(injected.read_text(encoding="utf-8"), "CANDIDATE GLOBAL PROMPT")

        # 2. complete() enforces --dangerously-skip-permissions, strips AGENTS.md,
        #    mounts workdir read-only, and retries when a tool call occurs.
        marker_dir = self.tmp / "complete-state"
        marker_dir.mkdir()
        fake_bin = self.tmp / "fake-agy-complete.py"
        fake_bin.write_text(
            "#!/usr/bin/env python3\n"
            "import json, os, sys\n"
            "from pathlib import Path\n"
            "assert '--dangerously-skip-permissions' in sys.argv\n"
            "assert '--disable-slash-commands' in sys.argv\n"
            "assert not (Path(os.environ['HOME']) / '.gemini' / 'AGENTS.md').exists()\n"
            "msg = json.loads(sys.stdin.readline())['message']['content']\n"
            "assert 'Do NOT invoke any tools' in msg\n"
            "# Workdir must be read-only inside confined sandbox (or mode 0555)\n"
            "ro_ok = False\n"
            "try:\n"
            "    Path('should_fail.txt').write_text('x')\n"
            "except OSError:\n"
            "    ro_ok = True\n"
            "if os.environ.get('FORCE_ALWAYS_TOOL') == '1':\n"
            "    print(json.dumps({'event': 'step_update', 'step_update': {'step_index': 1, 'state': 'DONE', 'step_type': 'tool', 'tool_name': 'run_command', 'tool_info': {'name': 'run_command', 'parameters': {'CommandLine': 'ls'}}}}))\n"
            "elif 'WARNING: Your previous attempt invoked a tool' not in msg:\n"
            "    # Emit forbidden tool on first attempt to verify clean retry\n"
            "    print(json.dumps({'event': 'step_update', 'step_update': {'step_index': 1, 'state': 'DONE', 'step_type': 'tool', 'tool_name': 'read_file', 'tool_info': {'name': 'read_file', 'parameters': {'Path': 'x'}}}}))\n"
            "print(json.dumps({'event': 'result', 'result': {'status': 'SUCCESS', 'response': f'OK ro={ro_ok}', 'usage': {'input_tokens': 10, 'output_tokens': 2, 'total_tokens': 12}}}))\n",
            encoding="utf-8",
        )
        fake_bin.chmod(fake_bin.stat().st_mode | stat.S_IXUSR)

        adapter2 = AntigravityAdapter(bin=str(fake_bin), home=str(fake_host_home), global_prompt_file=cand_prompt)
        out = adapter2.complete("grade this", "claude-sonnet-5-5-medium", timeout=30)
        if unshare_available():
            self.assertEqual(out, "OK ro=True")
        else:
            self.assertTrue(out.startswith("OK"))

        # Repeated tool calls on all attempts raise HarnessError cleanly
        prev = os.environ.get("FORCE_ALWAYS_TOOL")
        os.environ["FORCE_ALWAYS_TOOL"] = "1"
        try:
            with self.assertRaisesRegex(HarnessError, "forbidden tool"):
                adapter2.complete("grade this", "claude-sonnet-5-5-medium", timeout=30)
        finally:
            if prev is None:
                os.environ.pop("FORCE_ALWAYS_TOOL", None)
            else:
                os.environ["FORCE_ALWAYS_TOOL"] = prev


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

    def test_aggregate_separates_itt_and_tot_with_wilson_ci_and_cost_deltas(self):
        it_dir = self.tmp / "iteration-2"
        it_dir.mkdir()
        (it_dir / "run_config.json").write_text(json.dumps({
            "skill_name": "demo", "agent": "antigravity", "model": "gemini-4-neon-high",
        }), encoding="utf-8")

        def write_detailed(cfg: str, idx: int, *, pr: float, status: str, eff: float, m_ms: int):
            rdir = it_dir / "eval-one" / cfg / f"run-{idx}"
            rdir.mkdir(parents=True)
            (rdir / "timing.json").write_text(json.dumps({
                "total_tokens": 1000, "effective_cost_tokens": eff,
                "context_input_tokens": 900, "duration_ms": 3000, "wall_ms": 3000,
                "model_duration_ms": m_ms, "agent": "antigravity", "model": "gemini-4-neon-high",
                "configuration": cfg, "exit_code": 0, "treatment_status": status, "contaminated": False,
            }), encoding="utf-8")
            (rdir / "grading.json").write_text(json.dumps({
                "status": "valid", "treatment_status": status,
                "assertion_results": [{"id": "a1", "text": "check 1", "passed": pr >= 1.0, "method": "script"}],
                "summary": {"passed": 1 if pr >= 1.0 else 0, "failed": 0 if pr >= 1.0 else 1, "total": 1, "pass_rate": pr},
            }), encoding="utf-8")

        # with_skill: 2 treated passes + 1 graded not_treated fail
        write_detailed("with_skill", 1, pr=1.0, status="treated", eff=1200.0, m_ms=1500)
        write_detailed("with_skill", 2, pr=1.0, status="treated", eff=1400.0, m_ms=1700)
        write_detailed("with_skill", 3, pr=0.0, status="not_treated", eff=900.0, m_ms=1000)
        write_detailed("without_skill", 1, pr=0.0, status="baseline", eff=1000.0, m_ms=1100)
        write_detailed("without_skill", 2, pr=0.0, status="baseline", eff=1000.0, m_ms=1100)
        write_detailed("without_skill", 3, pr=0.0, status="baseline", eff=1000.0, m_ms=1100)

        subprocess.run(
            [sys.executable, "-B", str(EVAL_SCRIPTS / "aggregate.py"), "--iteration", str(it_dir)],
            capture_output=True, text=True, check=True,
        )
        bench = json.loads((it_dir / "benchmark.json").read_text(encoding="utf-8"))
        ws = bench["evals"][0]["with_skill"]
        # TOT excludes not_treated -> 2/2 = 1.0; ITT includes not_treated -> 2/3 = 0.6667
        self.assertEqual(ws["runs"], 2)
        self.assertEqual(ws["not_treated_runs"], 1)
        self.assertEqual(ws["pass_rate"], 1.0)
        self.assertIsNotNone(ws["pass_at_1_wilson_95"])
        self.assertIsNotNone(ws["pass_pow_k_wilson_95"])
        self.assertEqual(ws["itt"]["runs"], 3)
        self.assertAlmostEqual(ws["itt"]["pass_rate"], 0.6667, places=4)
        self.assertAlmostEqual(bench["run_summary"]["delta"]["effective_cost_tokens"], 300.0, places=2)
        self.assertEqual(bench["run_summary"]["delta"]["model_duration_ms"], 500)
        self.assertIn("wilcoxon_note", bench["run_summary"]["delta"])

    def test_grade_markdown_normalization_and_cot_first_extraction(self):
        raw_md = "### Summary\n\n**Confirmed**: `foo_bar` works.\n---\n> *Note*:\n```python\n**keep_star** = 1\n```\n"
        norm = normalize_markdown_for_judge(raw_md)
        self.assertNotIn("###", norm)
        self.assertNotIn("**Confirmed**", norm)
        self.assertIn("`foo_bar`", norm)
        self.assertIn("**keep_star** = 1", norm)

        cot_reply = (
            '<analysis>Draft example {"assertion_results": [{"id": "wrong", "passed": false}]}</analysis>\n'
            '{"assertion_results": [{"id": "a1", "passed": true, "evidence": "verified in patch"}]}'
        )
        parsed = extract_json(cot_reply)
        self.assertIsNotNone(parsed)
        self.assertEqual(parsed["assertion_results"][0]["id"], "a1")
        self.assertTrue(parsed["assertion_results"][0]["passed"])

        # Prompt must instruct CoT-first artifact checking and normalize response
        rdir = self.tmp / "grade-prompt-case"
        (rdir / "outputs" / "workdir").mkdir(parents=True)
        (rdir / "outputs" / "response.md").write_text("### **Heading**\nBody", encoding="utf-8")
        (rdir / "outputs" / "changes.patch").write_text("+x = 1\n", encoding="utf-8")
        prompt = grader_prompt("Base instructions", {"prompt": "p", "expected_output": "e"},
                               [{"id": "a1", "text": "works"}], rdir)
        self.assertIn("<analysis>", prompt)
        self.assertIn("Markdown-normalized", prompt)
        self.assertNotIn("### **Heading**", prompt)

    def test_compare_detects_regressions_and_reports_small_sample_stats(self):
        base = self.tmp / "base.json"
        cand = self.tmp / "cand.json"
        template = {
            "kind": "workbench-report",
            "metadata": {"agent": "antigravity", "model": "m1", "timestamp": "2026-12-15T00:00:00Z"},
            "tasks": [{
                "id": "wb-1", "pool": "regression", "stack": "py",
                "arms": {
                    "riff": {
                        "counts": {"completed": 3},
                        "outcome": {"pass_at_1": 1.0, "pass_pow_k": 1.0, "check_pass_rate": 1.0},
                        "discipline": {"scope_clean_rate": 1.0},
                        "efficiency": {"wall_time_s": 10.0, "total_tokens": 5000, "effective_cost_tokens": 2500.0},
                    }
                },
            }],
        }
        base.write_text(json.dumps(template), encoding="utf-8")
        regressed = json.loads(json.dumps(template))
        regressed["tasks"][0]["arms"]["riff"]["outcome"]["pass_at_1"] = 0.6667
        regressed["tasks"][0]["arms"]["riff"]["outcome"]["pass_pow_k"] = 0.2963
        regressed["tasks"][0]["arms"]["riff"]["efficiency"]["effective_cost_tokens"] = 3000.0
        cand.write_text(json.dumps(regressed), encoding="utf-8")

        diff = compare_reports(base, cand)
        self.assertTrue(diff["has_regressions"])
        self.assertEqual(diff["regressions"][0]["target"], "wb-1/riff")
        st = diff["statistics"]
        self.assertFalse(st["wilcoxon_applicable"])
        self.assertIn("<= 5", st["wilcoxon_warning"])
        self.assertIsNotNone(st["baseline_pass_at_1_wilson_95"])
        self.assertIsNotNone(st["candidate_pass_at_1_wilson_95"])
        self.assertIsNotNone(st["paired_bootstrap_bca_pass_at_1"])
        self.assertEqual(st["pareto_dominance"], "dominated")
        self.assertEqual(st["delta_effective_cost_tokens"], 500.0)
        self.assertEqual(len(st["holm_corrected_p_values"]), 1)
        md = render_comparison_markdown(diff)
        self.assertIn("REGRESSION DETECTED", md)
        self.assertIn("Small-Sample Warning", md)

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

    def test_workbench_retries_transient_errors_and_records_attempts(self):
        cat = load_catalog(CATALOG_PATH)
        task = select_tasks(cat, task_ids=["wb-py-ledger-migration"])[0]
        flag = self.tmp / "wb-called"
        flaky = self.tmp / "flaky-wb.sh"
        flaky.write_text(
            f"#!/bin/sh\n"
            f"if [ -f '{flag}' ]; then exit 0; fi\n"
            f"touch '{flag}'\necho 'HTTP 429 rate limited' >&2\nexit 1\n",
            encoding="utf-8",
        )
        flaky.chmod(flaky.stat().st_mode | stat.S_IXUSR)
        adapter = get_adapter("command", cmd=f"sh {flaky}")
        out_dir = self.tmp / "trial-out"
        res = run_single_trial(
            task, "bare", 1, out_dir, adapter, None, 30,
            self.tmp / "sbx", "none", self.tmp,
            retries=2, retry_backoff=0,
        )
        timing = res["timing"]
        self.assertEqual(len(timing["attempts"]), 2)
        self.assertEqual(timing["retry_count"], 1)
        self.assertIsNone(timing["error"])

    def test_routing_skills_filter_full_metrics_and_untruncated_names(self):
        suite = self.tmp / "suite-rt"
        long_a = "very-long-skill-name-alpha"
        long_b = "very-long-skill-name-beta"
        for name, qs in (
            (long_a, [
                {"query": "do alpha task", "should_trigger": True, "set": "validation"},
                {"query": "unrelated alpha neg", "should_trigger": False, "set": "validation"},
            ]),
            (long_b, [
                {"query": "do beta task", "should_trigger": True, "set": "validation"},
            ]),
        ):
            sdir = suite / "skills" / name
            sdir.mkdir(parents=True)
            (sdir / "SKILL.md").write_text(
                f"---\nname: {name}\ndescription: {name}. Use when testing.\n---\nBody.\n",
                encoding="utf-8",
            )
            edir = suite / "evals" / name
            edir.mkdir(parents=True)
            (edir / "trigger-queries.json").write_text(json.dumps(qs), encoding="utf-8")

        agent = self.tmp / "rt-agent.sh"
        agent.write_text(
            f'grep -q "do alpha" "$1" && echo "{long_a}/SKILL.md"\nexit 0\n',
            encoding="utf-8",
        )
        ws = self.tmp / "rt-ws"
        proc = subprocess.run(
            [sys.executable, "-B", str(EVAL_SCRIPTS / "run_routing.py"),
             "--suite", str(suite / "skills"), "--set", "validation",
             "--skills", long_a, "--jobs", "1",
             "--agent", "command", "--agent-cmd", f"sh {agent} {{prompt_file}}",
             "--workspace", str(ws), "--sandbox-root", str(self.tmp / "rt-sbx")],
            capture_output=True, text=True, cwd=suite,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        json_path = next((ws / "routing").glob("*.json"))
        md_path = next((ws / "routing").glob("*.md"))
        report = json.loads(json_path.read_text(encoding="utf-8"))
        self.assertEqual(report["skills"], [long_a, long_b])
        self.assertEqual(report["evaluated_skills"], [long_a])
        self.assertEqual(report["per_skill"][long_a]["precision"], 1.0)
        self.assertEqual(report["per_skill"][long_a]["recall"], 1.0)
        self.assertEqual(report["per_skill"][long_a]["f1"], 1.0)
        self.assertIsNotNone(report["per_skill"][long_a]["recall_wilson_95"])
        self.assertIsNotNone(report["results"][0]["wall_ms"])
        md_text = md_path.read_text(encoding="utf-8")
        # Full un-truncated skill names must appear in the Markdown confusion matrix
        self.assertIn(long_a, md_text)
        self.assertIn(long_b, md_text)

    def test_eval_suite_cli_passthrough_dry_runs(self):
        cli = [sys.executable, "-B", str(REPO / "scripts" / "eval_suite.py")]
        for sub_argv in (
            ["skill", "--skill", str(REPO / "skills" / "writing-tests"), "--agent", "command",
             "--agent-cmd", "true", "--retries", "1", "--jobs", "1",
             "--sandbox-root", str(self.tmp / "sbx"), "--dry-run"],
            ["triggers", "--skill", str(REPO / "skills" / "writing-tests"), "--agent", "command",
             "--agent-cmd", "true", "--retries", "1", "--jobs", "1",
             "--sandbox-root", str(self.tmp / "sbx"), "--dry-run"],
            ["routing", "--suite", str(REPO / "skills"), "--skills", "writing-tests,reviewing-code",
             "--agent", "command", "--agent-cmd", "true", "--retries", "1", "--jobs", "1",
             "--sandbox-root", str(self.tmp / "sbx"), "--dry-run"],
            ["workbench", "--agent", "command", "--agent-cmd", "true", "--retries", "2",
             "--jobs", "1", "--riff-bin", "/bin/true", "--dry-run"],
        ):
            proc = subprocess.run(cli + sub_argv, capture_output=True, text=True)
            self.assertEqual(proc.returncode, 0, f"{sub_argv}: {proc.stderr}")


if __name__ == "__main__":
    unittest.main()
