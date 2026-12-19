"""Tests for scripts/validate.py description length thresholds and strict mode."""

from __future__ import annotations

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
VALIDATE = REPO / "scripts" / "validate.py"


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


if __name__ == "__main__":
    unittest.main()
