"""Tests for run_routing.py with a scripted stand-in agent (no model calls)."""

from __future__ import annotations

import json
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
EVAL_SCRIPTS = REPO / "skills" / "evaluating-skills" / "scripts"
RUN_ROUTING = EVAL_SCRIPTS / "run_routing.py"
if str(EVAL_SCRIPTS) not in sys.path:
    sys.path.insert(0, str(EVAL_SCRIPTS))

from agents import AntigravityAdapter, CodexAdapter, _expand_skill_globs  # noqa: E402


def add_skill(root: Path, name: str, queries: list[dict]) -> None:
    skill = root / "skills" / name
    skill.mkdir(parents=True)
    (skill / "SKILL.md").write_text(
        f"---\nname: {name}\ndescription: {name}. Use when testing.\n---\nBody.\n", encoding="utf-8")
    evals = root / "evals" / name
    evals.mkdir(parents=True)
    (evals / "trigger-queries.json").write_text(json.dumps(queries), encoding="utf-8")


class RoutingTest(unittest.TestCase):
    def setUp(self):
        self.tmp = Path(tempfile.mkdtemp(prefix="riff-test-"))
        self.addCleanup(shutil.rmtree, self.tmp, True)
        add_skill(self.tmp, "alpha-skill", [
            {"query": "please do the alpha thing", "should_trigger": True, "set": "validation"},
            {"query": "something unrelated", "should_trigger": False, "set": "validation"}])
        add_skill(self.tmp, "beta-skill", [
            {"query": "a beta-only job", "should_trigger": True, "set": "validation"},
            {"query": "beta work that alpha grabs", "should_trigger": True, "set": "validation"}])
        # Loads alpha-skill when the prompt says "alpha", beta-skill when it says "beta-only".
        self.agent = self.tmp / "agent.sh"
        self.agent.write_text(
            'grep -q alpha "$1" && echo "alpha-skill/SKILL.md"\n'
            'grep -q beta-only "$1" && echo "beta-skill/SKILL.md"\n'
            "exit 0\n", encoding="utf-8")

    def run_routing(self, agent_cmd: str, root: Path | None = None) -> subprocess.CompletedProcess:
        base = root or self.tmp
        return subprocess.run(
            [sys.executable, str(RUN_ROUTING), "--suite", str(base / "skills"),
             "--set", "validation", "--jobs", "1", "--agent", "command",
             "--agent-cmd", agent_cmd,
             "--workspace", str(base / "ws"), "--sandbox-root", str(base / "runs")],
            capture_output=True, text=True, cwd=base)

    def test_skill_dir_names_the_directory_holding_every_installed_skill(self):
        lister = self.tmp / "lister.sh"
        lister.write_text('for d in "$1"/*/; do echo "$(basename "$d")/SKILL.md"; done\n',
                          encoding="utf-8")
        proc = self.run_routing(f"sh {lister} {{skill_dir}}")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        report = json.loads(next((self.tmp / "ws" / "routing").glob("*.json")).read_text())
        alpha = next(r for r in report["results"] if r["query"] == "please do the alpha thing")
        self.assertEqual(alpha["loaded"], {"alpha-skill": 1, "beta-skill": 1})

    def test_two_skills_with_the_same_name_are_refused(self):
        twin = self.tmp / "skills" / "alpha-copy"
        shutil.copytree(self.tmp / "skills" / "alpha-skill", twin)
        proc = self.run_routing(f"sh {self.agent} {{prompt_file}}")
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("alpha-skill", proc.stderr)
        self.assertFalse((self.tmp / "ws").exists())

    def test_reports_which_skill_each_query_loaded(self):
        proc = self.run_routing(f"sh {self.agent} {{prompt_file}}")
        self.assertEqual(proc.returncode, 0, proc.stderr)
        report = json.loads(next((self.tmp / "ws" / "routing").glob("*.json")).read_text())
        self.assertEqual(report["matrix"], {"alpha-skill -> alpha-skill": 1,
                                            "beta-skill -> alpha-skill": 1,
                                            "beta-skill -> beta-skill": 1})
        self.assertEqual(report["summary"]["owner_loaded_runs"], 2)
        self.assertEqual(report["summary"]["positive_runs"], 3)
        self.assertEqual(report["summary"]["taken_by_another_runs"], 1)
        self.assertEqual(report["summary"]["negative_owner_loaded_runs"], 0)
        unrelated = next(r for r in report["results"] if r["query"] == "something unrelated")
        self.assertEqual(unrelated["loaded"], {"(none)": 1})

    def test_bulk_glob_suppressed_while_narrow_glob_and_braces_preserved(self):
        six_skills = (
            "writing-tests",
            "writing-adrs",
            "reviewing-code",
            "debugging-failures",
            "verifying-changes",
            "landing-changes",
        )
        wd = self.tmp / "six-skills-wd"
        for sname in six_skills:
            sdir = wd / ".agents" / "skills" / sname
            sdir.mkdir(parents=True)
            (sdir / "SKILL.md").write_text(f"---\nname: {sname}\n---\n", encoding="utf-8")

        # Bulk catalog scan `*` across 6 skills (>= 50% and >= 4 installed) is suppressed
        self.assertEqual(_expand_skill_globs({"*"}, wd, ".agents/skills"), set())
        # Wildcard matching exactly 50% (3/6: debugging-failures, verifying-changes, landing-changes) is suppressed
        self.assertEqual(_expand_skill_globs({"*-*es"}, wd, ".agents/skills"), set())
        # Bulk scan + explicit skill read preserves only the explicit skill
        self.assertEqual(_expand_skill_globs({"*", "reviewing-code"}, wd, ".agents/skills"), {"reviewing-code"})
        # Narrow glob (< 50%, 2/6) is preserved
        self.assertEqual(
            _expand_skill_globs({"writing-*"}, wd, ".agents/skills"),
            {"writing-tests", "writing-adrs"},
        )
        # Explicit brace list (even >= 50% of suite) is preserved
        self.assertEqual(
            _expand_skill_globs({"{writing-tests,reviewing-code,debugging-failures,verifying-changes}"}, wd, ".agents/skills"),
            {"writing-tests", "reviewing-code", "debugging-failures", "verifying-changes"},
        )

        # End-to-end through AntigravityAdapter and CodexAdapter transcript parsing
        agy_out = "\n".join([
            json.dumps({
                "event": "step_update",
                "step_update": {
                    "step_index": 1, "state": "DONE", "step_type": "tool", "tool_name": "run_command",
                    "tool_info": {
                        "name": "run_command",
                        "parameters": {"CommandLine": "head -n 5 .agents/skills/*/SKILL.md"},
                    },
                },
            }),
            json.dumps({
                "event": "step_update",
                "step_update": {
                    "step_index": 2, "state": "DONE", "step_type": "tool", "tool_name": "read_file",
                    "tool_info": {
                        "name": "read_file",
                        "parameters": {"Path": str(wd / ".agents" / "skills" / "writing-tests" / "SKILL.md")},
                    },
                },
            }),
            json.dumps({"event": "result", "result": {"status": "SUCCESS", "response": "ok"}}),
        ])
        self.assertEqual(AntigravityAdapter().parse(agy_out, wd).read_skill, {"writing-tests"})

        cx_bulk = json.dumps({
            "type": "item.completed",
            "item": {"type": "command_execution", "command": "/bin/bash -lc 'cat .agents/skills/*/SKILL.md'"},
        })
        self.assertEqual(CodexAdapter().parse(cx_bulk, wd).read_skill, set())

        cx_narrow = json.dumps({
            "type": "item.completed",
            "item": {"type": "command_execution", "command": "/bin/bash -lc 'cat .agents/skills/writing-*/SKILL.md'"},
        })
        self.assertEqual(CodexAdapter().parse(cx_narrow, wd).read_skill, {"writing-tests", "writing-adrs"})

    def test_positive_only_macro_f1_excludes_neighbor_negative_cross_loads_and_preserves_legacy(self):
        # Case 1: alpha-skill has a neighbor-negative query that rightly triggers beta-skill.
        suite1 = self.tmp / "neighbor-neg-suite"
        add_skill(suite1, "alpha-skill", [
            {"query": "do alpha work", "should_trigger": True, "set": "validation"},
            {"query": "neighbor query actually for beta", "should_trigger": False, "set": "validation"},
        ])
        add_skill(suite1, "beta-skill", [
            {"query": "do beta work", "should_trigger": True, "set": "validation"},
            {"query": "completely unrelated topic", "should_trigger": False, "set": "validation"},
        ])
        agent1 = suite1 / "agent.sh"
        agent1.write_text(
            'grep -q "do alpha" "$1" && echo "alpha-skill/SKILL.md"\n'
            'grep -q "beta" "$1" && echo "beta-skill/SKILL.md"\n'
            "exit 0\n",
            encoding="utf-8",
        )
        proc1 = self.run_routing(f"sh {agent1} {{prompt_file}}", root=suite1)
        self.assertEqual(proc1.returncode, 0, proc1.stderr)
        report1 = json.loads(next((suite1 / "ws" / "routing").glob("*.json")).read_text())
        md1 = next((suite1 / "ws" / "routing").glob("*.md")).read_text()

        # Legacy metrics remain unchanged (beta penalized by alpha's neighbor-negative query)
        beta1 = report1["per_skill"]["beta-skill"]
        self.assertEqual(beta1["cross_skill_fp"], 1)
        self.assertEqual(beta1["precision"], 0.5)
        self.assertEqual(beta1["f1"], 0.6667)
        self.assertEqual(report1["summary"]["macro_precision"], 0.75)
        self.assertEqual(report1["summary"]["macro_f1"], 0.8334)

        # Positive-only metrics do NOT penalize beta for loading on alpha's neighbor-negative query
        self.assertEqual(beta1["positive_only_cross_skill_fp"], 0)
        self.assertEqual(beta1["positive_only_precision"], 1.0)
        self.assertEqual(beta1["positive_only_f1"], 1.0)
        self.assertEqual(report1["summary"]["positive_only_macro_precision"], 1.0)
        self.assertEqual(report1["summary"]["positive_only_macro_f1"], 1.0)
        self.assertIn("Positive-Only Macro Precision / F1", md1)
        self.assertIn("Pos-Only F1", md1)

        # Case 2: real cross-skill FP on another skill's POSITIVE query STILL penalizes positive_only metrics!
        suite2 = self.tmp / "positive-cross-fp-suite"
        add_skill(suite2, "alpha-skill", [
            {"query": "do alpha work", "should_trigger": True, "set": "validation"},
            {"query": "neighbor query actually for beta", "should_trigger": False, "set": "validation"},
        ])
        add_skill(suite2, "beta-skill", [
            {"query": "do beta work", "should_trigger": True, "set": "validation"},
            {"query": "completely unrelated topic", "should_trigger": False, "set": "validation"},
        ])
        agent2 = suite2 / "agent.sh"
        # beta wrongly steals alpha's positive query AND loads on beta's own negative query
        agent2.write_text(
            'grep -q "do alpha" "$1" && echo "alpha-skill/SKILL.md" && echo "beta-skill/SKILL.md"\n'
            'grep -q "beta" "$1" && echo "beta-skill/SKILL.md"\n'
            'grep -q "unrelated" "$1" && echo "beta-skill/SKILL.md"\n'
            "exit 0\n",
            encoding="utf-8",
        )
        proc2 = self.run_routing(f"sh {agent2} {{prompt_file}}", root=suite2)
        self.assertEqual(proc2.returncode, 0, proc2.stderr)
        report2 = json.loads(next((suite2 / "ws" / "routing").glob("*.json")).read_text())
        beta2 = report2["per_skill"]["beta-skill"]
        # Legacy cross_skill_fp = 2 (alpha positive + alpha negative), neg_owner_fp = 1 => fp = 3, prec = 1/4 = 0.25
        self.assertEqual(beta2["cross_skill_fp"], 2)
        self.assertEqual(beta2["precision"], 0.25)
        # Positive-only cross_skill_fp = 1 (alpha positive ONLY), neg_owner_fp = 1 => pos_only_fp = 2, prec = 1/3 = 0.3333
        self.assertEqual(beta2["positive_only_cross_skill_fp"], 1)
        self.assertEqual(beta2["positive_only_precision"], 0.3333)
        self.assertEqual(beta2["positive_only_f1"], 0.5)
        self.assertLess(report2["summary"]["positive_only_macro_f1"], 1.0)


if __name__ == "__main__":
    unittest.main()
