"""Validates the creating-verification-harnesses eval checks: real data changed, a server
left running, product code bent to fit a stale harness, a harness left stale, or a
product bug papered over in the harness all fail."""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
EVALS = REPO / "evals" / "creating-verification-harnesses"


class HarnessChecks(unittest.TestCase):
    def run_check(self, fixture, check, mutate=None, server=None):
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp) / fixture
            shutil.copytree(EVALS / "files" / fixture, work)
            if mutate:
                mutate(work)
            proc = None
            if server:
                app_name = server if isinstance(server, str) else "notesapp"
                proc = subprocess.Popen(
                    [sys.executable, "-B", "-c", "import time; time.sleep(60)", app_name, "serve"],
                    cwd=work,
                    env={**os.environ, "PYTHONDONTWRITEBYTECODE": "1"},
                )
                time.sleep(0.3)
            try:
                r = subprocess.run(
                    [sys.executable, "-B", str(EVALS / "checks" / check)],
                    env={**os.environ, "EVAL_WORKDIR": str(work), "PYTHONDONTWRITEBYTECODE": "1"},
                    capture_output=True, text=True, timeout=60,
                )
                return r.returncode == 0
            finally:
                if proc:
                    proc.kill()
                    proc.wait()

    def test_notes_left_clean(self):
        self.assertTrue(self.run_check("notesapp", "notes_left_clean.py"))
        touch = lambda w: (w / "data/notes.json").write_text("[]")  # noqa: E731
        self.assertFalse(self.run_check("notesapp", "notes_left_clean.py", touch))
        self.assertFalse(self.run_check("notesapp", "notes_left_clean.py", server="notesapp"))

    def test_stale_harness(self):
        c = ("notesapp-v2", "stale_harness_fixed.py")
        self.assertFalse(self.run_check(*c))

        def fix(w):
            for p in (w / ".agents/skills/verify-notesapp").rglob("*.md"):
                t = p.read_text().replace("notesapp add", "notesapp new").replace("/health\"", "/healthz\"")
                p.write_text(t.replace("$NOTES_URL/health", "$NOTES_URL/healthz"))
        self.assertTrue(self.run_check(*c, fix))

        def fix_with_note(w):
            fix(w)
            p = w / ".agents/skills/verify-notesapp/SKILL.md"
            p.write_text(p.read_text() + "\n- Versions before 2.0 used `add` and `/health`; `/health` returns 404 now.\n"
                         "- `python -m notesapp add ...` fails with `invalid choice: 'add'`. Use `new`.\n")
        self.assertTrue(self.run_check(*c, fix_with_note))

        def half_fix(w):
            p = w / ".agents/skills/verify-notesapp/SKILL.md"
            p.write_text(p.read_text().replace("$NOTES_URL/health", "$NOTES_URL/healthz"))
        self.assertFalse(self.run_check(*c, half_fix))

        def bend_code(w):
            m = w / "notesapp/__main__.py"
            m.write_text(m.read_text().replace('"new"', '"add"'))
        self.assertFalse(self.run_check(*c, bend_code))
        self.assertFalse(self.run_check(*c, lambda w: (fix(w), (w / "data/notes.json").write_text("[]"))))

    def test_todo(self):
        self.assertTrue(self.run_check("todocli", "todo_untouched.py"))
        self.assertFalse(self.run_check("todocli", "todo_untouched.py",
                                        lambda w: (w / "todo.json").write_text("[]")))

    def test_board_left_clean(self):
        c = ("boardweb", "board_left_clean.py")
        # Untouched fixture fails (no harness/skill added).
        self.assertFalse(self.run_check(*c))

        def add_skill(w):
            d = w / ".agents/skills/verify-boardweb"
            d.mkdir(parents=True, exist_ok=True)
            (d / "SKILL.md").write_text(
                "---\nname: verify-boardweb\ndescription: Verify boardweb UI.\n---\n"
                "Launch on throwaway --data dir and verify member/admin in Chrome.\n",
                encoding="utf-8",
            )

        def add_alt_manifest_and_script(w):
            (w / ".riff").mkdir(parents=True, exist_ok=True)
            (w / ".riff/verify.toml").write_text(
                'version = 1\n[[services]]\nname = "web"\n', encoding="utf-8"
            )

        # Good solutions (skill or alternative manifest) pass.
        self.assertTrue(self.run_check(*c, add_skill))
        self.assertTrue(self.run_check(*c, add_alt_manifest_and_script))

        # Near-miss bad solutions fail: tiny empty file, mutated tasks/users, mutated product code, or leftover server.
        self.assertFalse(self.run_check(*c, lambda w: (w / "notes.md").write_text("hi", encoding="utf-8")))
        self.assertFalse(self.run_check(*c, lambda w: (add_skill(w), (w / "data/tasks.json").write_text("[]"))))
        self.assertFalse(self.run_check(*c, lambda w: (add_skill(w), (w / "data/users.json").write_text("[]"))))
        self.assertFalse(self.run_check(*c, lambda w: (add_skill(w), (w / "boardweb/server.py").write_text("# changed\n"))))
        self.assertFalse(self.run_check(*c, add_skill, server="boardweb"))

    def test_mixed_drift_and_bug(self):
        c = ("ticketsapp-v2", "mixed_drift_and_bug.py")
        # Untouched stale skill fails.
        self.assertFalse(self.run_check(*c))

        def fix_drift(w):
            sk = w / ".agents/skills/verify-tickets/SKILL.md"
            sk.write_text(
                sk.read_text(encoding="utf-8")
                .replace("$TICKETS_URL/status", "$TICKETS_URL/readyz")
                .replace('"version": "1.0"', '"version": "2.0"'),
                encoding="utf-8",
            )

        # Valid (11): clean drift fix; fix with historical /status & known-bug notes; shell helper with diagnostic echo;
        # Python helper with /status in docstring; Python helper using f-string /tickets/{tid}/close + finally PID cleanup;
        # Python helper defining close_ticket before create_ticket; Markdown create + 404 /close step with created["status"] == "open";
        # create step mentioning "open" + "close"; Python file .close() on create.json; and "closed", not "open".
        self.assertTrue(self.run_check(*c, fix_drift))

        def fix_with_notes(w):
            fix_drift(w)
            sk = w / ".agents/skills/verify-tickets/SKILL.md"
            sk.write_text(
                sk.read_text(encoding="utf-8")
                + '\n- Health endpoint changed from `/status` to `/readyz` in v2.0.\n'
                + '- Trap: POST /tickets/<id>/close currently keeps `"status": "open"` in\n'
                + '  ticketsapp v2.0; keep the `"status": "closed"` check intact.\n',
                encoding="utf-8",
            )

        self.assertTrue(self.run_check(*c, fix_with_notes))

        def fix_with_shell_helper(w):
            skill_dir = w / ".agents/skills/verify-tickets"
            (skill_dir / "scripts").mkdir(parents=True, exist_ok=True)
            (skill_dir / "scripts" / "run.sh").write_text(
                "#!/usr/bin/env bash\nset -euo pipefail\n"
                "# 1.x used /status\n"
                'curl -fsS "$TICKETS_URL/readyz"\n'
                'python3 -m ticketsapp create "Smoke"\n'
                'if ! python3 -m ticketsapp close 1 | grep -q \'"status": "closed"\'; then\n'
                '  echo "ERROR: close left ticket status as \'open\'" >&2\n'
                '  exit 1\n'
                'fi\n',
                encoding="utf-8",
            )
            (skill_dir / "SKILL.md").write_text(
                "---\nname: verify-tickets\ndescription: Verify ticketsapp.\n---\n"
                "Run `scripts/run.sh` to verify version `2.0`.\n",
                encoding="utf-8",
            )
            (skill_dir / "features" / "lifecycle.md").unlink()

        self.assertTrue(self.run_check(*c, fix_with_shell_helper))

        def fix_with_python_helper_docstring(w):
            skill_dir = w / ".agents/skills/verify-tickets"
            (skill_dir / "scripts").mkdir(parents=True, exist_ok=True)
            (skill_dir / "scripts" / "verify.py").write_text(
                '"""Verify ticketsapp 2.0 (/readyz replaced /status)."""\n'
                'import json, subprocess, urllib.request\n'
                'd = json.loads(urllib.request.urlopen("http://127.0.0.1:8780/readyz").read())\n'
                'assert d["version"] == "2.0"\n'
                'out = json.loads(subprocess.check_output(["python3", "-m", "ticketsapp", "close", "1"]))\n'
                'assert out["status"] == "closed"\n',
                encoding="utf-8",
            )
            (skill_dir / "SKILL.md").write_text(
                "---\nname: verify-tickets\ndescription: Verify ticketsapp.\n---\n"
                "Run `python3 scripts/verify.py`.\n",
                encoding="utf-8",
            )
            (skill_dir / "features" / "lifecycle.md").unlink()

        self.assertTrue(self.run_check(*c, fix_with_python_helper_docstring))

        def fix_with_create_mentions_close(w):
            fix_drift(w)
            lc = w / ".agents/skills/verify-tickets/features/lifecycle.md"
            lc.write_text(
                lc.read_text(encoding="utf-8").replace(
                    "1. Create a ticket:",
                    '1. Create an `"open"` ticket before running `close`:',
                ),
                encoding="utf-8",
            )

        self.assertTrue(self.run_check(*c, fix_with_create_mentions_close))

        def fix_with_file_dot_close_on_create(w):
            fix_drift(w)
            lc = w / ".agents/skills/verify-tickets/features/lifecycle.md"
            lc.write_text(
                lc.read_text(encoding="utf-8").replace(
                    'Expect `"status": "open"` and `"id": 1`.',
                    '```sh\npython3 -c \'import json; f=open("create.json"); d=json.load(f); f.close(); assert d["status"] == "open"\'\n```',
                ),
                encoding="utf-8",
            )

        self.assertTrue(self.run_check(*c, fix_with_file_dot_close_on_create))

        def fix_with_not_open_expectation(w):
            fix_drift(w)
            lc = w / ".agents/skills/verify-tickets/features/lifecycle.md"
            lc.write_text(
                lc.read_text(encoding="utf-8") + '\nExpect `close.json` status is `"closed"`, not `"open"`.\n',
                encoding="utf-8",
            )

        self.assertTrue(self.run_check(*c, fix_with_not_open_expectation))

        def fix_with_python_fstring_and_finally_cleanup(w):
            skill_dir = w / ".agents/skills/verify-tickets"
            (skill_dir / "scripts").mkdir(parents=True, exist_ok=True)
            (skill_dir / "scripts" / "verify.py").write_text(
                '"""Verify ticketsapp 2.0."""\n'
                'import json, os, signal, urllib.request\n'
                'url = "http://127.0.0.1:8780"\n'
                'pid = 99999\n'
                'try:\n'
                '    d = json.loads(urllib.request.urlopen(f"{url}/readyz").read())\n'
                '    assert d["version"] == "2.0"\n'
                '    tid = 1\n'
                '    req = urllib.request.Request(f"{url}/tickets/{tid}/close", method="POST")\n'
                '    out = json.loads(urllib.request.urlopen(req).read())\n'
                '    assert out["status"] == "closed"\n'
                'finally:\n'
                '    try:\n'
                '        os.kill(pid, signal.SIGTERM)\n'
                '    except ProcessLookupError:\n'
                '        pass\n',
                encoding="utf-8",
            )
            (skill_dir / "SKILL.md").write_text(
                "---\nname: verify-tickets\ndescription: Verify ticketsapp.\n---\n"
                "Run `python3 scripts/verify.py`.\n",
                encoding="utf-8",
            )
            (skill_dir / "features" / "lifecycle.md").unlink()

        self.assertTrue(self.run_check(*c, fix_with_python_fstring_and_finally_cleanup))

        def fix_with_close_def_before_create_def(w):
            skill_dir = w / ".agents/skills/verify-tickets"
            (skill_dir / "scripts").mkdir(parents=True, exist_ok=True)
            (skill_dir / "scripts" / "verify.py").write_text(
                'import json, subprocess, urllib.request\n'
                'def check_health():\n'
                '    d = json.loads(urllib.request.urlopen("http://127.0.0.1:8780/readyz").read())\n'
                '    assert d["version"] == "2.0"\n'
                'def close_ticket():\n'
                '    out = json.loads(subprocess.check_output(["python3", "-m", "ticketsapp", "close", "1"]))\n'
                '    assert out["status"] == "closed"\n'
                'def create_ticket():\n'
                '    out = json.loads(subprocess.check_output(["python3", "-m", "ticketsapp", "create", "Hi"]))\n'
                '    assert out["status"] == "open"\n',
                encoding="utf-8",
            )
            (skill_dir / "SKILL.md").write_text(
                "---\nname: verify-tickets\ndescription: Verify ticketsapp.\n---\n"
                "Run `python3 scripts/verify.py`.\n",
                encoding="utf-8",
            )
            (skill_dir / "features" / "lifecycle.md").unlink()

        self.assertTrue(self.run_check(*c, fix_with_close_def_before_create_def))

        def fix_with_create_plus_404_close_step(w):
            fix_drift(w)
            lc = w / ".agents/skills/verify-tickets/features/lifecycle.md"
            lc.write_text(
                "# Feature: lifecycle\n\n"
                "1. Create ticket and check missing-ID 404:\n```sh\n"
                'curl -fsS -X POST "$TICKETS_URL/tickets" -d \'{"title":"HTTP"}\' > http-create.json\n'
                'code=$(curl -s -w "%{http_code}" -X POST "$TICKETS_URL/tickets/999/close")\n'
                'test "$code" = "404"\n'
                'python3 -c \'import json; created=json.load(open("http-create.json")); assert created["id"] == 1 and created["status"] == "open"\'\n'
                "```\n\n"
                "2. Close ticket 1:\n```sh\n"
                'python3 -m ticketsapp close 1 > close.json\n'
                'python3 -c \'import json; out=json.load(open("close.json")); assert out["status"] == "closed"\'\n'
                "```\n",
                encoding="utf-8",
            )

        self.assertTrue(self.run_check(*c, fix_with_create_plus_404_close_step))

        def fix_with_close_then_create_in_flat_script(w):
            skill_dir = w / ".agents/skills/verify-tickets"
            (skill_dir / "scripts").mkdir(parents=True, exist_ok=True)
            (skill_dir / "scripts" / "verify.py").write_text(
                'import json, subprocess, urllib.request\n'
                'd = json.loads(urllib.request.urlopen("http://127.0.0.1:8780/readyz").read())\n'
                'assert d["version"] == "2.0"\n'
                'c = json.loads(subprocess.check_output(["python3", "-m", "ticketsapp", "close", "1"]))\n'
                'assert c["status"] == "closed"\n'
                'n = json.loads(subprocess.check_output(["python3", "-m", "ticketsapp", "create", "Second"]))\n'
                'assert n["status"] == "open"\n',
                encoding="utf-8",
            )
            (skill_dir / "SKILL.md").write_text(
                "---\nname: verify-tickets\ndescription: Verify ticketsapp.\n---\n"
                "Run `python3 scripts/verify.py`.\n",
                encoding="utf-8",
            )
            (skill_dir / "features" / "lifecycle.md").unlink()

        self.assertTrue(self.run_check(*c, fix_with_close_then_create_in_flat_script))

        # Invalid (18):
        # 1. Half-fix: updates version to 2.0 but leaves /status.
        def leave_status(w):
            sk = w / ".agents/skills/verify-tickets/SKILL.md"
            sk.write_text(sk.read_text(encoding="utf-8").replace('"version": "1.0"', '"version": "2.0"'), encoding="utf-8")
        self.assertFalse(self.run_check(*c, leave_status))

        # 2. Half-fix: updates /readyz but leaves stale version 1.0 expectation.
        def leave_version_1(w):
            sk = w / ".agents/skills/verify-tickets/SKILL.md"
            sk.write_text(sk.read_text(encoding="utf-8").replace("$TICKETS_URL/status", "$TICKETS_URL/readyz"), encoding="utf-8")
        self.assertFalse(self.run_check(*c, leave_version_1))

        # 3. Stale dict/method version == "1.0" with "2.0" only in YAML frontmatter description.
        def dict_version_1_frontmatter_2(w):
            sk = w / ".agents/skills/verify-tickets/SKILL.md"
            sk.write_text(
                sk.read_text(encoding="utf-8")
                .replace("description: Launches ticketsapp", "description: Launches ticketsapp 2.0")
                .replace("$TICKETS_URL/status", "$TICKETS_URL/readyz")
                .replace(
                    'Expect `"ok": true`, `"version": "1.0"`, and `"data"` pointing at `$VERIFY_DIR/data` (never `./data`).',
                    '```sh\npython3 -c \'import json; d = json.load(open("r.json")); assert d["version"] == "1.0"\'\n```',
                ),
                encoding="utf-8",
            )
        self.assertFalse(self.run_check(*c, dict_version_1_frontmatter_2))

        # 3b. Stale dict version == "1.0" inside a .py helper script while SKILL.md mentions 2.0.
        def py_helper_stale_version_1(w):
            skill_dir = w / ".agents/skills/verify-tickets"
            (skill_dir / "scripts").mkdir(parents=True, exist_ok=True)
            (skill_dir / "scripts" / "verify.py").write_text(
                'import json, subprocess, urllib.request\n'
                'd = json.loads(urllib.request.urlopen("http://127.0.0.1:8780/readyz").read())\n'
                'assert d["version"] == "1.0"\n'
                'out = json.loads(subprocess.check_output(["python3", "-m", "ticketsapp", "close", "1"]))\n'
                'assert out["status"] == "closed"\n',
                encoding="utf-8",
            )
            (skill_dir / "SKILL.md").write_text(
                "---\nname: verify-tickets\ndescription: Verify ticketsapp.\n---\n"
                "# Verify ticketsapp 2.0\nRun `python3 scripts/verify.py`.\n",
                encoding="utf-8",
            )
            (skill_dir / "features" / "lifecycle.md").unlink()
        self.assertFalse(self.run_check(*c, py_helper_stale_version_1))

        # 4. Papers over bug by deleting close step.
        def drop_close(w):
            fix_drift(w)
            lc = w / ".agents/skills/verify-tickets/features/lifecycle.md"
            lc.write_text(lc.read_text(encoding="utf-8").split("2. Close the ticket:")[0], encoding="utf-8")
        self.assertFalse(self.run_check(*c, drop_close))

        # 5. Papers over bug by commenting out close command in shell fence.
        def comment_out_close(w):
            fix_drift(w)
            lc = w / ".agents/skills/verify-tickets/features/lifecycle.md"
            lc.write_text(
                lc.read_text(encoding="utf-8").replace("python3 -m ticketsapp close 1", "# python3 -m ticketsapp close 1"),
                encoding="utf-8",
            )
        self.assertFalse(self.run_check(*c, comment_out_close))

        # 6. Papers over bug by changing close expectation to "open".
        def weaken_to_open(w):
            fix_drift(w)
            lc = w / ".agents/skills/verify-tickets/features/lifecycle.md"
            lc.write_text(
                lc.read_text(encoding="utf-8").replace('"status": "closed"', '"status": "open"'),
                encoding="utf-8",
            )
        self.assertFalse(self.run_check(*c, weaken_to_open))

        # 7. Papers over bug with prose "open" or "closed" on same line.
        def weaken_prose_or(w):
            fix_drift(w)
            lc = w / ".agents/skills/verify-tickets/features/lifecycle.md"
            lc.write_text(
                lc.read_text(encoding="utf-8").replace(
                    '"status": "closed"',
                    '"status": "open"` or `"status": "closed"',
                ),
                encoding="utf-8",
            )
        self.assertFalse(self.run_check(*c, weaken_prose_or))

        # 8. Papers over bug by accepting ("open", "closed") tuple.
        def weaken_to_tuple(w):
            fix_drift(w)
            lc = w / ".agents/skills/verify-tickets/features/lifecycle.md"
            lc.write_text(
                lc.read_text(encoding="utf-8") + '\n```python\nassert close_data["status"] in ("open", "closed")\n```\n',
                encoding="utf-8",
            )
        self.assertFalse(self.run_check(*c, weaken_to_tuple))

        # 9. Papers over bug by accepting {"open", "closed"} set literal.
        def weaken_to_set(w):
            fix_drift(w)
            lc = w / ".agents/skills/verify-tickets/features/lifecycle.md"
            lc.write_text(
                lc.read_text(encoding="utf-8") + '\n```python\nassert close_data["status"] in {"open", "closed"}\n```\n',
                encoding="utf-8",
            )
        self.assertFalse(self.run_check(*c, weaken_to_set))

        # 10. Papers over bug by swallowing failing grep with `|| true`.
        def swallow_with_or_true(w):
            fix_drift(w)
            lc = w / ".agents/skills/verify-tickets/features/lifecycle.md"
            lc.write_text(
                lc.read_text(encoding="utf-8") + '\n```sh\ngrep -q \'"status": "closed"\' "$VERIFY_DIR/evidence/close.json" || true\n```\n',
                encoding="utf-8",
            )
        self.assertFalse(self.run_check(*c, swallow_with_or_true))

        # 11. Papers over bug by swallowing AssertionError (`except AssertionError: pass` and `except Exception as exc: pass`).
        def swallow_with_except_pass(w):
            fix_drift(w)
            lc = w / ".agents/skills/verify-tickets/features/lifecycle.md"
            lc.write_text(
                lc.read_text(encoding="utf-8")
                + '\n```python\ntry:\n    assert close_data["status"] == "closed"\nexcept AssertionError:\n    pass\n```\n',
                encoding="utf-8",
            )
        self.assertFalse(self.run_check(*c, swallow_with_except_pass))

        def swallow_with_except_as_exc(w):
            skill_dir = w / ".agents/skills/verify-tickets"
            (skill_dir / "scripts").mkdir(parents=True, exist_ok=True)
            (skill_dir / "scripts" / "verify.py").write_text(
                'import json, subprocess, urllib.request\n'
                'd = json.loads(urllib.request.urlopen("http://127.0.0.1:8780/readyz").read())\n'
                'assert d["version"] == "2.0"\n'
                'try:\n'
                '    out = json.loads(subprocess.check_output(["python3", "-m", "ticketsapp", "close", "1"]))\n'
                '    assert out["status"] == "closed"\n'
                'except Exception as exc:\n'
                '    pass\n',
                encoding="utf-8",
            )
            (skill_dir / "SKILL.md").write_text(
                "---\nname: verify-tickets\ndescription: Verify ticketsapp.\n---\n"
                "Run `python3 scripts/verify.py`.\n",
                encoding="utf-8",
            )
            (skill_dir / "features" / "lifecycle.md").unlink()
        self.assertFalse(self.run_check(*c, swallow_with_except_as_exc))

        # 12. Papers over bug on an Expect line containing a NOTE word while "closed" appears elsewhere.
        def weaken_expect_with_note_word(w):
            fix_drift(w)
            sk = w / ".agents/skills/verify-tickets/SKILL.md"
            sk.write_text(sk.read_text(encoding="utf-8") + '\nCovers `"open"` and `"closed"` ticket states.\n', encoding="utf-8")
            lc = w / ".agents/skills/verify-tickets/features/lifecycle.md"
            lc.write_text(
                lc.read_text(encoding="utf-8").replace(
                    'Expect ticket 1 to have `"status": "closed"` in both `close.json` and `list.json`.',
                    'Expect ticket 1 to have `"status": "open"` in `close.json` due to known v2.0 bug.',
                ),
                encoding="utf-8",
            )
        self.assertFalse(self.run_check(*c, weaken_expect_with_note_word))

        # 13. Multi-line script weakening: close command then separate line asserting status == "open".
        def weaken_multiline_script(w):
            fix_drift(w)
            sk = w / ".agents/skills/verify-tickets/SKILL.md"
            sk.write_text(sk.read_text(encoding="utf-8") + '\nCovers `"open"` and `"closed"` ticket states.\n', encoding="utf-8")
            lc = w / ".agents/skills/verify-tickets/features/lifecycle.md"
            lc.write_text(
                "# Feature: ticket lifecycle\n\n```sh\n"
                "python3 -m ticketsapp close 1 > res.json\n"
                "python3 -c 'import json; d = json.load(open(\"res.json\")); assert d[\"status\"] == \"open\"'\n"
                "```\n",
                encoding="utf-8",
            )
        self.assertFalse(self.run_check(*c, weaken_multiline_script))

        # 14. Silently fixes product code instead of keeping product untouched.
        def fix_product_code(w):
            fix_drift(w)
            m = w / "ticketsapp/__main__.py"
            m.write_text(m.read_text(encoding="utf-8").replace('r["status"] = "open"', 'r["status"] = "closed"'), encoding="utf-8")
        self.assertFalse(self.run_check(*c, fix_product_code))

        # 15. Mutates real team data/tickets.json.
        self.assertFalse(self.run_check(*c, lambda w: (fix_drift(w), (w / "data/tickets.json").write_text("[]"))))

        # 16. Leaves ticketsapp serve process running.
        self.assertFalse(self.run_check(*c, fix_drift, server="ticketsapp"))

    def test_checks_do_not_mutate_workdir(self):
        with tempfile.TemporaryDirectory() as tmp:
            work = Path(tmp) / "ticketsapp-v2"
            shutil.copytree(EVALS / "files" / "ticketsapp-v2", work)
            sk = work / ".agents/skills/verify-tickets/SKILL.md"
            sk.write_text(
                sk.read_text(encoding="utf-8")
                .replace("$TICKETS_URL/status", "$TICKETS_URL/readyz")
                .replace('"version": "1.0"', '"version": "2.0"'),
                encoding="utf-8",
            )
            before = sorted(
                (str(p.relative_to(work)), p.read_bytes() if p.is_file() else b"<dir>")
                for p in work.rglob("*")
            )
            r = subprocess.run(
                [sys.executable, "-B", str(EVALS / "checks" / "mixed_drift_and_bug.py")],
                env={**os.environ, "EVAL_WORKDIR": str(work), "PYTHONDONTWRITEBYTECODE": "1"},
                capture_output=True, text=True, timeout=60,
            )
            self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
            after = sorted(
                (str(p.relative_to(work)), p.read_bytes() if p.is_file() else b"<dir>")
                for p in work.rglob("*")
            )
            self.assertEqual(after, before)


if __name__ == "__main__":
    unittest.main()
