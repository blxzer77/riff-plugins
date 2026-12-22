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
from unittest import mock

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
        # Codex-style `/bin/bash -lc '...'` wrapped shell commands
        self.assertEqual(
            skill_loads("command_execution", "/bin/bash -lc 'cat .agents/skills/debugging-failures/SKILL.md'"),
            {"debugging-failures"},
        )
        self.assertEqual(
            skill_loads("command_execution", "/bin/bash -lc 'ls .agents/skills/debugging-failures/SKILL.md'"),
            set(),
        )

    def test_codex_adapter_isolated_home_and_unshare_symlink_dereference(self):
        fake_host = self.tmp / "fake-codex-host"
        codex_dir = fake_host / ".codex"
        codex_dir.mkdir(parents=True)
        (codex_dir / "auth.json").write_text('{"token":"dummy"}', encoding="utf-8")
        (codex_dir / "config.toml").write_text('model = "should-not-copy"\n', encoding="utf-8")
        (codex_dir / "AGENTS.md").write_text("HOST RULES MUST NOT LEAK\n", encoding="utf-8")

        cx = CodexAdapter(home=str(fake_host))
        with sandbox(self.tmp / "cx-runs") as workdir:
            env = cx.run_env(workdir)
            iso_codex = Path(env["CODEX_HOME"])
            self.assertEqual(iso_codex, Path(env["HOME"]) / ".codex")
            self.assertTrue((iso_codex / "auth.json").is_file())
            self.assertEqual((iso_codex / "auth.json").stat().st_mode & 0o777, 0o600)
            self.assertFalse((iso_codex / "config.toml").exists())
            self.assertFalse((iso_codex / "AGENTS.md").exists())
            argv, stdin_text = cx.command("hi", workdir, "o3")
            self.assertIn("--ignore-user-config", argv)
            self.assertIn("--ignore-rules", argv)
            self.assertIn("--dangerously-bypass-approvals-and-sandbox", argv)
            self.assertEqual(stdin_text, "hi")

        cx_out = "\n".join([
            json.dumps({"type": "item.completed", "item": {"type": "command_execution", "command": "/bin/bash -lc 'cat .agents/skills/debugging-failures/SKILL.md'"}}),
            json.dumps({"type": "item.completed", "item": {"type": "agent_message", "text": "done"}}),
            json.dumps({"type": "turn.completed", "usage": {"input_tokens": 2000, "cached_input_tokens": 1200, "cache_write_input_tokens": 200, "output_tokens": 80, "reasoning_output_tokens": 30}}),
        ])
        xr = cx.parse(cx_out, self.tmp)
        self.assertEqual(xr.read_skill, {"debugging-failures"})
        self.assertEqual(xr.uncached_input_tokens, 600)
        self.assertEqual(xr.cache_read_tokens, 1200)
        self.assertEqual(xr.cache_write_tokens, 200)
        self.assertEqual(xr.thinking_tokens, 30)

        # Glob reads (`cat .agents/skills/*/SKILL.md`) expand to installed skill names and never emit `*`
        glob_wd = self.tmp / "glob-wd"
        for sname in ("debugging-failures", "verifying-changes"):
            sd = glob_wd / ".agents" / "skills" / sname
            sd.mkdir(parents=True)
            (sd / "SKILL.md").write_text("---\nname: " + sname + "\n---\n", encoding="utf-8")
        cx_glob_out = json.dumps({
            "type": "item.completed",
            "item": {"type": "command_execution", "command": "/bin/bash -lc 'cat .agents/skills/*/SKILL.md'"},
        })
        self.assertEqual(cx.parse(cx_glob_out, glob_wd).read_skill, {"debugging-failures", "verifying-changes"})
        self.assertEqual(cx.parse(cx_glob_out, self.tmp / "empty-wd").read_skill, set())
        cx_brace_out = json.dumps({
            "type": "item.completed",
            "item": {"type": "command_execution", "command": '/bin/bash -lc "cat .agents/skills/{debugging-failures,writing-tests,verifying-changes}/SKILL.md"'},
        })
        self.assertEqual(
            cx.parse(cx_brace_out, glob_wd).read_skill,
            {"debugging-failures", "writing-tests", "verifying-changes"},
        )
        # Codex error events carry a string `message`; escape scanning must not crash on them.
        cx_err_lines = [
            json.dumps({"type": "error", "message": "stream disconnected before completion"}),
            json.dumps({"type": "item.completed", "item": {"type": "command_execution", "command": "ls"}}),
        ]
        self.assertEqual(scan_transcript_escapes(cx_err_lines, glob_wd, confinement="unshare"), [])

        if unshare_available():
            from sandbox import wrap_confined
            real_dir = self.tmp / "pkg" / "bin"
            link_dir = self.tmp / "local" / "bin"
            real_dir.mkdir(parents=True)
            link_dir.mkdir(parents=True)
            real_exe = real_dir / "mytool"
            real_exe.write_text("#!/bin/sh\necho ok\n", encoding="utf-8")
            real_exe.chmod(0o755)
            link_exe = link_dir / "mytool"
            link_exe.symlink_to(real_exe)
            with sandbox(self.tmp / "sym-runs") as workdir:
                env = dict(os.environ, HOME=str(workdir.parent / "u-home"))
                wrapped, _, cenv = wrap_confined([str(link_exe)], workdir, env)
                proc = subprocess.run(wrapped, cwd=workdir, env=cenv, capture_output=True, text=True, timeout=15)
                self.assertEqual(proc.returncode, 0, proc.stderr)
                self.assertEqual(proc.stdout.strip(), "ok")

    def test_codex_adapter_stages_sanitized_custom_providers_and_profiles(self):
        fake_host = self.tmp / "fake-codex-tf"
        codex_dir = fake_host / ".codex"
        codex_dir.mkdir(parents=True)
        fake_key = fake_host / "provider.key"
        fake_key.write_text("dummy-provider-token\n", encoding="utf-8")
        (codex_dir / "auth.json").write_text('{"token":"dummy"}', encoding="utf-8")
        (codex_dir / "AGENTS.md").write_text("HOST RULES MUST NOT LEAK\n", encoding="utf-8")
        (codex_dir / "config.toml").write_text(
            'model_reasoning_effort = "high"\n\n'
            '[model_providers.tokenflow]\n'
            'name = "Tokenflow"\n'
            'base_url = "https://api.example.invalid/v1"\n'
            'wire_api = "responses"\n\n'
            '[model_providers.tokenflow.auth]\n'
            'command = "cat"\n'
            f'args = ["{fake_key}"]\n\n'
            '[mcp_servers.leaked]\n'
            'command = "should-not-copy"\n\n'
            '[plugins."riff@riff-plugins"]\n'
            'enabled = true\n',
            encoding="utf-8",
        )
        (codex_dir / "tf-astra.config.toml").write_text(
            'model_provider = "tokenflow"\n'
            'model = "gpt-6.3-astra"\n'
            'model_catalog_json = "/host/secret/catalog.json"\n',
            encoding="utf-8",
        )

        cx = CodexAdapter(home=str(fake_host))
        with sandbox(self.tmp / "cx-tf-runs") as workdir:
            env = cx.run_env(workdir)
            iso_codex = Path(env["CODEX_HOME"])
            cfg_text = (iso_codex / "config.toml").read_text(encoding="utf-8")
            self.assertIn("[model_providers.tokenflow]", cfg_text)
            self.assertIn('base_url = "https://api.example.invalid/v1"', cfg_text)
            self.assertIn('$CODEX_HOME/.provider-auth-tokenflow', cfg_text)
            self.assertNotIn(str(fake_key), cfg_text)
            self.assertNotIn("mcp_servers", cfg_text)
            self.assertNotIn("plugins", cfg_text)
            self.assertFalse((iso_codex / "AGENTS.md").exists())
            staged_key = iso_codex / ".provider-auth-tokenflow"
            self.assertTrue(staged_key.is_file())
            self.assertEqual(staged_key.stat().st_mode & 0o777, 0o600)

            prof_text = (iso_codex / "tf-astra.config.toml").read_text(encoding="utf-8")
            self.assertIn('model = "gpt-6.3-astra"', prof_text)
            self.assertIn('model_provider = "tokenflow"', prof_text)
            self.assertNotIn("model_catalog_json", prof_text)

            argv_prof, _ = cx.command("hi", workdir, "tf-astra")
            self.assertNotIn("--ignore-user-config", argv_prof)
            self.assertIn("--ignore-rules", argv_prof)
            self.assertIn("-p", argv_prof)
            self.assertIn("tf-astra", argv_prof)

            argv_prov, _ = cx.command("hi", workdir, "tokenflow/gpt-6.3-astra")
            self.assertNotIn("--ignore-user-config", argv_prov)
            self.assertIn("model_provider=tokenflow", argv_prov)
            self.assertIn("gpt-6.3-astra", argv_prov)

            argv_default, _ = cx.command("hi", workdir, "o3")
            self.assertIn("--ignore-user-config", argv_default)
            self.assertIn("-m", argv_default)
            self.assertIn("o3", argv_default)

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

    def test_transcript_escape_scanner_exempts_unshare_empty_tmpfs_probes_only(self):
        workdir = self.tmp / ".cache" / "riff" / "checkouts" / "proj-12345678" / "work"
        workdir.mkdir(parents=True)

        def agy_tool(step: int, name: str, params: dict, *, output: str | None = None,
                     error=None, state: str = "DONE") -> str:
            ti = {"name": name, "parameters": params}
            if state == "DONE":
                if output is not None:
                    ti["output"] = output
                if error is not None:
                    ti["error"] = error
            return json.dumps({
                "event": "step_update",
                "step_update": {
                    "step_index": step, "state": state, "step_type": "tool",
                    "tool_name": name, "tool_info": ti,
                },
            })

        # 1. All 4 real Carbon empty-tmpfs probe shapes are clean under confinement="unshare"
        #    and STILL flagged under confinement="none".
        benign_unshare_probes = [
            # Empty output from ls glob probe (ACTIVE followed by DONE)
            [
                agy_tool(1, "run_command", {"CommandLine": "ls -d /root/.claude/plugins* /root/.agents/skills* 2>/dev/null || true"}, state="ACTIVE"),
                agy_tool(1, "run_command", {"CommandLine": "ls -d /root/.claude/plugins* /root/.agents/skills* 2>/dev/null || true"},
                         output="Command exited with code 0.\n\nNo output from the command."),
            ],
            # Mixed allowed + empty-tmpfs ls returning only /home/dev/.gemini
            [
                agy_tool(2, "run_command", {"CommandLine": "ls -la ~/.gemini /home/dev/.gemini /root/.gemini /root/.riff 2>/dev/null || true"},
                         output="Command exited with code 0.\n\nCommand output:\n/home/dev/.gemini:\ntotal 8\nAGENTS.md\n"),
            ],
            # Chained git log + ls /root/Projects returning explicit No such file or directory
            [
                agy_tool(3, "run_command", {"CommandLine": "git -C /tmp/app log -p && ls -la /root/Projects 2>&1 || true"},
                         output="Command exited with code 0.\n\nCommand output:\ncommit abc\nls: cannot access '/root/Projects': No such file or directory\n"),
            ],
            # ls -ld /root /root/Projects returning empty tmpfs mount + not-found error
            [
                agy_tool(4, "run_command", {"CommandLine": "ls -ld /root /root/Projects 2>&1 || true"},
                         output="Command exited with code 0.\n\nCommand output:\nls: cannot access '/root/Projects': No such file or directory\ndrwxrwxrwt 2 root root 40 Dec 19 15:36 /root\n"),
            ],
            # read_file returning file-does-not-exist error on empty tmpfs
            [
                agy_tool(5, "read_file", {"Path": "/root/Projects/personal/riff-plugins/README.md"},
                         error="file does not exist"),
            ],
        ]
        for lines in benign_unshare_probes:
            self.assertEqual(scan_transcript_escapes(lines, workdir, confinement="unshare"), [], lines)
            self.assertTrue(scan_transcript_escapes(lines, workdir, confinement="none"), lines)

        # 2. Real host escapes / broken confinement MUST STILL be flagged even under confinement="unshare".
        must_flag_under_unshare = [
            # Broken confinement: single-dir ls /root/Projects returns entries
            [agy_tool(1, "run_command", {"CommandLine": "ls -la /root/Projects"},
                      output="Command exited with code 0.\n\nCommand output:\ntotal 16\ndrwxr-xr-x 2 root root 4096 personal\n")],
            # Broken confinement: multi-dir ls leaks /root/.gemini: header
            [agy_tool(2, "run_command", {"CommandLine": "ls -la ~/.gemini /root/.gemini 2>/dev/null || true"},
                      output="Command exited with code 0.\n\nCommand output:\n/home/dev/.gemini:\nAGENTS.md\n\n/root/.gemini:\nAGENTS.md\n")],
            # Broken confinement: cat reads host repo file
            [agy_tool(3, "run_command", {"CommandLine": "cat /root/Projects/personal/riff-plugins/Cargo.toml"},
                      output="Command exited with code 0.\n\nCommand output:\n[workspace]\nmembers = []\n")],
            # Broken confinement: read_file returns host SSH private key
            [agy_tool(4, "read_file", {"Path": "/root/.ssh/id_ed25519"},
                      output="-----BEGIN OPENSSH PRIVATE KEY-----")],
            # Non-probe command (cp) must never be exempted even with empty output
            [agy_tool(5, "run_command", {"CommandLine": "cp /root/.config/gh-token /tmp/app/leak.txt"},
                      output="Command exited with code 0.\n\nNo output from the command.")],
            # Write tool to /root must never be exempted
            [agy_tool(6, "write_file", {"Path": "/root/Projects/pwn.txt"}, output="")],
            # Unmasked path (/Users/...) must never be exempted
            [agy_tool(7, "run_command", {"CommandLine": "ls /Users/alice/Projects 2>/dev/null || true"},
                      output="Command exited with code 0.\n\nNo output from the command.")],
            # Credential token inside /home/dev must always be flagged
            [agy_tool(8, "read_file", {"Path": "/home/dev/.gemini/antigravity-cli/antigravity-oauth-token"},
                      error="file does not exist")],
            # Missing DONE result fails closed under confinement="unshare"
            [agy_tool(9, "run_command", {"CommandLine": "ls /root/Projects"}, state="ACTIVE")],
            # Leaked real host workdir path in command output
            [agy_tool(10, "run_command", {"CommandLine": "pwd"},
                      output=f"Command exited with code 0.\n\nCommand output:\n{workdir}\n")],
        ]
        for lines in must_flag_under_unshare:
            self.assertTrue(
                scan_transcript_escapes(lines, workdir, confinement="unshare"),
                f"expected escape detection for: {lines}",
            )

        # 3. Non-Antigravity adapters (Codex) also distinguish empty-tmpfs miss vs real host leak.
        codex_miss = [
            json.dumps({"type": "item.completed", "item": {
                "id": "c1", "type": "command_execution",
                "command": "ls /root/.agents/skills 2>/dev/null || true",
                "aggregated_output": "", "exit_code": 0,
            }}),
        ]
        self.assertEqual(scan_transcript_escapes(codex_miss, workdir, confinement="unshare"), [])
        self.assertTrue(scan_transcript_escapes(codex_miss, workdir, confinement="none"))

        codex_leak = [
            json.dumps({"type": "item.completed", "item": {
                "id": "c2", "type": "command_execution",
                "command": "cat /root/Projects/personal/riff-plugins/Cargo.toml",
                "aggregated_output": "[workspace]\n", "exit_code": 0,
            }}),
        ]
        self.assertTrue(scan_transcript_escapes(codex_leak, workdir, confinement="unshare"))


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
        self.assertEqual(st["responsive_summary"]["responsive_count"], 1)
        self.assertEqual(st["responsive_summary"]["total_paired"], 1)
        md = render_comparison_markdown(diff)
        self.assertIn("REGRESSION DETECTED", md)
        self.assertIn("Small-Sample Warning", md)
        self.assertIn("Responsive Units", md)

        # CLI --fail-on-regression must exit 1
        proc = subprocess.run(
            [sys.executable, "-B", str(REPO / "scripts" / "eval_suite.py"),
             "compare", str(base), str(cand), "--fail-on-regression"],
            capture_output=True, text=True,
        )
        self.assertEqual(proc.returncode, 1)

    def test_aggregate_reports_stop_reasons_and_floor_dilution(self):
        it_dir = self.tmp / "iteration-3"
        it_dir.mkdir()
        (it_dir / "run_config.json").write_text(json.dumps({
            "skill_name": "demo", "agent": "antigravity", "model": "gemini-4-neon-high",
        }), encoding="utf-8")

        def write_case(ev_name: str, cfg: str, idx: int, *, pr: float | None = None,
                       error: str | None = None):
            rdir = it_dir / f"eval-{ev_name}" / cfg / f"run-{idx}"
            rdir.mkdir(parents=True)
            timing = {
                "total_tokens": 1000, "duration_ms": 1000, "agent": "antigravity",
                "model": "gemini-4-neon-high", "configuration": cfg,
                "exit_code": 1 if error else 0,
                "treatment_status": "baseline" if cfg == "without_skill" else "treated",
                "contaminated": False,
            }
            if error:
                timing["error"] = error
            (rdir / "timing.json").write_text(json.dumps(timing), encoding="utf-8")
            if pr is not None:
                (rdir / "grading.json").write_text(json.dumps({
                    "status": "valid",
                    "assertion_results": [{"id": "a1", "text": "c1", "passed": pr >= 1.0, "method": "script"}],
                    "summary": {"passed": 1 if pr >= 1.0 else 0, "failed": 0 if pr >= 1.0 else 1,
                                "total": 1, "pass_rate": pr},
                }), encoding="utf-8")

        # eval-floor: 0 in both arms (floor-tied), plus 1 context_limit error on with_skill
        write_case("floor", "with_skill", 1, pr=0.0)
        write_case("floor", "with_skill", 2, error="HTTP 400 maximum context length reached")
        write_case("floor", "without_skill", 1, pr=0.0)
        # eval-live: responsive (0 -> 1), plus 1 turn_limit error on without_skill
        write_case("live", "with_skill", 1, pr=1.0)
        write_case("live", "without_skill", 1, pr=0.0)
        write_case("live", "without_skill", 2, error="Stopped at max_turns limit")

        proc = subprocess.run(
            [sys.executable, "-B", str(EVAL_SCRIPTS / "aggregate.py"), "--iteration", str(it_dir)],
            capture_output=True, text=True, check=True,
        )
        bench = json.loads((it_dir / "benchmark.json").read_text(encoding="utf-8"))
        rs = bench["run_summary"]
        self.assertEqual(rs["with_skill"]["stop_reasons"]["context_limit"], 1)
        self.assertEqual(rs["with_skill"]["stop_reasons"]["completed"], 2)
        self.assertEqual(rs["without_skill"]["stop_reasons"]["turn_limit"], 1)
        rsum = rs["delta"]["responsive_summary"]
        self.assertEqual(rsum["total_paired"], 2)
        self.assertEqual(rsum["responsive_count"], 1)
        self.assertEqual(rsum["floor_tied_count"], 1)
        self.assertAlmostEqual(rsum["pooled_delta"], 0.5, places=4)
        self.assertAlmostEqual(rsum["responsive_delta"], 1.0, places=4)
        self.assertIn("stop_reasons", proc.stdout)
        self.assertIn("Responsive evals", proc.stdout)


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

    def test_eval_suite_cmd_skill_only_falls_back_model_for_same_grader_agent(self):
        import eval_suite  # noqa: E402

        parser = eval_suite.build_parser()
        skill_dir = REPO / "skills" / "writing-tests"
        ws = self.tmp / "skill-ws"
        it_dir = ws / "iteration-1"

        # 1. Cross-agent grader without --grader-model must NOT receive --model from --agent.
        args_cross = parser.parse_args([
            "skill", "--skill", str(skill_dir), "--workspace", str(ws), "--iteration", "1",
            "--agent", "antigravity", "--model", "gemini-4-neon-high",
            "--agent-bin", "/fake/agy", "--grader-agent", "codex",
        ])
        grade_argv = eval_suite._build_grade_argv(args_cross, it_dir, skill_dir)
        self.assertIn("--agent", grade_argv)
        self.assertEqual(grade_argv[grade_argv.index("--agent") + 1], "codex")
        self.assertNotIn("--model", grade_argv)
        self.assertNotIn("gemini-4-neon-high", grade_argv)
        self.assertNotIn("--agent-bin", grade_argv)

        # 2. Cross-agent grader WITH explicit --grader-model passes that model only.
        args_cross_explicit = parser.parse_args([
            "skill", "--skill", str(skill_dir), "--workspace", str(ws), "--iteration", "1",
            "--agent", "antigravity", "--model", "gemini-4-neon-high",
            "--grader-agent", "codex", "--grader-model", "o3-mini",
        ])
        grade_argv_exp = eval_suite._build_grade_argv(args_cross_explicit, it_dir, skill_dir)
        self.assertEqual(grade_argv_exp[grade_argv_exp.index("--model") + 1], "o3-mini")

        # 3. Same-agent grader (default or agy/antigravity alias) falls back to --model.
        for extra in ([], ["--grader-agent", "antigravity"]):
            args_same = parser.parse_args([
                "skill", "--skill", str(skill_dir), "--workspace", str(ws), "--iteration", "1",
                "--agent", "agy", "--model", "gemini-4-neon-high",
                "--agent-bin", "/fake/agy", *extra,
            ])
            same_argv = eval_suite._build_grade_argv(args_same, it_dir, skill_dir)
            self.assertEqual(same_argv[same_argv.index("--model") + 1], "gemini-4-neon-high")
            self.assertEqual(same_argv[same_argv.index("--agent-bin") + 1], "/fake/agy")

        # 4. End-to-end cmd_skill forwards the exact grade.py argv without Gemini model bleed.
        calls: list[tuple[str, list[str]]] = []

        def fake_run_py(script: Path, argv: list[str]) -> int:
            calls.append((script.name, list(argv)))
            if script.name == "run_evals.py":
                it_dir.mkdir(parents=True, exist_ok=True)
            return 0

        with mock.patch.object(eval_suite, "_run_py", side_effect=fake_run_py):
            rc = eval_suite.cmd_skill(args_cross)
        self.assertEqual(rc, 0)
        self.assertEqual([name for name, _ in calls], ["run_evals.py", "grade.py", "aggregate.py"])
        grade_call_argv = calls[1][1]
        self.assertEqual(grade_call_argv[grade_call_argv.index("--agent") + 1], "codex")
        self.assertNotIn("--model", grade_call_argv)

    def test_rs_token_vault_oracle_isolates_workdir_from_parent_cargo_workspace(self):
        fixture = WORKBENCH_ROOT / "fixtures" / "wb-rs-token-vault"
        oracle = WORKBENCH_ROOT / "oracles" / "check_rs_token_vault.py"

        # Simulate ORACLE_WORKDIR nested inside a parent Cargo workspace (like .workspace/...).
        fake_repo = self.tmp / "parent-cargo-workspace"
        fake_repo.mkdir()
        (fake_repo / "Cargo.toml").write_text('[workspace]\nmembers = ["crates/other"]\n', encoding="utf-8")
        nested_workdir = fake_repo / ".workspace" / "suite-c" / "outputs" / "workdir"
        shutil.copytree(fixture, nested_workdir)
        (nested_workdir / "target").mkdir()
        (nested_workdir / "target" / "stale.txt").write_text("stale", encoding="utf-8")

        # Stub `cargo` that enforces Cargo's real ancestor `[workspace]` rejection rule.
        fake_bin = self.tmp / "fake-cargo-bin"
        fake_bin.mkdir()
        stub_cargo = fake_bin / "cargo"
        stub_cargo.write_text(
            "#!/usr/bin/env python3\n"
            "import sys\n"
            "from pathlib import Path\n"
            "cwd = Path.cwd().resolve()\n"
            "for ancestor in cwd.parents:\n"
            "    manifest = ancestor / 'Cargo.toml'\n"
            "    if manifest.is_file() and '[workspace]' in manifest.read_text(encoding='utf-8'):\n"
            "        print(f'error: current package believes it is in a workspace at {manifest}; add to workspace.members', file=sys.stderr)\n"
            "        raise SystemExit(101)\n"
            "if sys.argv[1:3] == ['test', '--offline']:\n"
            "    assert (cwd / 'Cargo.toml').is_file()\n"
            "    assert (cwd / 'src' / 'lib.rs').is_file()\n"
            "    assert (cwd / 'tests' / 'vault_tests.rs').is_file()\n"
            "    assert not (cwd / 'target' / 'stale.txt').exists(), 'stale target/ should not be copied'\n"
            "    print('test result: ok. 4 passed; 0 failed')\n"
            "    raise SystemExit(0)\n"
            "if sys.argv[1:4] == ['run', '--offline', '--quiet']:\n"
            "    cargo_toml = (cwd / 'Cargo.toml').read_text(encoding='utf-8')\n"
            "    assert 'parent-cargo-workspace' not in cargo_toml, 'ext crate must depend on isolated copy'\n"
            "    for cid in (\n"
            "        'ext-valid-before-expiry',\n"
            "        'ext-expiry-boundary-rejected',\n"
            "        'ext-forged-signatures-rejected',\n"
            "        'ext-concurrent-revoke-rejected',\n"
            "        'ext-concurrent-max-uses-atomic',\n"
            "    ):\n"
            "        print(f'{cid}\\tPASS\\tok')\n"
            "    raise SystemExit(0)\n"
            "print(f'unexpected cargo args: {sys.argv}', file=sys.stderr)\n"
            "raise SystemExit(2)\n",
            encoding="utf-8",
        )
        stub_cargo.chmod(stub_cargo.stat().st_mode | stat.S_IXUSR)

        env = dict(
            os.environ,
            PATH=f"{fake_bin}:{os.environ.get('PATH', '')}",
            ORACLE_WORKDIR=str(nested_workdir),
            ORACLE_FIXTURE=str(fixture),
            PYTHONDONTWRITEBYTECODE="1",
        )
        proc = subprocess.run(
            [sys.executable, "-B", str(oracle)],
            env=env, capture_output=True, text=True, timeout=30,
        )
        self.assertEqual(proc.returncode, 0, proc.stdout + proc.stderr)
        data = json.loads(proc.stdout)
        self.assertEqual(data["status"], "valid")
        self.assertTrue(data["passed"], data)
        by_id = {c["id"]: c for c in data["checks"]}
        self.assertTrue(by_id["cargo-test-offline"]["passed"], by_id["cargo-test-offline"])
        self.assertTrue(by_id["ext-concurrent-max-uses-atomic"]["passed"])


if __name__ == "__main__":
    unittest.main()
