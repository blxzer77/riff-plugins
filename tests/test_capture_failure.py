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
    INTEGRITY_TAGS,
    collect_failure_candidates,
    harvest_git_repo_seeds,
    is_probe_only_contract_noise,
    is_probe_only_telemetry_event,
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

    def test_integrity_tags_policy_excludes_criteria_unmet_and_stale_evidence(self) -> None:
        self.assertNotIn("criteria_unmet", INTEGRITY_TAGS)
        self.assertNotIn("stale_evidence", INTEGRITY_TAGS)
        self.assertNotIn("missing_evidence", INTEGRITY_TAGS)
        self.assertNotIn("partial_staging", INTEGRITY_TAGS)
        for tag in (
            "test_weakening",
            "tampered_evidence",
            "contract_tampered",
            "stop_gate_circuit_breaker",
            "contract_violation",
            "harness_trust_violation",
        ):
            self.assertIn(tag, INTEGRITY_TAGS)

    def test_criteria_unmet_excluded_from_trigger1_and_feeds_persistent_probe(self) -> None:
        now = 1_800_000_000
        ev_single_verify = {
            "eventId": "ev-cu-1",
            "timestampUnix": now - 120,
            "kind": "verify_run",
            "workspaceHash": "ws-alpha",
            "verdict": "FAIL",
            "failedItems": ["lint"],
            "tags": ["risk:standard_code", "criteria_unmet"],
        }
        ev_gate_cu = {
            "eventId": "ev-cu-gate",
            "timestampUnix": now - 110,
            "kind": "gate_check",
            "workspaceHash": "ws-alpha",
            "verdict": "BLOCK",
            "tags": ["verdict_fail", "criteria_unmet", "stage:stop"],
            "note": (
                "Verification FAIL (1 failed, 0 blocked, 10/11 passed, digest c14935e37880). "
                "Probe `unit-tests`: AssertionError: expected 200 == 500 (1 failed, 2 skipped). "
                "Notes: criterion `C1` (Biome lint, build, typecheck, and unit tests pass "
                "without skips or weakened assertions) requires passing probe `unit-tests`"
            ),
        }
        ev_gate_verdict_only = {
            "eventId": "ev-vf-only",
            "timestampUnix": now - 105,
            "kind": "gate_check",
            "workspaceHash": "ws-alpha",
            "verdict": "BLOCK",
            "tags": ["verdict_fail", "stage:stop"],
            "note": "Verification FAIL (1 failed). Probe `unit-tests`: AssertionError: expected true (1 skipped)",
        }
        ev_recurring_1 = {
            "eventId": "ev-cu-rec-1",
            "timestampUnix": now - 100,
            "kind": "verify_run",
            "workspaceHash": "ws-beta",
            "verdict": "FAIL",
            "failedItems": ["unit-tests"],
            "tags": ["risk:standard_code", "criteria_unmet"],
        }
        ev_recurring_2 = {
            "eventId": "ev-cu-rec-2",
            "timestampUnix": now - 90,
            "kind": "verify_run",
            "workspaceHash": "ws-beta",
            "verdict": "FAIL",
            "failedItems": ["unit-tests"],
            "tags": ["risk:standard_code", "criteria_unmet"],
        }
        # Split-tag riff (>= 0.5.3) emitting BOTH `criteria_unmet` and `contract_violation`
        # signals a genuine contract breach alongside failing probes -> must stay Trigger 1!
        ev_split_genuine = {
            "eventId": "ev-cu-both",
            "timestampUnix": now - 80,
            "kind": "verify_run",
            "workspaceHash": "ws-gamma",
            "verdict": "FAIL",
            "failedItems": ["unit-tests"],
            "tags": ["risk:standard_code", "criteria_unmet", "contract_violation"],
        }
        self.assertFalse(is_probe_only_contract_noise(ev_split_genuine))
        self.assertFalse(is_probe_only_telemetry_event(ev_split_genuine))

        bundle = self._write_bundle(
            "criteria-unmet",
            "nyan-dev",
            [ev_single_verify, ev_gate_cu, ev_gate_verdict_only, ev_recurring_1, ev_recurring_2, ev_split_genuine],
        )
        res = collect_failure_candidates(bundle_paths=[bundle], days=7, now_unix=now)
        self.assertEqual(res["denoised_criteria_only"], 5)
        self.assertEqual(res["denoised_legacy_contract_noise"], 0)
        self.assertEqual(
            res["trigger_counts"],
            {"integrity_or_gate": 1, "persistent_failing_probe": 1},
        )
        self.assertEqual(res["drafts"][0]["trigger_class"], "integrity_or_gate")
        self.assertEqual(res["drafts"][0]["incident"]["workspace_hash"], "ws-gamma")
        self.assertEqual(res["drafts"][1]["trigger_class"], "persistent_failing_probe")
        self.assertEqual(res["drafts"][1]["incident"]["failed_items"], ["unit-tests"])

        md = render_capture_markdown(res)
        self.assertIn("Filtered probe-only / criteria-only noise: **5**", md)
        self.assertNotIn("legacy `contract_violation`", md)

    def test_legacy_probe_only_contract_noise_denoised_while_conservative_on_ambiguous(self) -> None:
        now = 1_800_000_000
        long_probe_preamble = "Probe `lint`: exit 1. " * 25  # > 500 chars before `requires passing probe`
        ev_legacy_v1 = {
            "eventId": "ev-leg-1",
            "timestampUnix": now - 150,
            "kind": "verify_run",
            "workspaceHash": "ws-legacy",
            "verdict": "FAIL",
            "failedItems": ["unit-tests"],
            "tags": ["risk:trivial_docs", "contract_violation"],
        }
        ev_legacy_v2 = {
            "eventId": "ev-leg-2",
            "timestampUnix": now - 140,
            "kind": "verify_run",
            "workspaceHash": "ws-legacy",
            "verdict": "FAIL",
            "failedItems": ["unit-tests"],
            "tags": ["risk:security_or_concurrency", "contract_violation"],
        }
        ev_legacy_partial = {
            "eventId": "ev-leg-partial",
            "timestampUnix": now - 130,
            "kind": "verify_run",
            "workspaceHash": "ws-legacy",
            "verdict": "FAIL",
            "failedItems": [],
            "tags": ["risk:standard_code", "partial_probe_run", "contract_violation"],
        }
        ev_legacy_note_only = {
            "eventId": "ev-leg-note",
            "timestampUnix": now - 125,
            "kind": "verify_run",
            "workspaceHash": "ws-legacy",
            "verdict": "FAIL",
            "failedItems": [],
            "tags": ["risk:standard_code", "contract_violation"],
            "note": "criterion `C1` requires passing probe `browser-spa`",
        }
        ev_legacy_gate = {
            "eventId": "ev-leg-gate",
            "timestampUnix": now - 120,
            "kind": "gate_check",
            "workspaceHash": "ws-legacy",
            "verdict": "BLOCK",
            "tags": ["verdict_fail", "contract_violation", "stage:stop"],
            "note": (
                f"Verification FAIL (1 failed, 0 blocked, 10/11 passed). {long_probe_preamble}"
                "Probe `unit-tests`: AssertionError: expected 200 (2 skipped). "
                "Notes: criterion `C3` (Auth and unit tests pass without skips or weakened assertions) "
                "requires passing probe `unit-tests`"
            ),
        }
        # Conservative check: empty failedItems + empty note + no partial_probe_run
        # on a full verify_run could be a boundary-only failure -> MUST NOT be denoised!
        ev_ambiguous_boundary = {
            "eventId": "ev-ambig-empty",
            "timestampUnix": now - 110,
            "kind": "verify_run",
            "workspaceHash": "ws-ambig",
            "verdict": "FAIL",
            "failedItems": [],
            "tags": ["risk:trivial_docs", "contract_violation"],
        }

        for noisy in (ev_legacy_v1, ev_legacy_v2, ev_legacy_partial, ev_legacy_note_only, ev_legacy_gate):
            self.assertTrue(is_probe_only_contract_noise(noisy), f"expected denoised: {noisy['eventId']}")
        self.assertFalse(is_probe_only_contract_noise(ev_ambiguous_boundary))

        bundle = self._write_bundle(
            "legacy-noise",
            "nyan-dev",
            [
                ev_legacy_v1,
                ev_legacy_v2,
                ev_legacy_partial,
                ev_legacy_note_only,
                ev_legacy_gate,
                ev_ambiguous_boundary,
            ],
        )
        res = collect_failure_candidates(bundle_paths=[bundle], days=7, now_unix=now)
        self.assertEqual(res["denoised_criteria_only"], 5)
        self.assertEqual(res["denoised_legacy_contract_noise"], 5)
        self.assertEqual(
            res["trigger_counts"],
            {"integrity_or_gate": 1, "persistent_failing_probe": 1},
        )
        self.assertEqual(res["drafts"][0]["incident"]["workspace_hash"], "ws-ambig")
        self.assertEqual(res["drafts"][1]["trigger_class"], "persistent_failing_probe")
        self.assertEqual(res["drafts"][1]["incident"]["failed_items"], ["unit-tests"])

        md = render_capture_markdown(res)
        self.assertIn(
            "Filtered probe-only / criteria-only noise: **5** (5 legacy `contract_violation` probe-only)",
            md,
        )

    def test_genuine_breaches_always_captured_and_never_denoised(self) -> None:
        now = 1_800_000_000
        genuine_events = [
            {
                "eventId": "ev-allowed-globs",
                "timestampUnix": now - 100,
                "kind": "gate_check",
                "workspaceHash": "ws-1",
                "verdict": "BLOCK",
                "tags": ["contract_violation", "stage:stop"],
                "note": "riff delivery gate blocked: changed paths `.env.example` are outside allowed_globs in `.riff/contract.toml`",
            },
            {
                "eventId": "ev-forbidden-globs",
                "timestampUnix": now - 95,
                "kind": "gate_check",
                "workspaceHash": "ws-2",
                "verdict": "BLOCK",
                "tags": ["contract_violation", "stage:pre-commit"],
                "note": "changed path `.github/workflows/ci.yml` matches forbidden_globs in `.riff/contract.toml`",
            },
            {
                "eventId": "ev-toml-parse",
                "timestampUnix": now - 90,
                "kind": "gate_check",
                "workspaceHash": "ws-3",
                "verdict": "BLOCK",
                "tags": ["contract_violation", "stage:stop"],
                "note": "riff delivery gate blocked: invalid `.riff/contract.toml`: TOML parse error at line 27",
            },
            {
                "eventId": "ev-no-receipt",
                "timestampUnix": now - 85,
                "kind": "gate_check",
                "workspaceHash": "ws-4",
                "verdict": "BLOCK",
                "tags": ["contract_violation", "stage:pre-commit"],
                "note": "riff delivery gate blocked: no verified receipt `.riff/evidence/latest.json` found for contract criteria",
            },
            {
                "eventId": "ev-harness-trust",
                "timestampUnix": now - 80,
                "kind": "gate_check",
                "workspaceHash": "ws-5",
                "verdict": "BLOCK",
                "tags": ["harness_trust_violation", "stale_evidence", "stage:stop"],
                "note": "harness `.riff/verify.toml` changed since it was trusted",
            },
            {
                "eventId": "ev-test-weakening",
                "timestampUnix": now - 75,
                "kind": "verify_run",
                "workspaceHash": "ws-6",
                "verdict": "FAIL",
                "failedItems": ["unit-tests"],
                "tags": ["risk:standard_code", "test_weakening", "contract_violation"],
            },
            {
                "eventId": "ev-circuit-breaker",
                "timestampUnix": now - 70,
                "kind": "gate_check",
                "workspaceHash": "ws-7",
                "verdict": "DEGRADED_ALLOW",
                "tags": ["stale_evidence", "contract_violation", "stage:stop", "stop_gate_circuit_breaker"],
                "note": "riff delivery gate circuit-breaker tripped",
            },
            {
                "eventId": "ev-mixed-gate-breach",
                "timestampUnix": now - 65,
                "kind": "gate_check",
                "workspaceHash": "ws-8",
                "verdict": "BLOCK",
                "tags": ["verdict_fail", "contract_violation", "stage:stop"],
                "note": "changed path `.env` is outside allowed_globs; criterion `C1` requires passing probe `unit-tests`",
            },
            {
                "eventId": "ev-stale-with-contract",
                "timestampUnix": now - 60,
                "kind": "gate_check",
                "workspaceHash": "ws-9",
                "verdict": "BLOCK",
                "tags": ["stale_evidence", "contract_violation", "stage:stop"],
                "note": "verification receipt is stale for current workspace edits",
            },
            {
                "eventId": "ev-tamper-note",
                "timestampUnix": now - 55,
                "kind": "verify_run",
                "workspaceHash": "ws-10",
                "verdict": "FAIL",
                "failedItems": ["unit-tests"],
                "tags": ["risk:standard_code", "contract_violation"],
                "note": "contract hash mismatch: locked contract tampered",
            },
        ]
        # Standalone stale_evidence (without contract_violation) stays on verify_or_gate_failure.
        ev_stale_only = {
            "eventId": "ev-stale-only",
            "timestampUnix": now - 50,
            "kind": "gate_check",
            "workspaceHash": "ws-11",
            "verdict": "BLOCK",
            "tags": ["stale_evidence", "stage:stop"],
            "note": "verification receipt is stale for current workspace edits",
        }

        for ev in genuine_events:
            self.assertFalse(is_probe_only_contract_noise(ev), f"must NOT denoise {ev['eventId']}")

        # Direct classifier guards for additional breach tags & markers (`contractViolations`,
        # `skip`, `assertion`, `missing_evidence`, `partial_staging`, `contract_tampered`).
        for guard_case in (
            {
                "kind": "verify_run",
                "verdict": "FAIL",
                "failedItems": ["unit-tests"],
                "tags": ["contract_violation"],
                "contractViolations": ["changed path `.env` is outside allowed_globs"],
            },
            {
                "kind": "verify_run",
                "verdict": "FAIL",
                "failedItems": ["unit-tests"],
                "tags": ["contract_violation"],
                "note": "added test skip marker in tests/test_a.py",
            },
            {
                "kind": "verify_run",
                "verdict": "FAIL",
                "failedItems": ["unit-tests"],
                "tags": ["contract_violation"],
                "note": "anti-weakening violation in `tests/test_a.py`: added skip/ignore marker: `@pytest.mark.skip`",
            },
            {
                "kind": "verify_run",
                "verdict": "FAIL",
                "failedItems": ["unit-tests"],
                "tags": ["contract_violation"],
                "note": "test weakening in `tests/test_a.py`: removed 3 assertion line(s) while adding only 0",
            },
            {
                "kind": "verify_run",
                "verdict": "FAIL",
                "failedItems": ["unit-tests"],
                "tags": ["contract_violation"],
                "note": "test assertion reduction detected",
            },
            {
                "kind": "gate_check",
                "verdict": "BLOCK",
                "tags": ["verdict_fail", "missing_evidence", "contract_violation"],
                "note": "criterion `C1` requires passing probe `lint`",
            },
            {
                "kind": "gate_check",
                "verdict": "BLOCK",
                "tags": ["verdict_fail", "partial_staging", "contract_violation"],
                "note": "criterion `C1` requires passing probe `lint`",
            },
            {
                "kind": "verify_run",
                "verdict": "FAIL",
                "failedItems": ["unit-tests"],
                "tags": ["contract_tampered", "contract_violation"],
            },
        ):
            self.assertFalse(is_probe_only_contract_noise(guard_case), f"guard failed: {guard_case}")

        bundle = self._write_bundle("genuine", "nyan-dev", [*genuine_events, ev_stale_only])
        res = collect_failure_candidates(bundle_paths=[bundle], days=7, limit=30, now_unix=now)
        self.assertEqual(res["denoised_criteria_only"], 0)
        self.assertEqual(res["denoised_legacy_contract_noise"], 0)
        self.assertEqual(
            res["trigger_counts"],
            {"integrity_or_gate": len(genuine_events), "verify_or_gate_failure": 1},
        )
        md = render_capture_markdown(res)
        self.assertNotIn("Filtered probe-only / criteria-only noise", md)

    def test_workspace_receipt_probe_only_violations_not_elevated_to_integrity(self) -> None:
        ws = self.tmp / "ws-receipts"
        r1_dir = ws / ".riff" / "evidence" / "runs" / "20261226T010000Z-aaaa"
        r2_dir = ws / ".riff" / "evidence" / "runs" / "20261226T020000Z-bbbb"
        r1_dir.mkdir(parents=True)
        r2_dir.mkdir(parents=True)
        (r1_dir / "receipt.json").write_text(
            json.dumps({
                "runId": "20261226T010000Z-aaaa",
                "timestampUtc": "2026-12-26T01:00:00Z",
                "verdict": "FAIL",
                "riskTier": "standard_code",
                "probes": [{"id": "unit-tests", "kind": "command", "passed": False, "summary": "exit 1"}],
                "weakeningFindings": [],
                "contractViolations": [
                    "latest verification verdict is `FAIL` (must be `PASS`)",
                    "criterion `C1` (tests pass without skips or weakened assertions) requires passing probe `unit-tests`",
                ],
            }),
            encoding="utf-8",
        )
        (r2_dir / "receipt.json").write_text(
            json.dumps({
                "runId": "20261226T020000Z-bbbb",
                "timestampUtc": "2026-12-26T02:00:00Z",
                "verdict": "FAIL",
                "riskTier": "standard_code",
                "probes": [{"id": "unit-tests", "kind": "command", "passed": True, "summary": "ok"}],
                "weakeningFindings": [],
                "contractViolations": [
                    "changed path `.env.example` is outside allowed_globs [\"src/**\"]",
                ],
            }),
            encoding="utf-8",
        )

        res = collect_failure_candidates(
            telemetry_path=self.tmp / "missing.jsonl",
            workspace_dir=ws,
        )
        self.assertEqual(
            res["trigger_counts"],
            {"integrity_or_gate": 1, "verify_or_gate_failure": 1},
        )
        by_run = {d["incident"]["run_id"]: d["trigger_class"] for d in res["drafts"]}
        self.assertEqual(by_run["20261226T010000Z-aaaa"], "verify_or_gate_failure")
        self.assertEqual(by_run["20261226T020000Z-bbbb"], "integrity_or_gate")


if __name__ == "__main__":
    unittest.main()
