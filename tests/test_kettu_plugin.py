"""Tests for the Kettu plugin source, builder, Marketplace package limits, workflow DAGs, and JS sandbox."""

from __future__ import annotations

import importlib.util
import json
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
BUILDER_PATH = REPO / "scripts" / "build-kettu-plugin.py"

_spec = importlib.util.spec_from_file_location("build_kettu_plugin", BUILDER_PATH)
assert _spec is not None and _spec.loader is not None
builder = importlib.util.module_from_spec(_spec)
_spec.loader.exec_module(builder)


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
