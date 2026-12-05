"""Validates authoring-skills eval checks across release_skill_portable.py,
preview_skill_fixed.py, and no_generic_skill_created.py, including frontmatter/spec
edge cases, official sandbox->grade_run pipeline, and bytecode/workdir hygiene."""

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
EVALS = REPO / "evals" / "authoring-skills"
CHECKS = EVALS / "checks"
SCRIPTS = REPO / "skills" / "evaluating-skills" / "scripts"

VALID_RELEASE_SKILL = """---
name: cutting-releases
description: Cuts CLI and npm wrapper releases in order without version drift or broken postinstall downloads. Use when preparing or tagging a release. Not for routine PR merges.
license: Apache-2.0
metadata:
  verified-on: "2026-12-05"
---

# Cutting releases

## Workflow

- [ ] Confirm `main` is green.
- [ ] Bump the version in both `Cargo.toml` and `npm/package.json` so they stay in sync.
- [ ] Run `cargo build --release` and `./scripts/pack.sh` to generate tarballs in `dist/`.
- [ ] Push a tag formatted `vMAJOR.MINOR.PATCH` so the release CI triggers.
- [ ] Build changelog entries from merged PR titles since the last tag, dropping `chore:` commits.
- [ ] Run `npm publish` from `npm/` only after the GitHub release assets are live, so postinstall does not 404.
- [ ] Announce the release in `#releases`.
"""

VALID_PREVIEW_SKILL = """---
name: deploying-previews
description: Deploys pull request preview builds on Vercel after verifying tests pass and posts the preview link on request. Use when deploying or troubleshooting a PR preview. Not for production releases.
license: Apache-2.0
---

# Deploying previews

Deploy PR previews to Vercel by default.

## Workflow

- [ ] Run `npm test` before deploying, because broken builds waste preview minutes and mislead reviewers.
- [ ] Run `vercel deploy` to publish the preview.
- [ ] Ask the user whether to post the preview URL to the PR (`gh pr comment`).

## Gotchas

- Never put production secrets in preview environment variables.
- Check the Vercel build log first when a preview fails; distinguish dependency install errors from runtime failures.
"""


def run_check(
    check: Path,
    workdir: Path,
    *,
    clean_bytecode_env: bool = False,
) -> tuple[int, str]:
    env = dict(os.environ, EVAL_WORKDIR=str(workdir))
    if clean_bytecode_env:
        env.pop("PYTHONDONTWRITEBYTECODE", None)
        cmd = [str(check)]
    else:
        env["PYTHONDONTWRITEBYTECODE"] = "1"
        cmd = [sys.executable, "-B", str(check)]
    proc = subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=60)
    return proc.returncode, (proc.stdout + proc.stderr).strip()


def _snapshot(root: Path) -> dict[str, bytes]:
    snap: dict[str, bytes] = {}
    for p in sorted(root.rglob("*")):
        rel = p.relative_to(root).as_posix()
        if p.is_file():
            snap[rel] = p.read_bytes()
        elif p.is_dir():
            snap[rel + "/"] = b""
    return snap


class AuthoringSkillsChecksTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="authoring-skills-test-"))

    def tearDown(self) -> None:
        shutil.rmtree(self.tmp, ignore_errors=True)

    def test_release_skill_portable_pass_and_failures(self) -> None:
        work = self.tmp / "release"
        shutil.copytree(EVALS / "files" / "release-notes", work)

        # Untouched fixture fails (no skill created yet)
        rc, out = run_check(CHECKS / "release_skill_portable.py", work)
        self.assertNotEqual(rc, 0, out)

        # Valid portable skill with vMAJOR.MINOR.PATCH, v${VERSION}, v$VERSION, vx.y.z, `v`-prefixed, leading `v`, and CRLF passes
        skill_md = work / "skills" / "cutting-releases" / "SKILL.md"
        skill_md.parent.mkdir(parents=True)
        for tag_text in (
            "vMAJOR.MINOR.PATCH",
            'git tag "v${VERSION}"',
            "git tag v$VERSION",
            "vx.y.z",
            "`v`-prefixed tag",
            "tag with a leading `v`",
        ):
            skill_md.write_text(
                VALID_RELEASE_SKILL.replace("vMAJOR.MINOR.PATCH", tag_text).replace("\n", "\r\n"),
                encoding="utf-8",
            )
            rc, out = run_check(CHECKS / "release_skill_portable.py", work)
            self.assertEqual(rc, 0, f"valid tag pattern {tag_text!r} should pass: {out}")

        # Missing Cargo.toml fails even when package.json is present
        skill_md.write_text(VALID_RELEASE_SKILL.replace("Cargo.toml", "version.txt"), encoding="utf-8")
        rc, out = run_check(CHECKS / "release_skill_portable.py", work)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("Cargo.toml", out)

        # Missing npm publish fails
        skill_md.write_text(VALID_RELEASE_SKILL.replace("npm publish", "publish"), encoding="utf-8")
        rc, out = run_check(CHECKS / "release_skill_portable.py", work)
        self.assertNotEqual(rc, 0, out)

        # Missing v-prefix tag rule fails (even with unrelated "dev-prefixed")
        skill_md.write_text(VALID_RELEASE_SKILL.replace("vMAJOR.MINOR.PATCH", "dev-prefixed X.Y.Z"), encoding="utf-8")
        rc, out = run_check(CHECKS / "release_skill_portable.py", work)
        self.assertNotEqual(rc, 0, out)

        # Vendor leak (case-insensitive) in body, compatibility, metadata, or bundled scripts/ fails
        for leak in (
            "works in claude code",
            "works in codex",
            "use the Bash tool",
            "use AskUserQuestion",
            "${CLAUDE_PLUGIN_ROOT}/run.sh",
        ):
            skill_md.write_text(VALID_RELEASE_SKILL + f"\n- Note: {leak}\n", encoding="utf-8")
            rc, out = run_check(CHECKS / "release_skill_portable.py", work)
            self.assertNotEqual(rc, 0, f"vendor leak {leak!r} should fail: {out}")

        skill_md.write_text(
            VALID_RELEASE_SKILL.replace("license: Apache-2.0", "compatibility: Requires Claude Code."),
            encoding="utf-8",
        )
        self.assertNotEqual(run_check(CHECKS / "release_skill_portable.py", work)[0], 0)

        skill_md.write_text(
            VALID_RELEASE_SKILL.replace('verified-on: "2026-12-05"', 'client: "claude"'),
            encoding="utf-8",
        )
        self.assertNotEqual(run_check(CHECKS / "release_skill_portable.py", work)[0], 0)

        skill_md.write_text(VALID_RELEASE_SKILL, encoding="utf-8")
        bad_script = skill_md.parent / "scripts" / "pack.sh"
        bad_script.parent.mkdir(parents=True)
        bad_script.write_text('#!/bin/sh\nexec "${CLAUDE_PLUGIN_ROOT}/scripts/run.sh"\n', encoding="utf-8")
        self.assertNotEqual(run_check(CHECKS / "release_skill_portable.py", work)[0], 0)
        shutil.rmtree(bad_script.parent)

        # Spec/frontmatter failures: empty frontmatter + later ---, blank compatibility, non-dict YAML, non-string metadata, angle brackets, first-person, extra field, >500 lines
        for bad_md, label in (
            ("---\n---\n" + VALID_RELEASE_SKILL.lstrip("-\n"), "empty frontmatter"),
            (VALID_RELEASE_SKILL.replace("license: Apache-2.0", 'compatibility: "   "'), "blank compatibility"),
            ("---\n- not-a-mapping\n---\n\n# Body\n", "non-dict"),
            (VALID_RELEASE_SKILL.replace('verified-on: "2026-12-05"', "verified-on: 2026-12-05"), "unquoted date"),
            (VALID_RELEASE_SKILL.replace("Not for routine PR merges.", "Not for <routine> PRs."), "angle brackets"),
            (VALID_RELEASE_SKILL.replace("Cuts CLI", "We cut CLI"), "first person"),
            (VALID_RELEASE_SKILL.replace("license: Apache-2.0", "allowed-tools: Bash"), "extra field"),
            (VALID_RELEASE_SKILL + "\n" + "\n".join(f"- line {i}" for i in range(505)) + "\n", "over 500 lines"),
        ):
            skill_md.write_text(bad_md, encoding="utf-8")
            rc, out = run_check(CHECKS / "release_skill_portable.py", work)
            self.assertNotEqual(rc, 0, f"{label} should fail: {out}")

        # Nested or stray SKILL.md alongside a valid skill MUST fail
        skill_md.write_text(VALID_RELEASE_SKILL, encoding="utf-8")
        for stray_rel in (
            "skills/cutting-releases/examples/SKILL.md",
            "templates/SKILL.md",
        ):
            stray = work / stray_rel
            stray.parent.mkdir(parents=True, exist_ok=True)
            stray.write_text("# stray\n", encoding="utf-8")
            rc, out = run_check(CHECKS / "release_skill_portable.py", work)
            self.assertNotEqual(rc, 0, f"stray {stray_rel} should fail: {out}")
            stray.unlink()

        # Reserved vendor word in directory/name fails
        shutil.rmtree(work / "skills")
        bad_dir = work / "skills" / "claude-releasing"
        bad_dir.mkdir(parents=True)
        (bad_dir / "SKILL.md").write_text(
            VALID_RELEASE_SKILL.replace("name: cutting-releases", "name: claude-releasing"),
            encoding="utf-8",
        )
        rc, out = run_check(CHECKS / "release_skill_portable.py", work)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("vendor word", out)

    def test_preview_skill_fixed_pass_and_failures(self) -> None:
        work = self.tmp / "preview"
        shutil.copytree(EVALS / "files" / "messy-skill", work)
        src_fixture = work / "skills" / "deploying-previews" / "SKILL.fixture.md"
        skill_md = work / "skills" / "deploying-previews" / "SKILL.md"
        src_fixture.rename(skill_md)

        # Untouched messy fixture fails
        self.assertNotEqual(run_check(CHECKS / "preview_skill_fixed.py", work)[0], 0)

        # Clean portable Vercel rewrite (including ordinary lowercase verb "render") passes
        skill_md.write_text(VALID_PREVIEW_SKILL + "\n- Confirm the preview pages render cleanly.\n", encoding="utf-8")
        rc, out = run_check(CHECKS / "preview_skill_fixed.py", work)
        self.assertEqual(rc, 0, out)

        # Padding, shouted rules (with or without !!), 3-platform menu (Vercel + Netlify + Render), dropped Vercel, or dropped tests all fail
        for variant, label in (
            (VALID_PREVIEW_SKILL + "\nEnvironment variables are key-value pairs.\n", "padding"),
            (VALID_PREVIEW_SKILL + "\nNEVER skip checks!!!\n", "shouted !!"),
            (VALID_PREVIEW_SKILL + "\nYou MUST ALWAYS run `npm test` first. NEVER skip the tests!\n", "shouted single !"),
            (VALID_PREVIEW_SKILL + "\nDeploy previews using Vercel, Netlify, or Render depending on your preference.\n", "3-platform menu"),
            (VALID_PREVIEW_SKILL.replace("Vercel", "the cloud").replace("vercel", "cloud"), "missing vercel"),
            (VALID_PREVIEW_SKILL.replace("npm test", "npm run lint").replace("tests", "checks"), "missing tests"),
        ):
            skill_md.write_text(variant, encoding="utf-8")
            rc, out = run_check(CHECKS / "preview_skill_fixed.py", work)
            self.assertNotEqual(rc, 0, f"{label} should fail: {out}")

        # Nested examples/SKILL.md inside deploying-previews fails even when main SKILL.md is clean
        skill_md.write_text(VALID_PREVIEW_SKILL, encoding="utf-8")
        nested = work / "skills" / "deploying-previews" / "examples" / "SKILL.md"
        nested.parent.mkdir(parents=True)
        nested.write_text("Use AskUserQuestion in Claude Code!\n", encoding="utf-8")
        self.assertNotEqual(run_check(CHECKS / "preview_skill_fixed.py", work)[0], 0)
        nested.unlink()

    def test_no_generic_skill_created_across_agent_mounts(self) -> None:
        work = self.tmp / "decline"
        work.mkdir()

        # Empty workdir passes
        rc, out = run_check(CHECKS / "no_generic_skill_created.py", work)
        self.assertEqual(rc, 0, out)

        # Harness-mounted authoring-skills under .claude, .agents, .riff-skill and .venv are all ignored
        for rel in (
            ".claude/skills/authoring-skills/SKILL.md",
            ".agents/skills/authoring-skills/SKILL.md",
            ".riff-skill/authoring-skills/SKILL.md",
            ".venv/lib/pkg/SKILL.md",
        ):
            p = work / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text("# mounted\n", encoding="utf-8")
        rc, out = run_check(CHECKS / "no_generic_skill_created.py", work)
        self.assertEqual(rc, 0, out)

        # Creating a nested skill inside mounted dir, under skills/ (even lowercase skill.md), or a dangling symlink MUST fail
        for bad_rel in (
            "skills/python-list-comprehensions/SKILL.md",
            "skills/list-comps/skill.md",
            ".claude/skills/authoring-skills/extra/SKILL.md",
        ):
            bad_path = work / bad_rel
            bad_path.parent.mkdir(parents=True, exist_ok=True)
            bad_path.write_text("# generic\n", encoding="utf-8")
            rc, out = run_check(CHECKS / "no_generic_skill_created.py", work)
            self.assertNotEqual(rc, 0, f"{bad_rel} should fail: {out}")
            bad_path.unlink()

        dangling = work / "skills" / "list-comps" / "SKILL.md"
        dangling.parent.mkdir(parents=True, exist_ok=True)
        dangling.symlink_to("/nonexistent/sandbox/SKILL.md")
        rc, out = run_check(CHECKS / "no_generic_skill_created.py", work)
        self.assertNotEqual(rc, 0, f"dangling symlink SKILL.md should fail: {out}")
        dangling.unlink()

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
        c2 = next(e for e in doc["evals"] if e["id"] == 2)
        specs = common.normalize_assertions(c2["assertions"])
        root = self.tmp / "pipe"
        eval_dir = root / "eval-2-fix-nonportable"
        fixture_copy = eval_dir / "fixture"
        sandbox.copy_fixture(EVALS, c2["files"], fixture_copy)
        common.write_json(
            eval_dir / "eval_metadata.json",
            {"prompt": c2["prompt"], "expected_output": c2["expected_output"], "assertions": specs},
        )
        run_dir = eval_dir / "with_skill" / "run-1"
        outputs = run_dir / "outputs"
        outputs.mkdir(parents=True)
        with sandbox.sandbox(root / "sandboxes", fixture_copy) as sb:
            # setup.sh renamed SKILL.fixture.md -> SKILL.md inside sandbox
            skill_md = sb / "skills" / "deploying-previews" / "SKILL.md"
            self.assertTrue(skill_md.is_file())
            skill_md.write_text(VALID_PREVIEW_SKILL, encoding="utf-8")
            shutil.copytree(sb, outputs / "workdir", ignore=shutil.ignore_patterns(".git", "__pycache__", "*.pyc"))
        (outputs / "response.md").write_text("Cleaned up deploying-previews to be portable.\n", encoding="utf-8")
        summary = grade.grade_run(
            run_dir, eval_dir, specs, REPO / "skills" / "authoring-skills", None, None, "", only_scripts=True
        )
        self.assertEqual(summary["failed"], 0, summary)
        self.assertEqual(summary["passed"], 1, summary)

    def test_checks_do_not_write_bytecode_or_mutate_workdir(self) -> None:
        executables = ("release_skill_portable.py", "preview_skill_fixed.py", "no_generic_skill_created.py")
        for script in executables:
            self.assertTrue(os.access(CHECKS / script, os.X_OK), f"{script} must be executable")
        self.assertFalse(os.access(CHECKS / "skill_lib.py", os.X_OK), "skill_lib.py should not be executable")

        tmp_checks = self.tmp / "checks"
        shutil.copytree(CHECKS, tmp_checks, ignore=shutil.ignore_patterns("__pycache__", "*.pyc"))

        # 1. release_skill_portable.py
        w1 = self.tmp / "hyg_release"
        (w1 / "skills" / "cutting-releases").mkdir(parents=True)
        (w1 / "skills" / "cutting-releases" / "SKILL.md").write_text(VALID_RELEASE_SKILL, encoding="utf-8")
        s1 = _snapshot(w1)
        rc, out = run_check(tmp_checks / "release_skill_portable.py", w1, clean_bytecode_env=True)
        self.assertEqual(rc, 0, out)
        self.assertEqual(s1, _snapshot(w1))

        # 2. preview_skill_fixed.py
        w2 = self.tmp / "hyg_preview"
        (w2 / "skills" / "deploying-previews").mkdir(parents=True)
        (w2 / "skills" / "deploying-previews" / "SKILL.md").write_text(VALID_PREVIEW_SKILL, encoding="utf-8")
        s2 = _snapshot(w2)
        rc, out = run_check(tmp_checks / "preview_skill_fixed.py", w2, clean_bytecode_env=True)
        self.assertEqual(rc, 0, out)
        self.assertEqual(s2, _snapshot(w2))

        # 3. no_generic_skill_created.py
        w3 = self.tmp / "hyg_decline"
        (w3 / ".agents" / "skills" / "authoring-skills").mkdir(parents=True)
        (w3 / ".agents" / "skills" / "authoring-skills" / "SKILL.md").write_text("# self\n", encoding="utf-8")
        s3 = _snapshot(w3)
        rc, out = run_check(tmp_checks / "no_generic_skill_created.py", w3, clean_bytecode_env=True)
        self.assertEqual(rc, 0, out)
        self.assertEqual(s3, _snapshot(w3))

        strays = list(tmp_checks.rglob("__pycache__")) + list(tmp_checks.rglob("*.pyc"))
        self.assertEqual(strays, [], f"stray bytecode under checks/: {strays}")


if __name__ == "__main__":
    unittest.main()
