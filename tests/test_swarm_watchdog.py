"""Unit and CLI tests for scripts/swarm-watchdog.py."""

from __future__ import annotations

import json
import os
import stat
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
WATCHDOG = REPO / "scripts" / "swarm-watchdog.py"


def _run_watchdog(*args: str) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        [sys.executable, str(WATCHDOG), *args],
        cwd=REPO,
        capture_output=True,
        text=True,
        check=False,
    )


class SwarmWatchdogTests(unittest.TestCase):
    def test_script_is_executable(self) -> None:
        mode = WATCHDOG.stat().st_mode
        self.assertTrue(bool(mode & stat.S_IXUSR), "scripts/swarm-watchdog.py must be chmod +x")

    def test_healthy_working_swarm_never_alerts(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            board_path = Path(tmp) / "board.json"
            board_path.write_text(
                json.dumps(
                    {
                        "roster": [
                            {"name": "coordinator", "state": "waiting"},
                            {"name": "worker-1", "state": "working"},
                        ],
                        "messages": [
                            {
                                "seq": 5,
                                "sender": "coordinator",
                                "ts": "2027-01-01T10:00:00Z",
                                "text": "@worker-1 implement feature X",
                            }
                        ],
                    }
                ),
                encoding="utf-8",
            )
            proc = _run_watchdog(
                "--board-json",
                str(board_path),
                "--stall-seconds",
                "300",
                "--now",
                "2027-01-01T10:20:00Z",
                "--json",
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            out = json.loads(proc.stdout)
            self.assertFalse(out["stalled"])
            self.assertEqual(out["action"], "noop")
            self.assertIsNone(out["target"])
            self.assertEqual(out["head_seq"], 5)
            self.assertEqual(out["idle_seconds"], 1200)
            self.assertIn("worker-1", out["reason"])

    def test_idle_below_threshold_is_noop(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            board_path = Path(tmp) / "board.json"
            board_path.write_text(
                json.dumps(
                    {
                        "roster": {"coordinator": "waiting", "worker-1": "waiting"},
                        "messages": [
                            {
                                "seq": 6,
                                "sender": "worker-1",
                                "ts": 1_700_000_000,
                                "text": "Interim progress pushed to branch",
                            }
                        ],
                    }
                ),
                encoding="utf-8",
            )
            proc = _run_watchdog(
                "--board-json",
                str(board_path),
                "--stall-seconds",
                "300",
                "--now",
                str(1_700_000_299),
                "--json",
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            out = json.loads(proc.stdout)
            self.assertFalse(out["stalled"])
            self.assertEqual(out["action"], "noop")
            self.assertEqual(out["idle_seconds"], 299)

    def test_done_finished_swarm_never_alerts(self) -> None:
        cases = [
            {"sender": "coordinator", "text": "[done] All slices verified and merged."},
            {"sender": "worker-1", "text": "@coordinator [done] Commit abc123 passes all tests."},
            {"sender": "coordinator", "text": "@all [DONE] Closing swarm."},
        ]
        for idx, msg in enumerate(cases, start=1):
            with self.subTest(case=idx):
                with tempfile.TemporaryDirectory() as tmp:
                    board_path = Path(tmp) / "board.json"
                    board_path.write_text(
                        json.dumps(
                            {
                                "roster": {"coordinator": "waiting", "worker-1": "waiting"},
                                "messages": [
                                    {
                                        "seq": 10 + idx,
                                        "sender": msg["sender"],
                                        "ts": "2027-01-01T10:00:00Z",
                                        "text": msg["text"],
                                    }
                                ],
                            }
                        ),
                        encoding="utf-8",
                    )
                    proc = _run_watchdog(
                        "--board-json",
                        str(board_path),
                        "--stall-seconds",
                        "300",
                        "--now",
                        "2027-01-01T12:00:00Z",
                        "--json",
                    )
                    self.assertEqual(proc.returncode, 0, proc.stderr)
                    out = json.loads(proc.stdout)
                    self.assertFalse(out["stalled"])
                    self.assertEqual(out["action"], "noop")
                    self.assertIn("[done]", out["reason"])

    def test_true_stall_targets_coordinator_when_all_workers_idle_or_blocker_posted(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            board_path = Path(tmp) / "board.json"
            board_path.write_text(
                json.dumps(
                    {
                        "roster": [
                            {"name": "coordinator", "state": "waiting"},
                            {"name": "worker-1", "state": "waiting"},
                            {"name": "worker-2", "state": "stopped"},
                        ],
                        "messages": [
                            {
                                "seq": 14,
                                "sender": "worker-1",
                                "ts": "2027-01-01T10:00:00Z",
                                "text": "@coordinator [blocker] Need API key decision before proceeding.",
                            }
                        ],
                    }
                ),
                encoding="utf-8",
            )
            proc = _run_watchdog(
                "--board-json",
                str(board_path),
                "--stall-seconds",
                "300",
                "--now",
                "2027-01-01T10:06:00Z",
                "--json",
            )
            self.assertEqual(proc.returncode, 2, proc.stderr)
            out = json.loads(proc.stdout)
            self.assertTrue(out["stalled"])
            self.assertEqual(out["action"], "nudge")
            self.assertEqual(out["target"], "@coordinator")
            self.assertEqual(out["head_seq"], 14)
            self.assertEqual(out["idle_seconds"], 360)
            self.assertFalse(out["deduplicated"])

    def test_unanswered_mention_targets_specific_idle_worker(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            board_path = Path(tmp) / "board.json"
            # Note: brief also mentions `@coordinator [done]` inside instructions — must NOT be treated as finished!
            board_path.write_text(
                json.dumps(
                    {
                        "roster": [
                            {"name": "coordinator", "state": "waiting"},
                            {"name": "verifier", "state": "waiting"},
                        ],
                        "messages": [
                            {
                                "seq": 21,
                                "sender": "coordinator",
                                "ts": "2027-01-01T10:00:00Z",
                                "text": "@verifier audit @kettuai/plugin-api changes and post `@coordinator [done]` when clean.",
                            }
                        ],
                    }
                ),
                encoding="utf-8",
            )
            proc = _run_watchdog(
                "--board-json",
                str(board_path),
                "--stall-seconds",
                "300",
                "--now",
                "2027-01-01T10:05:00Z",
                "--json",
            )
            self.assertEqual(proc.returncode, 2, proc.stderr)
            out = json.loads(proc.stdout)
            self.assertTrue(out["stalled"])
            self.assertEqual(out["action"], "nudge")
            self.assertEqual(out["target"], "@verifier")
            self.assertEqual(out["head_seq"], 21)
            self.assertEqual(out["idle_seconds"], 300)

    def test_mentioned_killed_worker_or_email_falls_back_to_coordinator(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            board_path = Path(tmp) / "board.json"
            board_path.write_text(
                json.dumps(
                    {
                        "roster": [
                            {"name": "coordinator", "state": "waiting"},
                            {"name": "worker-old", "state": "killed"},
                        ],
                        "messages": [
                            {
                                "seq": 25,
                                "sender": "worker-2",
                                "ts": "2027-01-01T10:00:00Z",
                                "text": "Sent note to dev@example.com; @worker-old please check @kettuai/plugin-api",
                            }
                        ],
                    }
                ),
                encoding="utf-8",
            )
            proc = _run_watchdog(
                "--board-json",
                str(board_path),
                "--stall-seconds",
                "300",
                "--now",
                "2027-01-01T10:10:00Z",
                "--json",
            )
            self.assertEqual(proc.returncode, 2, proc.stderr)
            out = json.loads(proc.stdout)
            self.assertEqual(out["target"], "@coordinator")

    def test_deduplication_across_repeated_ticks_and_reset_on_new_seq(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            board_dir = Path(tmp) / "board"
            board_dir.mkdir()
            state_file = Path(tmp) / "state" / "watchdog.json"

            (board_dir / "roster.json").write_text(
                json.dumps({"coordinator": "waiting", "worker-a": "waiting"}),
                encoding="utf-8",
            )
            (board_dir / "messages.jsonl").write_text(
                json.dumps(
                    {
                        "seq": 30,
                        "sender": "coordinator",
                        "ts": "2027-01-01T10:00:00Z",
                        "text": "@worker-a start implementation",
                    }
                )
                + "\n",
                encoding="utf-8",
            )

            # Tick 1: stalled at seq 30 -> alerts once (exit 2) and persists state
            p1 = _run_watchdog(
                "--board-dir",
                str(board_dir),
                "--state-file",
                str(state_file),
                "--stall-seconds",
                "300",
                "--now",
                "2027-01-01T10:06:00Z",
                "--json",
            )
            self.assertEqual(p1.returncode, 2, p1.stderr)
            r1 = json.loads(p1.stdout)
            self.assertEqual(r1["action"], "nudge")
            self.assertEqual(r1["target"], "@worker-a")
            self.assertEqual(r1["head_seq"], 30)
            self.assertFalse(r1["deduplicated"])
            self.assertTrue(state_file.is_file())

            # Tick 2: same head_seq=30 later -> deduplicated noop (exit 0)
            p2 = _run_watchdog(
                "--board-dir",
                str(board_dir),
                "--state-file",
                str(state_file),
                "--stall-seconds",
                "300",
                "--now",
                "2027-01-01T10:15:00Z",
                "--json",
            )
            self.assertEqual(p2.returncode, 0, p2.stderr)
            r2 = json.loads(p2.stdout)
            self.assertTrue(r2["stalled"])
            self.assertEqual(r2["action"], "noop")
            self.assertTrue(r2["deduplicated"])
            self.assertEqual(r2["head_seq"], 30)

            # Tick 3: new message seq 31 arrives -> below threshold (exit 0, healthy)
            with (board_dir / "messages.jsonl").open("a", encoding="utf-8") as fh:
                fh.write(
                    json.dumps(
                        {
                            "seq": 31,
                            "sender": "worker-a",
                            "ts": "2027-01-01T10:16:00Z",
                            "text": "Pushed draft branch, waiting on next step",
                        }
                    )
                    + "\n"
                )
            p3 = _run_watchdog(
                "--board-dir",
                str(board_dir),
                "--state-file",
                str(state_file),
                "--stall-seconds",
                "300",
                "--now",
                "2027-01-01T10:18:00Z",
                "--json",
            )
            self.assertEqual(p3.returncode, 0, p3.stderr)
            r3 = json.loads(p3.stdout)
            self.assertFalse(r3["stalled"])
            self.assertEqual(r3["action"], "noop")
            self.assertEqual(r3["head_seq"], 31)

            # Tick 4: seq 31 subsequently stalls -> dedup reset allows fresh nudge targeting @coordinator!
            p4 = _run_watchdog(
                "--board-dir",
                str(board_dir),
                "--state-file",
                str(state_file),
                "--stall-seconds",
                "300",
                "--now",
                "2027-01-01T10:22:00Z",
                "--json",
            )
            self.assertEqual(p4.returncode, 2, p4.stderr)
            r4 = json.loads(p4.stdout)
            self.assertTrue(r4["stalled"])
            self.assertEqual(r4["action"], "nudge")
            self.assertEqual(r4["target"], "@coordinator")
            self.assertEqual(r4["head_seq"], 31)
            self.assertFalse(r4["deduplicated"])

    def test_usage_and_io_errors_exit_with_code_1_not_2(self) -> None:
        # Missing required input flags must exit 1 (never 2, which means stall nudge).
        p_missing = _run_watchdog()
        self.assertEqual(p_missing.returncode, 1)

        # Missing file must exit 1.
        p_enoent = _run_watchdog("--board-json", "/nonexistent/path/board.json")
        self.assertEqual(p_enoent.returncode, 1)

        # Corrupt JSON must exit 1.
        with tempfile.TemporaryDirectory() as tmp:
            bad = Path(tmp) / "bad.json"
            bad.write_text("{broken json", encoding="utf-8")
            p_bad = _run_watchdog("--board-json", str(bad))
            self.assertEqual(p_bad.returncode, 1)

    def test_human_readable_output_and_epoch_ms_timestamps(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            board_path = Path(tmp) / "board.json"
            board_path.write_text(
                json.dumps(
                    {
                        "roster": {"coordinator": "waiting", "worker-1": "waiting"},
                        "messages": [
                            {
                                "seq": 3,
                                "sender": "coordinator",
                                "ts": 1_700_000_000_000,  # epoch milliseconds
                                "text": "@worker-1 check build",
                            }
                        ],
                    }
                ),
                encoding="utf-8",
            )
            proc = _run_watchdog(
                "--board-json",
                str(board_path),
                "--stall-seconds",
                "300",
                "--now",
                str(1_700_000_400),
            )
            self.assertEqual(proc.returncode, 2, proc.stderr)
            self.assertIn("[nudge] @worker-1", proc.stdout)
            self.assertIn("400s", proc.stdout)

    def test_dry_run_does_not_write_state_and_empty_board_is_noop(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            board_dir = Path(tmp) / "board"
            board_dir.mkdir()
            state_file = Path(tmp) / "state.json"

            # Empty board with idle roster -> noop (exit 0)
            (board_dir / "board.json").write_text(json.dumps({"messages": []}), encoding="utf-8")
            (board_dir / "status.json").write_text(
                json.dumps({"members": [{"name": "coordinator", "state": "waiting"}]}),
                encoding="utf-8",
            )
            p_empty = _run_watchdog("--board-dir", str(board_dir), "--now", "2027-01-01T10:10:00Z", "--json")
            self.assertEqual(p_empty.returncode, 0, p_empty.stderr)
            self.assertFalse(json.loads(p_empty.stdout)["stalled"])

            # Stalled board with --dry-run -> exit 2 without creating --state-file
            (board_dir / "board.json").write_text(
                json.dumps(
                    {
                        "messages": [
                            {
                                "seq": 4,
                                "sender": "worker-1",
                                "ts": "2027-01-01T10:00:00Z",
                                "text": "waiting for review",
                            }
                        ]
                    }
                ),
                encoding="utf-8",
            )
            p_dry = _run_watchdog(
                "--board-dir",
                str(board_dir),
                "--state-file",
                str(state_file),
                "--dry-run",
                "--stall-seconds",
                "300",
                "--now",
                "2027-01-01T10:08:00Z",
                "--json",
            )
            self.assertEqual(p_dry.returncode, 2, p_dry.stderr)
            self.assertFalse(state_file.exists())


if __name__ == "__main__":
    unittest.main()
