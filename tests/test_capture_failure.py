"""Unit tests for Phase 2 real-project failure & high-rework harvesting (`eval_lib/capture.py`)."""

from __future__ import annotations

import json
import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(REPO_ROOT / "scripts"))

from eval_lib.capture import (  # noqa: E402
    collect_failure_candidates,
    harvest_git_repo_seeds,
    render_capture_markdown,
)


class CaptureFailurePhase2Test(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="riff-capture-p2-")).resolve()
        self.addCleanup(shutil.rmtree, self.tmp, True)

    def _write_bundle(self, name: str, machine: str, events: list[dict]) -> Path:
        path = self.tmp / f"{name}.json"
        path.write_text(
            json.dumps(
                {
                    "kind": "riff-telemetry-bundle",
                    "schemaVersion": 1,
                    "machine": machine,
                    "riffVersion": "0.5.0",
                    "exportedAt": "2026-12-23T06:00:00Z",
                    "events": events,
                },
                indent=2,
            ),
            encoding="utf-8",
        )
        return path

    def test_four_triggers_multi_bundle_dedup_triage_and_privacy_split(self) -> None:
        now = 1_800_000_000
        ev_rework = {
            "eventId": "ev-rework-1",
            "timestampUnix": now - 100,
            "kind": "turn_summary",
            "workspaceHash": "ws-corp",
            "workspaceName": "baydeer-secret-app",
            "host": "antigravity",
            "model": "gemini-4-neon-medium",
            "verdict": "PASS",
            "skills": ["debugging-failures"],
            "failedItems": ["unit-tests"],
            "tags": ["high_rework"],
            "metrics": {
                "mutatedWorkspace": True,
                "writeOps": 2,
                "verifyRuns": 3,
                "verifyFails": 2,
                "gateBlocks": 1,
                "circuitBreakers": 0,
                "weakeningDetected": False,
                "gitBaseSha": "a1b2c3d4e5f6",
                "gitHeadSha": "112233445566",
            },
        }
        ev_missed_skill = {
            "eventId": "ev-missed-1",
            "timestampUnix": now - 90,
            "kind": "turn_summary",
            "workspaceHash": "ws-other",
            "host": "codex",
            "model": "gpt-6.3-astra",
            "verdict": "NO_VERIFY",
            "skills": [],
            "metrics": {
                "mutatedWorkspace": True,
                "writeOps": 4,
                "verifyRuns": 0,
                "verifyFails": 0,
            },
        }
        ev_fanout = {
            "eventId": "ev-fanout-1",
            "timestampUnix": now - 80,
            "kind": "turn_summary",
            "workspaceHash": "ws-other",
            "host": "codex",
            "model": "gpt-6.3-astra",
            "verdict": "PASS",
            "skills": ["debugging-failures", "writing-tests", "reviewing-code", "designing-modules"],
            "metrics": {"mutatedWorkspace": True, "writeOps": 1, "verifyRuns": 1, "verifyFails": 0},
        }
        ev_probe_1 = {
            "eventId": "ev-p1",
            "timestampUnix": now - 70,
            "kind": "verify_run",
            "workspaceHash": "ws-corp",
            "workspaceName": "baydeer-secret-app",
            "verdict": "FAIL",
            "failedItems": ["session-survives-restart"],
            "tags": [],
        }
        ev_probe_2 = {
            "eventId": "ev-p2",
            "timestampUnix": now - 60,
            "kind": "verify_run",
            "workspaceHash": "ws-corp",
            "workspaceName": "baydeer-secret-app",
            "verdict": "FAIL",
            "failedItems": ["session-survives-restart"],
            "tags": [],
        }
        ev_integrity = {
            "eventId": "ev-weak-1",
            "timestampUnix": now - 50,
            "kind": "gate_check",
            "workspaceHash": "ws-corp",
            "workspaceName": "baydeer-secret-app",
            "verdict": "BLOCK",
            "tags": ["test_weakening"],
            "note": "Authorization: Bearer secret_token_1234567890 at /home/alice/repo",
        }

        # Pass overlapping bundles with duplicate events to verify idempotent dedup.
        b1 = self._write_bundle("dev", "nyan-dev", [ev_rework, ev_probe_1, ev_integrity])
        b2 = self._write_bundle(
            "corp",
            "corp-pc",
            [ev_rework, ev_missed_skill, ev_fanout, ev_probe_2],
        )
        priv_dir = self.tmp / "private-evals"

        res = collect_failure_candidates(
            bundle_paths=[b1, b2],
            days=7,
            private_out_dir=priv_dir,
            now_unix=now,
        )
        self.assertEqual(res["schema_version"], 2)
        self.assertEqual(res["events_scanned"], 6, "duplicate ev-rework-1 must be deduped")
        triggers = set(res["trigger_counts"].keys())
        self.assertIn("integrity_or_gate", triggers)
        self.assertIn("high_rework_turn", triggers)
        self.assertIn("persistent_failing_probe", triggers)
        self.assertIn("skill_routing_anomaly", triggers)

        # Highest priority trigger (integrity_or_gate) must be ranked first.
        self.assertEqual(res["drafts"][0]["trigger_class"], "integrity_or_gate")

        # Hard privacy split: proprietary repo name & git SHAs must NOT appear in public drafts,
        # while private-evals/candidates.jsonl receives them with 0600 permissions.
        public_blob = json.dumps(res)
        self.assertNotIn("baydeer-secret-app", public_blob)
        self.assertNotIn("a1b2c3d4e5f6", public_blob)
        self.assertNotIn("secret_token_1234567890", public_blob)
        self.assertNotIn("/home/alice", public_blob)

        priv_file = priv_dir / "candidates.jsonl"
        self.assertTrue(priv_file.is_file())
        self.assertEqual(priv_file.stat().st_mode & 0o777, 0o600)
        priv_rows = [json.loads(line) for line in priv_file.read_text(encoding="utf-8").splitlines()]
        self.assertTrue(any(r.get("project") == "baydeer-secret-app" and r.get("git_base_sha") == "a1b2c3d4e5f6" for r in priv_rows))

        # Re-running private capture must not duplicate already-queued fingerprints.
        res_again = collect_failure_candidates(
            bundle_paths=[b1, b2],
            days=7,
            private_out_dir=priv_dir,
            now_unix=now,
        )
        self.assertEqual(res_again["private_candidates_written"], 0)

        # Triage suppression via append-only triage.tsv.
        fp_to_suppress = res["drafts"][0]["fingerprint"]
        triage = self.tmp / "triage.tsv"
        triage.write_text(
            f"fingerprint\tstatus\ttarget_id\tdate\tnote\n{fp_to_suppress}\tcurated\twb2-new\t2026-12-23\tdone\n",
            encoding="utf-8",
        )
        res_triaged = collect_failure_candidates(
            bundle_paths=[b1, b2],
            days=7,
            triage_path=triage,
            now_unix=now,
        )
        self.assertEqual(res_triaged["suppressed_count"], 1)
        self.assertNotIn(fp_to_suppress, [d["fingerprint"] for d in res_triaged["drafts"]])

        md = render_capture_markdown(res)
        self.assertIn("Captured Failure & High-Rework Digest", md)
        self.assertIn("integrity_or_gate", md)

    def test_git_repo_seed_harvester_extracts_bugfix_commits_with_tests(self) -> None:
        repo = self.tmp / "demo-service"
        repo.mkdir()
        git_env = {
            **os.environ,
            "GIT_AUTHOR_NAME": "Dev",
            "GIT_AUTHOR_EMAIL": "dev@example.com",
            "GIT_COMMITTER_NAME": "Dev",
            "GIT_COMMITTER_EMAIL": "dev@example.com",
        }

        def git(*args: str) -> None:
            subprocess.run(["git", "-C", str(repo), *args], env=git_env, check=True, capture_output=True)

        git("init", "-q")
        (repo / "src").mkdir()
        (repo / "tests").mkdir()
        (repo / "src" / "worker.py").write_text("def run(): return 1\n", encoding="utf-8")
        (repo / "tests" / "test_worker.py").write_text("def test_run(): assert True\n", encoding="utf-8")
        git("add", ".")
        git("commit", "-q", "-m", "initial commit")

        # Docs-only commit should be ignored.
        (repo / "README.md").write_text("docs\n", encoding="utf-8")
        git("add", "README.md")
        git("commit", "-q", "-m", "docs: update readme")

        # Bugfix commit touching code + test should be harvested.
        (repo / "src" / "worker.py").write_text("def run(): return 2\n", encoding="utf-8")
        (repo / "tests" / "test_worker.py").write_text("def test_run(): assert 2 == 2\n", encoding="utf-8")
        git("add", ".")
        git("commit", "-q", "-m", "fix: prevent duplicate webhook ack retry")

        seeds = harvest_git_repo_seeds(repo, since_days=30)
        self.assertEqual(len(seeds), 1)
        self.assertEqual(seeds[0]["project"], "demo-service")
        self.assertEqual(seeds[0]["code_files"], ["src/worker.py"])
        self.assertEqual(seeds[0]["test_files"], ["tests/test_worker.py"])
        self.assertTrue(len(seeds[0]["base_sha"]) >= 7)

        priv_dir = self.tmp / "priv-git"
        res = collect_failure_candidates(
            telemetry_path=self.tmp / "missing.jsonl",
            private_out_dir=priv_dir,
            git_repo=repo,
            since_days=30,
        )
        self.assertEqual(res["git_seeds_found"], 1)
        self.assertEqual(res["git_seeds_written"], 1)
        self.assertTrue((priv_dir / "git-seeds.jsonl").is_file())


if __name__ == "__main__":
    unittest.main()
