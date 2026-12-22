"""Tests for scripts/validate.py description length thresholds, strict mode, and README sync checks."""

from __future__ import annotations

import importlib.util
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
VALIDATE = REPO / "scripts" / "validate.py"


def _load_validate_module():
    spec = importlib.util.spec_from_file_location("riff_validate_mod", VALIDATE)
    assert spec is not None and spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(mod)
    return mod


def _make_description(length: int) -> str:
    prefix = "Checks behavior safely. Use when validating inputs. Not for setup. "
    assert length >= len(prefix)
    return prefix + ("a" * (length - len(prefix)))


def _write_skill(root: Path, name: str, description: str) -> Path:
    skill_dir = root / name
    skill_dir.mkdir(parents=True, exist_ok=True)
    (skill_dir / "SKILL.md").write_text(
        f"---\nname: {name}\ndescription: {description}\n---\n\n# Demo\n",
        encoding="utf-8",
    )
    return skill_dir


class ValidateDescriptionBudgetTests(unittest.TestCase):
    def _run_validate(self, skill_dir: Path, strict: bool = False) -> subprocess.CompletedProcess[str]:
        cmd = [sys.executable, str(VALIDATE)]
        if strict:
            cmd.append("--strict")
        cmd.append(str(skill_dir))
        return subprocess.run(cmd, capture_output=True, text=True, check=False)

    def test_description_at_200_chars_has_no_length_warning_or_error(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            skill_dir = _write_skill(Path(tmp), "demo-skill", _make_description(200))
            res = self._run_validate(skill_dir)
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)
            self.assertNotIn("keep descriptions <= 200 chars", res.stdout)
            self.assertNotIn("maximum is 300", res.stdout)

    def test_description_at_201_chars_warns_and_fails_strict_only(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            skill_dir = _write_skill(Path(tmp), "demo-skill", _make_description(201))
            normal = self._run_validate(skill_dir, strict=False)
            self.assertEqual(normal.returncode, 0, normal.stdout + normal.stderr)
            self.assertIn("description is 201 chars; keep descriptions <= 200 chars", normal.stdout)

            strict = self._run_validate(skill_dir, strict=True)
            self.assertEqual(strict.returncode, 1, strict.stdout + strict.stderr)
            self.assertIn("description is 201 chars; keep descriptions <= 200 chars", strict.stdout)

    def test_description_at_300_chars_warns_without_hard_error(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            skill_dir = _write_skill(Path(tmp), "demo-skill", _make_description(300))
            normal = self._run_validate(skill_dir, strict=False)
            self.assertEqual(normal.returncode, 0, normal.stdout + normal.stderr)
            self.assertIn("description is 300 chars; keep descriptions <= 200 chars", normal.stdout)
            self.assertNotIn("error:", normal.stdout)

    def test_description_at_301_chars_is_hard_error(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            skill_dir = _write_skill(Path(tmp), "demo-skill", _make_description(301))
            normal = self._run_validate(skill_dir, strict=False)
            self.assertEqual(normal.returncode, 1, normal.stdout + normal.stderr)
            self.assertIn("error:", normal.stdout)
            self.assertIn("description is 301 chars; this repository's maximum is 300", normal.stdout)


class ValidateReadmeSyncTests(unittest.TestCase):
    def setUp(self) -> None:
        self.val = _load_validate_module()
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.repo = Path(self.tmp.name)
        for name in ("alpha-skill", "beta-skill"):
            (self.repo / "skills" / name).mkdir(parents=True)
            (self.repo / "skills" / name / "SKILL.md").write_text("---\nname: x\n---\n", encoding="utf-8")
        (self.repo / "docs").mkdir()
        (self.repo / "docs" / "guide.md").write_text("# Guide\n", encoding="utf-8")

    def _write_readme(self, body: str) -> None:
        (self.repo / "README.md").write_text(body, encoding="utf-8")

    def _base_readme(self) -> str:
        return (
            "# Demo\n\n"
            "Ships 2 Agent Skills. See [docs/guide.md](docs/guide.md) and [Skills](#skills).\n\n"
            "## Skills\n\n"
            "| Skill | Use it to |\n"
            "|---|---|\n"
            "| [alpha-skill](skills/alpha-skill) | Do alpha |\n"
            "| [beta-skill](skills/beta-skill) | Do beta |\n\n"
            "### Close calls\n\n"
            "| If the request is | Use | Not |\n"
            "|---|---|---|\n"
            "| Alpha work | alpha-skill | beta-skill, which does beta |\n\n"
            "```markdown\n"
            "Example mentioning 99 Agent Skills and [missing](does/not/exist.md)\n"
            "```\n"
        )

    def test_valid_readme_passes_and_ignores_fenced_code(self) -> None:
        self._write_readme(self._base_readme())
        rep = self.val.Report()
        self.val.check_readme({"alpha-skill", "beta-skill"}, rep, repo=self.repo)
        self.assertEqual(rep.errors, [])

    def test_skill_count_mismatch_fails(self) -> None:
        self._write_readme(self._base_readme().replace("2 Agent Skills", "3 Agent Skills"))
        rep = self.val.Report()
        self.val.check_readme({"alpha-skill", "beta-skill"}, rep, repo=self.repo)
        self.assertTrue(any("claims 3 Agent Skills, but skills/ has 2" in e for e in rep.errors), rep.errors)

    def test_missing_and_stale_skill_in_skills_table_fail(self) -> None:
        body = self._base_readme().replace(
            "| [beta-skill](skills/beta-skill) | Do beta |",
            "| [gamma-skill](skills/gamma-skill) | Stale |",
        )
        (self.repo / "skills" / "gamma-skill").mkdir()
        self._write_readme(body)
        rep = self.val.Report()
        self.val.check_readme({"alpha-skill", "beta-skill"}, rep, repo=self.repo)
        self.assertTrue(any("skill missing from Skills table: beta-skill" in e for e in rep.errors), rep.errors)
        self.assertTrue(any("Skills table lists unknown skill: gamma-skill" in e for e in rep.errors), rep.errors)

    def test_close_calls_unknown_use_and_not_skills_fail(self) -> None:
        body = self._base_readme().replace(
            "| Alpha work | alpha-skill | beta-skill, which does beta |",
            "| Alpha work | missing-use | missing-not, which was retired |",
        )
        self._write_readme(body)
        rep = self.val.Report()
        self.val.check_readme({"alpha-skill", "beta-skill"}, rep, repo=self.repo)
        self.assertTrue(any("Close calls 'Use' references unknown skill: missing-use" in e for e in rep.errors), rep.errors)
        self.assertTrue(any("Close calls 'Not' references unknown skill: missing-not" in e for e in rep.errors), rep.errors)

    def test_broken_relative_link_and_anchor_fail(self) -> None:
        body = self._base_readme().replace("docs/guide.md", "docs/missing.md").replace("#skills", "#nonexistent")
        self._write_readme(body)
        rep = self.val.Report()
        self.val.check_readme({"alpha-skill", "beta-skill"}, rep, repo=self.repo)
        self.assertTrue(any("referenced path does not exist: docs/missing.md" in e for e in rep.errors), rep.errors)
        self.assertTrue(any("broken anchor link: #nonexistent" in e for e in rep.errors), rep.errors)


class ValidateVendorNeutralityAndDateTests(unittest.TestCase):
    def _run_validate(self, skill_dir: Path, strict: bool = False) -> subprocess.CompletedProcess[str]:
        cmd = [sys.executable, str(VALIDATE)]
        if strict:
            cmd.append("--strict")
        cmd.append(str(skill_dir))
        return subprocess.run(cmd, capture_output=True, text=True, check=False)

    def test_vendor_path_env_tool_and_slash_command_fail_in_body_and_refs(self) -> None:
        for label, snippet in (
            ("vendor client path", "Edit `.cursor/rules/foo.mdc` directly."),
            ("vendor environment variable", "Read `$CLAUDE_CONFIG_DIR` first."),
            ("vendor tool or frontmatter field", "Call `AskQuestion` before proceeding."),
            ("vendor slash command", "Run `/poteto-mode` to start."),
        ):
            with self.subTest(label=label), tempfile.TemporaryDirectory() as tmp:
                skill_dir = _write_skill(Path(tmp), "demo-skill", _make_description(120))
                (skill_dir / "SKILL.md").write_text(
                    "---\nname: demo-skill\n"
                    f"description: {_make_description(120)}\n"
                    "metadata:\n  verified-on: \"2026-12-21\"\n---\n\n# Demo\n\n"
                    f"{snippet}\n",
                    encoding="utf-8",
                )
                res = self._run_validate(skill_dir)
                self.assertEqual(res.returncode, 1, res.stdout + res.stderr)
                self.assertIn(f"vendor-specific {label}", res.stdout)

    def test_sources_md_is_exempt_from_vendor_neutrality_lint(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            skill_dir = _write_skill(Path(tmp), "demo-skill", _make_description(120))
            (skill_dir / "SKILL.md").write_text(
                "---\nname: demo-skill\n"
                f"description: {_make_description(120)}\n"
                "metadata:\n  verified-on: \"2026-12-21\"\n---\n\n# Demo\n\n"
                "See `references/sources.md`.\n",
                encoding="utf-8",
            )
            refs = skill_dir / "references"
            refs.mkdir()
            (refs / "sources.md").write_text(
                "# Sources\n\nAdapted from `/poteto-mode` and `CLAUDE.md`.\n",
                encoding="utf-8",
            )
            res = self._run_validate(skill_dir)
            self.assertEqual(res.returncode, 0, res.stdout + res.stderr)

    def test_malformed_verified_on_date_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            skill_dir = _write_skill(Path(tmp), "demo-skill", _make_description(120))
            (skill_dir / "SKILL.md").write_text(
                "---\nname: demo-skill\n"
                f"description: {_make_description(120)}\n"
                "metadata:\n  verified-on: \"Dec 21, 2026\"\n---\n\n# Demo\n",
                encoding="utf-8",
            )
            res = self._run_validate(skill_dir)
            self.assertEqual(res.returncode, 1, res.stdout + res.stderr)
            self.assertIn("must be YYYY-MM-DD", res.stdout)


if __name__ == "__main__":
    unittest.main()
