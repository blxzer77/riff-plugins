"""Tests for the Kettu plugin source, builder, Marketplace package limits, workflow DAGs, roles, and JS sandbox."""

from __future__ import annotations

import importlib.util
import json
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

import yaml  # type: ignore[import-untyped]

REPO = Path(__file__).resolve().parent.parent
BUILDER_PATH = REPO / "scripts" / "build-kettu-plugin.py"
WORKFLOWS_DIR = REPO / "plugins" / "kettu" / "sh.kettu" / "workflows"
ROLES_DIR = REPO / "plugins" / "kettu" / "sh.kettu" / "roles"

_spec = importlib.util.spec_from_file_location("build_kettu_plugin", BUILDER_PATH)
assert _spec is not None and _spec.loader is not None
builder = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(builder)


def _split_frontmatter(text: str) -> tuple[dict, str]:
    assert text.startswith("---\n"), "missing YAML frontmatter"
    end = text.find("\n---\n", 4)
    assert end > 0, "unterminated YAML frontmatter"
    fm = yaml.safe_load(text[4:end])
    return (fm or {}), text[end + 5 :]


class KettuPluginPackageTests(unittest.TestCase):
    def test_source_passes_validation_and_matches_cargo_version(self) -> None:
        errors = builder.validate_kettu_source(REPO)
        self.assertEqual(errors, [])

    def test_builds_self_contained_package_within_marketplace_limits(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "riff"
            stats = builder.build_package(out, REPO)

            self.assertLessEqual(stats["files"], builder.MAX_MARKETPLACE_FILES)
            self.assertLessEqual(stats["bytes"], builder.MAX_MARKETPLACE_BYTES)
            self.assertEqual(stats["skills"], len(list((REPO / "skills").glob("*/SKILL.md"))))
            self.assertEqual(stats["workflows"], 7)
            self.assertEqual(stats["commands"], 5)
            self.assertEqual(stats["roles"], 4)

            plugin_json = json.loads((out / "plugin.json").read_text(encoding="utf-8"))
            mcp_json = json.loads((out / "mcp.json").read_text(encoding="utf-8"))
            # Agent Plugins rule: $schema versions of plugin.json and mcp.json must match.
            self.assertEqual(
                plugin_json["$schema"].split("/schemas/")[1].split("/")[0],
                mcp_json["$schema"].split("/schemas/")[1].split("/")[0],
            )
            self.assertEqual(mcp_json["mcpServers"]["riff"]["type"], "stdio")
            self.assertEqual(mcp_json["mcpServers"]["riff"]["command"], "riff")
            self.assertTrue((out / "sh.kettu" / "main.js").is_file())
            self.assertFalse((out / "node_modules").exists())
            self.assertFalse((out / "test").exists())

            for p in out.rglob("*"):
                self.assertFalse(p.is_symlink(), f"unexpected symlink: {p}")

    def test_adaptive_workflow_topologies_and_circuit_breakers(self) -> None:
        expected_steps = {
            "feature-delivery.yaml": ["deliver", "review"],
            "bugfix-closed-loop.yaml": ["fix", "review"],
            "refactor-and-migration.yaml": ["pin", "execute", "verify", "review"],
            "sdk-upgrade-cutover.yaml": ["map-delta", "cutover", "verify-cutover", "review"],
            "bootstrap-verify.yaml": ["survey", "build-harness", "audit-harness"],
            "release-audit.yaml": ["full-audit", "fix-drift", "verdict"],
            "skill-and-agent-eval.yaml": ["baseline", "author", "benchmark", "review"],
        }
        actual_files = sorted(p.name for p in WORKFLOWS_DIR.glob("*.yaml"))
        self.assertEqual(actual_files, sorted(expected_steps))

        parsed: dict[str, dict] = {}
        for fname, step_ids in expected_steps.items():
            data = yaml.safe_load((WORKFLOWS_DIR / fname).read_text(encoding="utf-8"))
            parsed[fname] = data
            self.assertEqual([s["id"] for s in data["steps"]], step_ids, fname)

        # Fast 2-stage frontier loops: single autonomous build/fix+verify stage -> fresh read-only review_of
        for fname, work_id in (("feature-delivery.yaml", "deliver"), ("bugfix-closed-loop.yaml", "fix")):
            steps = {s["id"]: s for s in parsed[fname]["steps"]}
            self.assertEqual(steps[work_id]["options"]["role"], "builder", fname)
            review = steps["review"]
            self.assertEqual(review["options"]["role"], "reviewer", fname)
            self.assertEqual(review["options"]["permission"], "read-only", fname)
            self.assertEqual(review["options"]["review_of"], [work_id], fname)
            branches = {b["label"]: b for b in review["branches"]}
            self.assertEqual(branches["Approved"].get("end"), "done", fname)
            self.assertEqual(branches["Changes needed"].get("to"), work_id, fname)
            self.assertLessEqual(branches["Changes needed"].get("limit", 99), 2, fname)
            self.assertEqual(branches["Redesign escalation"].get("end"), "dropped", fname)

        # Bootstrap harness keeps strict .riff/** + .gitignore path guard
        bootstrap_steps = {s["id"]: s for s in parsed["bootstrap-verify.yaml"]["steps"]}
        self.assertEqual(bootstrap_steps["build-harness"]["options"]["allowed_paths"], [".riff/**", ".gitignore"])

        # Release audit aligns with rollback verification, --target-url smoke, and single authorization gate
        release_text = (WORKFLOWS_DIR / "release-audit.yaml").read_text(encoding="utf-8")
        for needle in ("rollback", "--target-url", "authorization gate", "landing-changes", "operating-deployments"):
            self.assertIn(needle, release_text)

        # Skill & agent eval aligns with eval_suite.py and riff insights
        eval_text = (WORKFLOWS_DIR / "skill-and-agent-eval.yaml").read_text(encoding="utf-8")
        for needle in ("eval_suite.py", "riff insights", "linux-unshare", "pass^k"):
            self.assertIn(needle, eval_text)

    def test_workflows_have_complete_zh_cn_locales_and_no_defensive_workarounds(self) -> None:
        obsolete_workarounds = (
            "omit `[[criteria]]`",
            "omit [[criteria]]",
            'always include `".riff/**"`',
            'always including `".riff/**"`',
            "VERY LAST file edit",
            ".agents/skills/verify-",
            "root `decisions.tsv`",
        )
        for wf_path in sorted(WORKFLOWS_DIR.glob("*.yaml")):
            raw = wf_path.read_text(encoding="utf-8")
            for stale in obsolete_workarounds:
                self.assertNotIn(stale, raw, f"{wf_path.name} still contains obsolete workaround {stale!r}")

            data = yaml.safe_load(raw)
            zh = (data.get("locales") or {}).get("zh-CN") or {}
            step_ids = [s["id"] for s in data["steps"]]
            self.assertEqual(set((zh.get("steps") or {}).keys()), set(step_ids), f"{wf_path.name}: zh-CN.steps mismatch")
            self.assertEqual(
                set((zh.get("prefixes") or {}).keys()), set(step_ids), f"{wf_path.name}: zh-CN.prefixes mismatch"
            )

            zh_branches = zh.get("branches") or {}
            expected_branch_steps = {s["id"]: {b["label"] for b in s["branches"]} for s in data["steps"] if "branches" in s}
            self.assertEqual(
                set(zh_branches.keys()),
                set(expected_branch_steps.keys()),
                f"{wf_path.name}: zh-CN.branches step keys mismatch",
            )
            for sid, labels in expected_branch_steps.items():
                self.assertEqual(
                    set(zh_branches[sid].keys()),
                    labels,
                    f"{wf_path.name}:{sid}: zh-CN.branches labels mismatch",
                )

    def test_roles_embed_frontier_autonomy_and_pragmatic_audit_invariants(self) -> None:
        known_skills = {p.parent.name for p in (REPO / "skills").glob("*/SKILL.md")}
        bodies: dict[str, str] = {}
        frontmatters: dict[str, dict] = {}
        for role_path in sorted(ROLES_DIR.glob("*.md")):
            fm, body = _split_frontmatter(role_path.read_text(encoding="utf-8"))
            frontmatters[role_path.stem] = fm
            bodies[role_path.stem] = body
            self.assertNotIn("agent", fm, role_path.name)
            self.assertNotIn("model", fm, role_path.name)
            self.assertEqual(fm.get("effort"), "high", role_path.name)
            for sk in fm.get("skills") or []:
                self.assertIn(sk, known_skills, f"{role_path.name} references unknown skill {sk!r}")

        for needle in ("No issues found.", "Round 2+", "3-round", "verify_status", "contract_check", "verify_review"):
            self.assertIn(needle, bodies["reviewer"])
        for needle in (
            "Tier 0",
            "Tier 1",
            "Tier 2",
            "Escalation Packet",
            "post-authorization lecturing",
            "--tier fast",
            "--tier full",
            "operating-deployments",
        ):
            self.assertIn(needle, bodies["builder"])
        self.assertIn("landing-changes", frontmatters["builder"]["skills"])
        for needle in (".riff/verify.toml", "riff verify bundle", "Live-App Handoff Preflight"):
            self.assertIn(needle, bodies["verifier"])
        self.assertIn(".riff/task-contract.toml", bodies["architect"])
        self.assertNotIn("Compare at least two", bodies["architect"])

    @unittest.skipUnless(shutil.which("node"), "node is required to run plugin.test.mjs")
    def test_javascript_sandbox_unit_tests_pass_directly(self) -> None:
        proc = subprocess.run(
            ["node", "--test", str(REPO / "plugins" / "kettu" / "test" / "plugin.test.mjs")],
            cwd=REPO,
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc.returncode, 0, msg=f"STDOUT:\n{proc.stdout}\nSTDERR:\n{proc.stderr}")


if __name__ == "__main__":
    unittest.main()
