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
            self.assertEqual(stats["commands"], 6)
            self.assertEqual(stats["roles"], 4)
            self.assertTrue((out / "sh.kettu" / "commands" / "dispatch.md").is_file())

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
            "feature-delivery.yaml": ["blind-spec", "deliver", "review"],
            "bugfix-closed-loop.yaml": ["repro", "fix", "review"],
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

        # Spec-first 3-stage delivery & bugfix loops: upfront contract/test lock -> builder -> fresh read-only review_of
        for fname, front_id, front_role, work_id in (
            ("feature-delivery.yaml", "blind-spec", "architect", "deliver"),
            ("bugfix-closed-loop.yaml", "repro", "verifier", "fix"),
        ):
            steps = {s["id"]: s for s in parsed[fname]["steps"]}
            self.assertEqual(steps[front_id]["options"]["role"], front_role, fname)
            self.assertEqual(steps[work_id]["options"]["role"], "builder", fname)
            review = steps["review"]
            self.assertEqual(review["options"]["role"], "reviewer", fname)
            self.assertEqual(review["options"]["permission"], "read-only", fname)
            self.assertEqual(review["options"]["review_of"], [front_id, work_id], fname)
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
        release_steps = {s["id"]: s for s in parsed["release-audit.yaml"]["steps"]}
        self.assertIn("operating-deployments", release_steps["full-audit"]["options"]["tools"]["skills"])
        self.assertIn("operating-deployments", release_steps["verdict"]["options"]["tools"]["skills"])

        # Skill & agent eval aligns with eval_suite.py and riff insights
        eval_text = (WORKFLOWS_DIR / "skill-and-agent-eval.yaml").read_text(encoding="utf-8")
        for needle in ("eval_suite.py", "riff insights", "linux-unshare", "pass^k"):
            self.assertIn(needle, eval_text)

    def test_phase3_blind_spec_observability_visual_and_canary_workflows(self) -> None:
        # 1. feature-delivery.yaml separates upfront Spec-First Blind Contract & Test Author from Builder
        feature = yaml.safe_load((WORKFLOWS_DIR / "feature-delivery.yaml").read_text(encoding="utf-8"))
        feature_steps = {s["id"]: s for s in feature["steps"]}
        blind_spec = feature_steps["blind-spec"]
        deliver = feature_steps["deliver"]
        self.assertEqual(feature["steps"][0]["id"], "blind-spec")
        self.assertEqual(feature["steps"][1]["id"], "deliver")
        for needle in (
            ".riff/task-contract.toml",
            "riff contract task-lock",
            "public interfaces",
            "acceptance tests",
            "self-authored oracle circularity",
        ):
            self.assertIn(needle, blind_spec["prompt"])
        blind_branches = {b["label"]: b for b in blind_spec["branches"]}
        self.assertEqual(blind_branches["Contract & tests locked"].get("to"), "deliver")
        self.assertEqual(blind_branches["Fast-path localized feature"].get("to"), "deliver")
        self.assertIn("blind-spec", deliver["prompt"])
        self.assertIn("WITHOUT weakening", deliver["prompt"])

        # 1b. Phase 4 opt-in disposable 15-min UI/Visual Prototype Sign-Off branch with full zh-CN parity
        for needle in (
            "UI/Visual Prototype Sign-Off",
            "15-minute HTML/artifact prototype",
            "layout/flow sign-off",
            "BEFORE wiring production APIs/state",
            "fast-path and unblocked",
        ):
            self.assertIn(needle, blind_spec["prompt"])
        self.assertEqual(blind_branches["UI prototype signed off & contract locked"].get("to"), "deliver")
        self.assertEqual(blind_branches["Awaiting UI prototype sign-off"].get("end"), "dropped")
        zh_blind_branches = feature["locales"]["zh-CN"]["branches"]["blind-spec"]
        self.assertEqual(
            zh_blind_branches["UI prototype signed off & contract locked"],
            "可视化原型已签收且契约锁定",
        )
        self.assertEqual(
            zh_blind_branches["Awaiting UI prototype sign-off"],
            "待人工签收可视化原型",
        )
        self.assertIn("15 分钟一次性原型签收", feature["locales"]["zh-CN"]["description"])
        self.assertIn("UI prototype signed off & contract locked", deliver["prompt"])

        # 1c. Phase 4 /riff:dispatch slash command exists with structured redacted cross-repo handoff guidance
        dispatch_path = REPO / "plugins" / "kettu" / "sh.kettu" / "commands" / "dispatch.md"
        self.assertTrue(dispatch_path.is_file())
        dispatch_fm, dispatch_body = _split_frontmatter(dispatch_path.read_text(encoding="utf-8"))
        self.assertTrue(isinstance(dispatch_fm.get("description"), str) and dispatch_fm["description"].strip())
        dispatch_arg_names = [a["name"] for a in dispatch_fm.get("arguments") or []]
        self.assertIn("target_repo", dispatch_arg_names)
        self.assertIn("goal", dispatch_arg_names)
        self.assertEqual(dispatch_fm.get("mcp"), ["riff"])
        for needle in (
            "sourceRepo",
            "sourceSha",
            "targetRepo",
            "contractOrEvidence",
            "acceptanceCriteria",
            "nonGoals",
            "start_session",
            "handoff_to_bot",
            "Scrub",
        ):
            self.assertIn(needle, dispatch_body)

        # 2. bugfix-closed-loop.yaml locks failing repro into .riff/task-contract.toml before fix + adds riff observe & visual checks
        bugfix = yaml.safe_load((WORKFLOWS_DIR / "bugfix-closed-loop.yaml").read_text(encoding="utf-8"))
        bugfix_steps = {s["id"]: s for s in bugfix["steps"]}
        repro = bugfix_steps["repro"]
        self.assertEqual(bugfix["steps"][0]["id"], "repro")
        self.assertEqual(bugfix["steps"][1]["id"], "fix")
        for needle in (
            ".riff/task-contract.toml",
            "riff contract task-lock",
            "riff observe",
            "HTTP 200",
            "check_no_overlap",
            "forbid_stuck_text",
            "max_request_ms",
        ):
            self.assertIn(needle, repro["prompt"])
        repro_branches = {b["label"]: b for b in repro["branches"]}
        self.assertEqual(repro_branches["Repro locked"].get("to"), "fix")
        self.assertEqual(repro_branches["Cannot reproduce"].get("end"), "dropped")

        # 3. release-audit.yaml and sdk-upgrade-cutover.yaml include downstream consumer canary + visual/waterfall checks
        for fname in ("release-audit.yaml", "sdk-upgrade-cutover.yaml"):
            text = (WORKFLOWS_DIR / fname).read_text(encoding="utf-8")
            for needle in (
                "riff verify canary",
                "downstream_canaries",
                "check_no_overlap",
                "forbid_stuck_text",
                "max_request_ms",
            ):
                self.assertIn(needle, text, f"{fname} missing {needle!r}")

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

        for needle in (
            "No issues found.",
            "Round 2+",
            "3-round",
            "verify_status",
            "contract_check",
            ".riff/evidence/review.json",
            "only when explicitly authorized",
        ):
            self.assertIn(needle, bodies["reviewer"])
        audit_diff_text = (REPO / "plugins" / "kettu" / "sh.kettu" / "commands" / "audit-diff.md").read_text(
            encoding="utf-8"
        )
        self.assertIn(".riff/evidence/review.json", audit_diff_text)
        self.assertIn("only when explicitly authorized", audit_diff_text)
        for wf_path in sorted(WORKFLOWS_DIR.glob("*.yaml")):
            data = yaml.safe_load(wf_path.read_text(encoding="utf-8"))
            for step in data["steps"]:
                if (step.get("options") or {}).get("permission") == "read-only":
                    prompt = step.get("prompt") or ""
                    self.assertNotIn(
                        "verify_review",
                        prompt,
                        f"{wf_path.name}:{step['id']} (read-only) must not instruct mutating verify_review",
                    )
                    self.assertNotIn(
                        "riff verify review",
                        prompt,
                        f"{wf_path.name}:{step['id']} (read-only) must not instruct mutating riff verify review",
                    )
            if wf_path.name in {
                "feature-delivery.yaml",
                "bugfix-closed-loop.yaml",
                "refactor-and-migration.yaml",
                "sdk-upgrade-cutover.yaml",
            }:
                review_step = next(s for s in data["steps"] if s["id"] == "review")
                self.assertIn(".riff/evidence/review.json", review_step["prompt"], wf_path.name)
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
        self.assertIn("operating-deployments", frontmatters["builder"]["skills"])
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

    def test_javascript_git_guard_heredoc_mirror_wildcard_checkout_and_dynamic_refspecs(self) -> None:
        node = shutil.which("node")
        self.assertIsNotNone(node, "node is required to test main.js Git guard edge cases")
        script_path = REPO / "plugins" / "kettu" / "sh.kettu" / "main.js"
        js_harness = r"""
const assert = require('node:assert/strict');
const fs = require('node:fs');
const vm = require('node:vm');

const scriptPath = process.argv[1];
const code = fs.readFileSync(scriptPath, 'utf8');
const exportsObj = {};
const kettu = {
  on() {},
  call() { return Promise.resolve(true); },
};
const ctx = vm.createContext({
  kettu,
  exports: exportsObj,
  Promise, Set, Map, Object, Array, String, Number, Boolean, JSON, RegExp, Math,
});
vm.runInContext(code, ctx, { filename: scriptPath });
const inspect = exportsObj.inspectGitCommand;
assert.equal(typeof inspect, 'function');

// 1. Heredoc handling: apostrophe bypasses, unquoted command substitutions, <<- tab stripping,
//    <<< here-strings, and zero false blocks on prose/doc/commit-msg heredocs.
const heredocBlocked = [
  ["git commit -m \"$(cat <<'EOF'\nFix user's bug\nEOF\n)\" && git push --force", 'feat/work'],
  ["git commit -m \"$(cat <<'EOF'\nNote (important) user's fix\nEOF\n)\" && git push --force", 'feat/work'],
  ["cat <<'EOF'\nfoo \\\nEOF\ngit push --force", 'feat/work'],
  ["cat <<-'EOF'\n\tuser's indented note\n\tEOF\ngit push --force", 'feat/work'],
  ["cat <<EOF\nDon't mind me $(git push --force)\nEOF", 'feat/work'],
  ["cat <<EOF\nResult: `git push origin main`\nEOF", 'feat/work'],
  ["cat <<EOF\nSneaky: \\\\$(git push --force)\nEOF", 'feat/work'],
  ["cat <<EOF\n$\\\n(git push --force)\nEOF", 'feat/work'],
  ["cat <<'EOF' && git push --force\nhello world\nEOF", 'feat/work'],
  ["cat <<< \"$(git push --force)\"", 'feat/work'],
  ["cat <<< \"hello\"\ngit push --force", 'feat/work'],
  ["cat <<'A' <<'B'\nuser's A\nA\nuser's B\nB\ngit push --force", 'feat/work'],
  ["(cd repo && cat <<'EOF')\nuser's note\nEOF\ngit push --force", 'feat/work'],
];
for (const [cmd, branch] of heredocBlocked) {
  const res = inspect(cmd, branch);
  assert.ok(typeof res === 'string' && res.length > 0, `expected heredoc block: ${cmd}`);
}

const heredocAllowed = [
  ["cat <<'EOF' > docs/safety.md\nNever run:\ngit push --force\ngit push origin main\nEOF", 'feat/work'],
  ["cat <<'EOF' > docs/examples.md\nLiteral $(git push --force) and `git push origin main`\nEOF", 'feat/work'],
  ["git commit -F - <<EOF\ndocs: explain why git push --force is blocked\n\ngit push --force\nEOF", 'feat/work'],
  ["git commit -m \"$(cat <<'EOF'\nFix user's bug\n\nNever run git push --force\nEOF\n)\"", 'feat/work'],
  ["cat <<-'EOF' > note.md\n\tgit push --force\n\tEOF", 'feat/work'],
  ["cat <<EOF\nEscaped: \\$(git push --force) and \\`git push origin main\\`\nEOF", 'feat/work'],
  ["(cat <<'EOF') > docs/safety.md\ngit push --force\nEOF", 'feat/work'],
];
for (const [cmd, branch] of heredocAllowed) {
  const res = inspect(cmd, branch);
  assert.equal(res, null, `expected heredoc allow: ${cmd} (got ${res})`);
}

// 2. git -c remote.<name>.mirror=true push & wildcard / matching refspecs.
const mirrorWildcardBlocked = [
  ['git -c remote.origin.mirror=true push origin', 'feat/work'],
  ['git -c remote.upstream.mirror=yes push upstream', 'feat/work'],
  ['git -c remote.my.org.mirror=1 push my.org', 'feat/work'],
  ['git -c remote.origin.mirror=on push', 'feat/work'],
  ['git -c remote.origin.mirror push origin', 'feat/work'],
  ['git -cremote.origin.mirror=true push origin', 'feat/work'],
  ['git -c push.default=matching push origin', 'feat/work'],
  ['git push origin :', 'feat/work'],
  ['git push origin refs/heads/*:refs/heads/*', 'feat/work'],
  ["git push origin 'refs/heads/*:refs/heads/*'", 'feat/work'],
  ['git push origin refs/heads/*', 'feat/work'],
  ['git push origin refs/*:refs/*', 'feat/work'],
  ["git push origin 'refs/heads/m*:refs/heads/m*'", 'feat/work'],
  ["git push origin 'refs/heads/feat/*:refs/heads/*'", 'feat/work'],
  ["git push origin '*'", 'feat/work'],
  ["git push origin 'm*'", 'feat/work'],
  ["git push origin ':refs/heads/*'", 'feat/work'],
  ["git -c remote.origin.push='refs/heads/*:refs/heads/*' push origin", 'feat/work'],
  ['git -c remote.origin.push=: push origin', 'feat/work'],
];
for (const [cmd, branch] of mirrorWildcardBlocked) {
  const res = inspect(cmd, branch);
  assert.ok(typeof res === 'string' && res.length > 0, `expected mirror/wildcard block: ${cmd}`);
}

const mirrorWildcardAllowed = [
  ['git -c remote.origin.mirror=false push origin feat/x', 'feat/work'],
  ['git -c remote.origin.mirror=0 push origin feat/x', 'feat/work'],
  ['git -c remote.origin.mirror=true -c remote.origin.mirror=false push origin feat/x', 'feat/work'],
  ['git -c push.default=matching push origin feat/x', 'feat/work'],
  ["git push origin 'refs/heads/feat/*:refs/heads/feat/*'", 'feat/work'],
  ["git push origin 'refs/tags/*:refs/tags/*'", 'feat/work'],
  ["git push origin 'feat/*'", 'feat/work'],
];
for (const [cmd, branch] of mirrorWildcardAllowed) {
  const res = inspect(cmd, branch);
  assert.equal(res, null, `expected mirror/wildcard allow: ${cmd} (got ${res})`);
}

// 3. git checkout HEAD -- <pathspec> preserves tracked current branch.
const checkoutBlocked = [
  ['git checkout HEAD -- README.md && git push', 'main'],
  ['git checkout feat/other -- README.md && git push', 'main'],
  ['git checkout -- README.md && git push', 'main'],
  ['git checkout HEAD && git push', 'main'],
  ['git checkout -p feat/other && git push', 'main'],
  ['git checkout --ours -- README.md && git push', 'master'],
];
for (const [cmd, branch] of checkoutBlocked) {
  const res = inspect(cmd, branch);
  assert.ok(typeof res === 'string' && res.length > 0, `expected checkout-preserve block on ${branch}: ${cmd}`);
}

const checkoutAllowed = [
  ['git checkout HEAD -- README.md && git push', 'feat/work'],
  ['git checkout main -- README.md && git push', 'feat/work'],
  ['git checkout feat/new -- && git push -u origin HEAD', 'main'],
  ['git checkout -b feat/new && git push -u origin HEAD', 'main'],
];
for (const [cmd, branch] of checkoutAllowed) {
  const res = inspect(cmd, branch);
  assert.equal(res, null, `expected checkout allow on ${branch}: ${cmd} (got ${res})`);
}

// 4. Dynamic unresolvable push target refspecs.
const dynamicBlocked = [
  ['git push origin HEAD:"$branch"', 'feat/work'],
  ['git push origin HEAD:$branch', 'feat/work'],
  ['git push origin HEAD:${branch}', 'feat/work'],
  ['git push origin HEAD:${branch:-main}', 'feat/work'],
  ['git push origin "$branch"', 'feat/work'],
  ['git push origin $branch', 'feat/work'],
  ['git push origin refs/heads/"$branch"', 'feat/work'],
  ['git push origin HEAD:refs/heads/"$branch"', 'feat/work'],
  ['git push origin :"$branch"', 'feat/work'],
  ['git push -d origin "$branch"', 'feat/work'],
  ['git push origin "$branch":', 'feat/work'],
  ['git push origin HEAD:"$(echo main)"', 'feat/work'],
  ['git push origin HEAD:`echo main`', 'feat/work'],
  ['git push origin "$(git branch --show-current)"', 'feat/work'],
  ['git checkout "$branch" && git push', 'feat/work'],
  ['git switch "$branch" && git push', 'feat/work'],
  ['git -c remote.origin.push="HEAD:$branch" push origin', 'feat/work'],
];
for (const [cmd, branch] of dynamicBlocked) {
  const res = inspect(cmd, branch);
  assert.ok(typeof res === 'string' && res.length > 0, `expected dynamic target block: ${cmd}`);
}

const dynamicAllowed = [
  ['git push origin HEAD:feat/explicit', 'feat/work'],
  ['git push "$remote" feat/explicit', 'feat/work'],
  ['git push "$remote"', 'feat/work'],
  ['git push origin "$SHA":feat/explicit', 'feat/work'],
];
for (const [cmd, branch] of dynamicAllowed) {
  const res = inspect(cmd, branch);
  assert.equal(res, null, `expected literal target allow: ${cmd} (got ${res})`);
}
"""
        proc = subprocess.run(
            ["node", "-e", js_harness, str(script_path)],
            cwd=REPO,
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc.returncode, 0, msg=f"STDOUT:\n{proc.stdout}\nSTDERR:\n{proc.stderr}")


if __name__ == "__main__":
    unittest.main()
