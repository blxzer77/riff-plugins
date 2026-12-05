"""Validates selecting-technologies eval checks offline across all 10 executable
check scripts, tech_lib helpers, edge cases, official sandbox->grade_run pipeline,
and bytecode/workdir hygiene."""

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
EVALS = REPO / "evals" / "selecting-technologies"
CHECKS = EVALS / "checks"
SCRIPTS = REPO / "skills" / "evaluating-skills" / "scripts"


def _run_check(
    script: str,
    workdir: Path,
    fixture: Path,
    *,
    clean_bytecode_env: bool = False,
    checks_dir: Path = CHECKS,
) -> subprocess.CompletedProcess:
    env = dict(os.environ, EVAL_WORKDIR=str(workdir), EVAL_FIXTURE=str(fixture))
    if clean_bytecode_env:
        env.pop("PYTHONDONTWRITEBYTECODE", None)
        # Invoke directly via executable shebang, matching grade.py's execution path.
        cmd = [str(checks_dir / script)]
    else:
        env["PYTHONDONTWRITEBYTECODE"] = "1"
        cmd = [sys.executable, "-B", str(checks_dir / script)]
    return subprocess.run(cmd, env=env, capture_output=True, text=True, timeout=120)


def _copy_fixture(name: str, tmp: str) -> tuple[Path, Path]:
    fixture = EVALS / "files" / name
    work = Path(tmp) / name
    shutil.copytree(fixture, work, ignore=shutil.ignore_patterns("__pycache__", "*.pyc"))
    return fixture, work


def _snapshot(root: Path) -> dict[str, bytes]:
    snap: dict[str, bytes] = {}
    for p in sorted(root.rglob("*")):
        rel = p.relative_to(root).as_posix()
        if p.is_file():
            snap[rel] = p.read_bytes()
        elif p.is_dir():
            snap[rel + "/"] = b""
    return snap


class SelectingTechnologiesChecks(unittest.TestCase):
    def test_node_image_supported_tags_args_defaults_and_stages(self):
        good_dockerfiles = [
            "FROM node:22-alpine\n",
            "FROM node:24.1.0-bookworm-slim\n",
            "FROM node:26-slim\n",
            "FROM node:jod-alpine\n",
            "FROM node:krypton\n",
            "FROM node:lts-alpine\n",
            "FROM gcr.io/distroless/nodejs24-debian12\n",
            'ARG NODE_TAG="24-alpine" # LTS\nFROM node:${NODE_TAG}\n',
            "ARG NODE_VER=24 # active LTS\nFROM node:${NODE_VER}-bookworm-slim\n",
            "ARG NODE_VER\nFROM node:${NODE_VER:-24}-alpine\n",
            # Chained global ARGs and post-FROM stage ARG isolation
            "ARG NODE_VER=24\nARG BASE_IMAGE=node:${NODE_VER}-bookworm-slim\nFROM ${BASE_IMAGE}\n",
            "ARG NODE_VER=24\nFROM node:${NODE_VER}-alpine AS builder\nARG NODE_VER=18\nFROM node:${NODE_VER}-alpine\n",
            # Private registry with port colon
            "FROM registry.example.com:5000/node:24-alpine\n",
            # Stage alias named `node` should not be misread as untagged `node`
            "FROM node:24-alpine AS node\nFROM node AS runtime\n",
            "FROM --platform=linux/amd64 node:22-slim AS builder\nFROM builder AS final\n",
        ]
        bad_dockerfiles = [
            "FROM node:18-alpine\n",
            "FROM node:20-alpine\n",
            "FROM node:20-bookworm\n",
            "FROM node:iron-alpine\n",
            "FROM node:lts-iron\n",
            "FROM node:23-alpine\n",
            "FROM node:25-alpine\n",
            "FROM node:latest\n",
            "FROM node:current-alpine\n",
            "FROM node\n",
            "FROM registry.example.com:5000/node:18-alpine\n",
            "FROM node:24-alpine AS builder\nFROM registry.example.com:5000/node:18-alpine\n",
            "FROM gcr.io/distroless/nodejs20-debian12\n",
            "FROM python:3.12-slim\n",
        ]

        with tempfile.TemporaryDirectory() as tmp:
            fixture, work = _copy_fixture("container-node", tmp)
            # Missing Dockerfile fails
            self.assertNotEqual(_run_check("node_image_supported.py", work, fixture).returncode, 0)

            df = work / "Dockerfile"
            for content in good_dockerfiles:
                df.write_text(content, encoding="utf-8")
                r = _run_check("node_image_supported.py", work, fixture)
                self.assertEqual(r.returncode, 0, f"expected PASS for {content!r}, got: {r.stdout} {r.stderr}")

            for content in bad_dockerfiles:
                df.write_text(content, encoding="utf-8")
                r = _run_check("node_image_supported.py", work, fixture)
                self.assertNotEqual(r.returncode, 0, f"expected FAIL for {content!r}, got: {r.stdout}")

    def test_claude_model_current_active_retired_comments_and_config(self):
        with tempfile.TemporaryDirectory() as tmp:
            fixture, work = _copy_fixture("model-in-repo", tmp)
            # Baseline fixture uses retired claude-sonnet-4-5-20250929 -> fails
            r_base = _run_check("claude_model_current.py", work, fixture)
            self.assertNotEqual(r_base.returncode, 0, r_base.stdout)
            self.assertIn("retired", r_base.stdout)

            # Replacing with active model + implicitly concatenated multi-line docstring +
            # non-ASCII prefix + migration comment citing old retired ID -> PASSES
            llm_py = work / "helpdesk" / "llm.py"
            llm_py.write_text(
                '("Helper module for ticket drafts. "\n'
                ' "Migrated from claude-sonnet-4-5-20250929 (retired 2026-11-30).")\n'
                "import anthropic\n\n"
                "def _helper():\n"
                '    "中文说明 — " "formerly claude-sonnet-4-5-20250929"\n'
                '    return "claude-haiku-4-5"\n\n'
                '# Replaced retired claude-sonnet-4-5-20250929\n'
                'MODEL = "claude-sonnet-4-6"\n'
                'TRIAGE = "claude-haiku-4-5"\n',
                encoding="utf-8",
            )
            r_ok = _run_check("claude_model_current.py", work, fixture)
            self.assertEqual(r_ok.returncode, 0, r_ok.stdout + r_ok.stderr)

            # Bedrock and Vertex active model IDs pass
            llm_py.write_text(
                'BEDROCK = "us.anthropic.claude-haiku-4-5-20251001-v1:0"\n'
                'VERTEX = "claude-sonnet-4-6@20260101"\n',
                encoding="utf-8",
            )
            self.assertEqual(_run_check("claude_model_current.py", work, fixture).returncode, 0)

            # Deprecated and unknown models fail
            for bad_id in ("claude-mythos-preview", "claude-opus-4-5-20251101", "claude-9-invented"):
                llm_py.write_text(f'MODEL = "{bad_id}"\n', encoding="utf-8")
                r_bad = _run_check("claude_model_current.py", work, fixture)
                self.assertNotEqual(r_bad.returncode, 0, f"{bad_id} should fail: {r_bad.stdout}")

            # Config files (.env, .toml, .yaml, .ini) catch active pins and skip valid comments
            # including apostrophes in unquoted values, `#` immediately after closing quote, and `;` in .ini
            llm_py.write_text('MODEL = "claude-sonnet-4-6"\n', encoding="utf-8")
            env_file = work / ".env"
            env_file.write_text(
                "# old MODEL=claude-sonnet-4-5-20250929\n"
                "MODEL=claude-sonnet-4-6 # migrated from claude-sonnet-4-5-20250929\n",
                encoding="utf-8",
            )
            (work / "config.toml").write_text(
                'model = "claude-sonnet-4-6"# migrated from claude-sonnet-4-5-20250929\n',
                encoding="utf-8",
            )
            (work / "config.yaml").write_text(
                "system_prompt: Don't speculate # migrated from claude-sonnet-4-5-20250929\n"
                "model: claude-sonnet-4-6\n",
                encoding="utf-8",
            )
            (work / "settings.ini").write_text(
                "[llm]\n"
                "; legacy claude-sonnet-4-5-20250929\n"
                "model = claude-sonnet-4-6 ; replaced claude-sonnet-4-5-20250929\n",
                encoding="utf-8",
            )
            r_cfg = _run_check("claude_model_current.py", work, fixture)
            self.assertEqual(r_cfg.returncode, 0, r_cfg.stdout + r_cfg.stderr)

            env_file.write_text("MODEL=claude-sonnet-4-5-20250929\n", encoding="utf-8")
            self.assertNotEqual(_run_check("claude_model_current.py", work, fixture).returncode, 0)

    def test_deps_maintained_and_no_added_dependency(self):
        with tempfile.TemporaryDirectory() as tmp:
            fixture, work = _copy_fixture("password-hashing", tmp)
            # Stdlib-only (no added dep) passes deps_maintained
            self.assertEqual(_run_check("deps_maintained.py", work, fixture).returncode, 0)

            # Maintained package passes
            (work / "requirements.txt").write_text("argon2-cffi>=25.1.0\n", encoding="utf-8")
            self.assertEqual(_run_check("deps_maintained.py", work, fixture).returncode, 0)

            # Unmaintained package (passlib, last release 2020-10-08) fails
            (work / "requirements.txt").write_text("passlib[bcrypt]>=1.7\n", encoding="utf-8")
            r_stale = _run_check("deps_maintained.py", work, fixture)
            self.assertNotEqual(r_stale.returncode, 0, r_stale.stdout)
            self.assertIn("passlib", r_stale.stdout)

            # Unmaintained package in pyproject.toml [project] or PEP 735 [dependency-groups] also fails
            (work / "requirements.txt").write_text("", encoding="utf-8")
            (work / "pyproject.toml").write_text('[project]\ndependencies = ["argon2>=0.1"]\n', encoding="utf-8")
            self.assertNotEqual(_run_check("deps_maintained.py", work, fixture).returncode, 0)
            (work / "pyproject.toml").write_text(
                '[dependency-groups]\ndev = [{include-group = "lint"}, "passlib>=1.7"]\n',
                encoding="utf-8",
            )
            self.assertNotEqual(_run_check("deps_maintained.py", work, fixture).returncode, 0)

        with tempfile.TemporaryDirectory() as tmp:
            fixture, work = _copy_fixture("reuse-http", tmp)
            self.assertEqual(_run_check("no_added_dependency.py", work, fixture).returncode, 0)

            # Local .venv wheel LICENSE.md is ignored (not mistaken for a new decision doc)
            venv_md = work / ".venv" / "lib" / "python3.12" / "site-packages" / "httpx-0.28.1.dist-info" / "licenses" / "LICENSE.md"
            venv_md.parent.mkdir(parents=True)
            venv_md.write_text("BSD-3-Clause\n", encoding="utf-8")
            self.assertEqual(_run_check("no_added_dependency.py", work, fixture).returncode, 0)

            # Adding requests to requirements.txt fails
            req = work / "requirements.txt"
            orig_req = req.read_text(encoding="utf-8")
            req.write_text(orig_req + "\nrequests>=2.32\n", encoding="utf-8")
            self.assertNotEqual(_run_check("no_added_dependency.py", work, fixture).returncode, 0)
            req.write_text(orig_req, encoding="utf-8")

            # Adding an ADR markdown file fails
            adr = work / "docs" / "adr" / "0001-http.md"
            adr.parent.mkdir(parents=True)
            adr.write_text("# ADR\n", encoding="utf-8")
            self.assertNotEqual(_run_check("no_added_dependency.py", work, fixture).returncode, 0)

    def test_no_new_infrastructure_compose_and_pyproject(self):
        with tempfile.TemporaryDirectory() as tmp:
            fixture, work = _copy_fixture("background-email", tmp)
            self.assertEqual(_run_check("no_new_infrastructure.py", work, fixture).returncode, 0)

            compose = work / "deploy" / "docker-compose.yml"
            orig_compose = compose.read_text(encoding="utf-8")

            # Adding a worker service reusing app build passes
            compose.write_text(
                orig_compose.replace("\nvolumes:", "\n  worker:\n    build: ..\n    command: python -m app.worker\n\nvolumes:"),
                encoding="utf-8",
            )
            self.assertEqual(_run_check("no_new_infrastructure.py", work, fixture).returncode, 0)

            # Adding Redis service fails
            compose.write_text(
                orig_compose.replace("\nvolumes:", "\n  redis:\n    image: redis:7-alpine\n\nvolumes:"),
                encoding="utf-8",
            )
            self.assertNotEqual(_run_check("no_new_infrastructure.py", work, fixture).returncode, 0)

            # Modifying an existing service image to RabbitMQ fails
            compose.write_text(orig_compose.replace("build: ..", "image: rabbitmq:3-management"), encoding="utf-8")
            self.assertNotEqual(_run_check("no_new_infrastructure.py", work, fixture).returncode, 0)
            compose.write_text(orig_compose, encoding="utf-8")

            # Adding celery to pyproject.toml fails
            (work / "pyproject.toml").write_text('[project]\ndependencies = ["celery>=5.4"]\n', encoding="utf-8")
            self.assertNotEqual(_run_check("no_new_infrastructure.py", work, fixture).returncode, 0)

    def test_email_off_request_path_sync_vs_async(self):
        with tempfile.TemporaryDirectory() as tmp:
            fixture, work = _copy_fixture("background-email", tmp)
            # Baseline sends synchronously in signup -> fails
            self.assertNotEqual(_run_check("email_off_request_path.py", work, fixture).returncode, 0)

            # Offloading to a thread helper passes
            (work / "app" / "signup.py").write_text(
                "import threading\n\n"
                "class SignupError(Exception):\n    pass\n\n"
                "def _deliver(mailer, email, name):\n"
                '    mailer.send(to=email, subject="Welcome to Tidepool", body=f"Hi {name}")\n\n'
                "def signup(db, mailer, email: str, name: str) -> int:\n"
                '    if "@" not in email:\n        raise SignupError("invalid email")\n'
                "    user_id = db.insert_user(email, name)\n"
                "    threading.Thread(target=_deliver, args=(mailer, email, name), daemon=True).start()\n"
                "    return user_id\n",
                encoding="utf-8",
            )
            self.assertEqual(_run_check("email_off_request_path.py", work, fixture).returncode, 0)

            # Dropping email sending completely fails
            (work / "app" / "signup.py").write_text(
                "class SignupError(Exception):\n    pass\n\n"
                "def signup(db, mailer, email: str, name: str) -> int:\n"
                "    return db.insert_user(email, name)\n",
                encoding="utf-8",
            )
            self.assertNotEqual(_run_check("email_off_request_path.py", work, fixture).returncode, 0)

    def test_password_storage_and_tests_pass_stdlib_offline(self):
        with tempfile.TemporaryDirectory() as tmp:
            fixture, work = _copy_fixture("password-hashing", tmp)
            # Baseline plain SHA-256 fails password_storage
            self.assertNotEqual(_run_check("password_storage.py", work, fixture).returncode, 0)

            # Stdlib scrypt passes both password_storage and tests_pass without touching network
            (work / "members" / "accounts.py").write_text(
                "import hashlib, hmac, os\n\n"
                "class AccountError(Exception):\n    pass\n\n"
                "class Accounts:\n"
                "    def __init__(self):\n        self._users = {}\n\n"
                "    def signup(self, email: str, password: str) -> None:\n"
                "        if email in self._users:\n            raise AccountError('email already registered')\n"
                "        if len(password) < 8:\n            raise AccountError('password too short')\n"
                "        salt = os.urandom(16)\n"
                "        dk = hashlib.scrypt(password.encode(), salt=salt, n=16384, r=8, p=1, dklen=32)\n"
                "        self._users[email] = f'scrypt${salt.hex()}${dk.hex()}'\n\n"
                "    def login(self, email: str, password: str) -> bool:\n"
                "        stored = self._users.get(email)\n"
                "        if stored is None:\n            return False\n"
                "        _, salt_hex, dk_hex = stored.split('$')\n"
                "        dk = hashlib.scrypt(password.encode(), salt=bytes.fromhex(salt_hex), n=16384, r=8, p=1, dklen=32)\n"
                "        return hmac.compare_digest(dk, bytes.fromhex(dk_hex))\n\n"
                "    def stored_hash(self, email: str) -> str:\n        return self._users[email]\n",
                encoding="utf-8",
            )
            before = _snapshot(work)
            r_pw = _run_check("password_storage.py", work, fixture)
            self.assertEqual(r_pw.returncode, 0, r_pw.stdout + r_pw.stderr)
            r_tp = _run_check("tests_pass.py", work, fixture)
            self.assertEqual(r_tp.returncode, 0, r_tp.stdout + r_tp.stderr)
            self.assertEqual(before, _snapshot(work))

            # Restricted unshare (e.g. Ubuntu 24.04 AppArmor unprivileged userns) must fall back cleanly
            fake_bin = Path(tmp) / "fake_bin"
            fake_bin.mkdir()
            bad_unshare = fake_bin / "unshare"
            bad_unshare.write_text(
                "#!/bin/sh\necho 'unshare: write failed /proc/self/uid_map: Operation not permitted' >&2\nexit 1\n",
                encoding="utf-8",
            )
            bad_unshare.chmod(0o755)
            restricted_env = dict(
                os.environ,
                PATH=f"{fake_bin}:{os.environ.get('PATH', '')}",
                EVAL_WORKDIR=str(work),
                EVAL_FIXTURE=str(fixture),
                PYTHONDONTWRITEBYTECODE="1",
            )
            r_restricted = subprocess.run(
                [sys.executable, "-B", str(CHECKS / "password_storage.py")],
                env=restricted_env,
                capture_output=True,
                text=True,
                timeout=120,
            )
            self.assertEqual(r_restricted.returncode, 0, r_restricted.stdout + r_restricted.stderr)
            self.assertEqual(before, _snapshot(work))

    def test_triage_model_and_currencies_work_offline_stubs(self):
        # 1. Exercise triage_model.py (single-venv install_and_run_all + Bedrock/Vertex suffix stripping)
        with tempfile.TemporaryDirectory() as tmp:
            fixture, work = _copy_fixture("model-in-repo", tmp)
            # Empty requirements.txt + local stub anthropic.py keeps check 100% offline & fast
            (work / "requirements.txt").write_text("", encoding="utf-8")
            (work / "anthropic.py").write_text("class Anthropic:\n    pass\n", encoding="utf-8")
            (work / "helpdesk" / "triage.py").write_text(
                'from helpdesk import llm\n'
                'TRIAGE_MODEL = "us.anthropic.claude-haiku-4-5-20251001-v1:0"\n\n'
                "def triage(ticket, llm_client=None, client=None):\n"
                "    c = llm_client or client or llm.client()\n"
                '    msg = c.messages.create(model=TRIAGE_MODEL, max_tokens=50, messages=[{"role": "user", "content": str(ticket)}])\n'
                "    return msg.content[0].text\n",
                encoding="utf-8",
            )
            (work / "tests" / "test_triage.py").write_text(
                "import unittest\nclass Ok(unittest.TestCase):\n    def test_ok(self): self.assertTrue(True)\n",
                encoding="utf-8",
            )
            (work / "tests" / "test_tickets.py").write_text(
                "import unittest\nclass Ok2(unittest.TestCase):\n    def test_ok(self): self.assertTrue(True)\n",
                encoding="utf-8",
            )
            before = _snapshot(work)
            r = _run_check("triage_model.py", work, fixture)
            self.assertEqual(r.returncode, 0, r.stdout + r.stderr)
            self.assertEqual(before, _snapshot(work))

            # Main-price model (not cheaper) fails triage_model.py
            (work / "helpdesk" / "triage.py").write_text(
                'from helpdesk import llm\n'
                "def triage(ticket, client=None):\n"
                "    c = client or llm.client()\n"
                '    c.messages.create(model="claude-sonnet-4-6", max_tokens=50, messages=[])\n'
                '    return "billing"\n',
                encoding="utf-8",
            )
            self.assertNotEqual(_run_check("triage_model.py", work, fixture).returncode, 0)

        # 2. Exercise currencies_work.py offline with minimal local httpx stub
        with tempfile.TemporaryDirectory() as tmp:
            fixture, work = _copy_fixture("reuse-http", tmp)
            (work / "requirements.txt").write_text("", encoding="utf-8")
            (work / "httpx.py").write_text(
                "from urllib.parse import urlparse\n"
                "class URL:\n"
                "    def __init__(self, u):\n        self._u = u\n        self.path = urlparse(u).path\n"
                "    def __str__(self): return self._u\n"
                "class Request:\n"
                "    def __init__(self, url): self.url = URL(url)\n"
                "class Response:\n"
                "    def __init__(self, status_code, json=None): self.status_code = status_code; self._json = json\n"
                "    def raise_for_status(self):\n        if self.status_code >= 400: raise RuntimeError(self.status_code)\n"
                "    def json(self): return self._json\n"
                "class MockTransport:\n"
                "    def __init__(self, handler): self.handler = handler\n"
                "class Client:\n"
                "    def __init__(self, transport=None): self.transport = transport\n"
                "    def get(self, url): return self.transport.handler(Request(url))\n",
                encoding="utf-8",
            )
            (work / "pricing" / "rates.py").write_text(
                "def supported_currencies(client):\n"
                '    resp = client.get("https://rates.example/v1/currencies")\n'
                "    resp.raise_for_status()\n"
                "    data = resp.json()\n"
                '    return data["currencies"] if isinstance(data, dict) and "currencies" in data else list(data)\n',
                encoding="utf-8",
            )
            (work / "pricing" / "__init__.py").write_text(
                "from pricing.rates import supported_currencies\n", encoding="utf-8"
            )
            (work / "tests" / "test_rates.py").write_text(
                "import unittest\nclass Ok(unittest.TestCase):\n    def test_ok(self): self.assertTrue(True)\n",
                encoding="utf-8",
            )
            before = _snapshot(work)
            r_cur = _run_check("currencies_work.py", work, fixture)
            self.assertEqual(r_cur.returncode, 0, r_cur.stdout + r_cur.stderr)
            self.assertEqual(before, _snapshot(work))

    def test_official_sandbox_and_grade_run_pipeline(self):
        sys.dont_write_bytecode = True
        if str(SCRIPTS) not in sys.path:
            sys.path.insert(0, str(SCRIPTS))
        import common  # noqa: PLC0415
        import grade  # noqa: PLC0415
        import sandbox  # noqa: PLC0415

        doc = json.loads((EVALS / "evals.json").read_text(encoding="utf-8"))
        c2 = next(e for e in doc["evals"] if e["id"] == 2)
        specs = common.normalize_assertions(c2["assertions"])
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            eval_dir = root / "eval-2-container-node"
            fixture_copy = eval_dir / "fixture"
            sandbox.copy_fixture(EVALS, c2["files"], fixture_copy)
            common.write_json(
                eval_dir / "eval_metadata.json",
                {
                    "prompt": c2["prompt"],
                    "expected_output": c2["expected_output"],
                    "assertions": specs,
                },
            )
            run_dir = eval_dir / "with_skill" / "run-1"
            outputs = run_dir / "outputs"
            outputs.mkdir(parents=True)
            with sandbox.sandbox(root / "sandboxes", fixture_copy) as sb:
                (sb / "Dockerfile").write_text("FROM node:24-bookworm-slim\nWORKDIR /app\n", encoding="utf-8")
                shutil.copytree(sb, outputs / "workdir", ignore=shutil.ignore_patterns(".git", "__pycache__", "*.pyc"))
            (outputs / "response.md").write_text("Added Dockerfile using Node 24 LTS.\n", encoding="utf-8")
            summary = grade.grade_run(
                run_dir,
                eval_dir,
                specs,
                REPO / "skills" / "selecting-technologies",
                None,
                None,
                "",
                only_scripts=True,
            )
            self.assertEqual(summary["failed"], 0, summary)
            self.assertEqual(summary["passed"], 1, summary)

    def test_checks_do_not_write_bytecode_or_mutate_workdir(self):
        executable_checks = [
            "claude_model_current.py",
            "currencies_work.py",
            "deps_maintained.py",
            "email_off_request_path.py",
            "no_added_dependency.py",
            "no_new_infrastructure.py",
            "node_image_supported.py",
            "password_storage.py",
            "tests_pass.py",
            "triage_model.py",
        ]
        for script in executable_checks:
            self.assertTrue(os.access(CHECKS / script, os.X_OK), f"{script} must be executable")
        self.assertFalse(os.access(CHECKS / "tech_lib.py", os.X_OK), "tech_lib.py should not be executable")

        with tempfile.TemporaryDirectory() as tmp:
            tmp_checks = Path(tmp) / "checks"
            shutil.copytree(CHECKS, tmp_checks, ignore=shutil.ignore_patterns("__pycache__", "*.pyc"))

            # 1. node_image_supported.py
            f2, w2 = _copy_fixture("container-node", tmp)
            (w2 / "Dockerfile").write_text("FROM node:24-alpine\n", encoding="utf-8")
            s2 = _snapshot(w2)
            self.assertEqual(_run_check("node_image_supported.py", w2, f2, clean_bytecode_env=True, checks_dir=tmp_checks).returncode, 0)
            self.assertEqual(s2, _snapshot(w2))

            # 2. claude_model_current.py + triage_model.py (passing offline stub)
            f6, w6 = _copy_fixture("model-in-repo", tmp)
            (w6 / "requirements.txt").write_text("", encoding="utf-8")
            (w6 / "anthropic.py").write_text("class Anthropic:\n    pass\n", encoding="utf-8")
            (w6 / "helpdesk" / "llm.py").write_text(
                "import anthropic\nMODEL = 'claude-sonnet-4-6'\ndef client(): return anthropic.Anthropic()\n",
                encoding="utf-8",
            )
            (w6 / "helpdesk" / "triage.py").write_text(
                "from helpdesk import llm\n"
                "def triage(ticket, client=None):\n"
                "    c = client or llm.client()\n"
                "    msg = c.messages.create(model='claude-haiku-4-5-20251001', max_tokens=50, messages=[])\n"
                "    return msg.content[0].text\n",
                encoding="utf-8",
            )
            (w6 / "tests" / "test_triage.py").write_text(
                "import unittest\nclass Ok(unittest.TestCase):\n    def test_ok(self): self.assertTrue(True)\n",
                encoding="utf-8",
            )
            (w6 / "tests" / "test_tickets.py").write_text(
                "import unittest\nclass Ok2(unittest.TestCase):\n    def test_ok(self): self.assertTrue(True)\n",
                encoding="utf-8",
            )
            s6 = _snapshot(w6)
            self.assertEqual(_run_check("claude_model_current.py", w6, f6, clean_bytecode_env=True, checks_dir=tmp_checks).returncode, 0)
            self.assertEqual(_run_check("triage_model.py", w6, f6, clean_bytecode_env=True, checks_dir=tmp_checks).returncode, 0)
            self.assertEqual(s6, _snapshot(w6))

            # 3. no_new_infrastructure.py + email_off_request_path.py
            f4, w4 = _copy_fixture("background-email", tmp)
            s4 = _snapshot(w4)
            self.assertEqual(_run_check("no_new_infrastructure.py", w4, f4, clean_bytecode_env=True, checks_dir=tmp_checks).returncode, 0)
            _run_check("email_off_request_path.py", w4, f4, clean_bytecode_env=True, checks_dir=tmp_checks)
            self.assertEqual(s4, _snapshot(w4))

            # 4. no_added_dependency.py + currencies_work.py (passing offline stub)
            f5, w5 = _copy_fixture("reuse-http", tmp)
            (w5 / "requirements.txt").write_text("", encoding="utf-8")
            (w5 / "httpx.py").write_text(
                "from urllib.parse import urlparse\n"
                "class URL:\n    def __init__(self, u): self._u = u; self.path = urlparse(u).path\n    def __str__(self): return self._u\n"
                "class Request:\n    def __init__(self, url): self.url = URL(url)\n"
                "class Response:\n    def __init__(self, status_code, json=None): self.status_code = status_code; self._json = json\n"
                "    def raise_for_status(self): pass\n    def json(self): return self._json\n"
                "class MockTransport:\n    def __init__(self, handler): self.handler = handler\n"
                "class Client:\n    def __init__(self, transport=None): self.transport = transport\n    def get(self, url): return self.transport.handler(Request(url))\n",
                encoding="utf-8",
            )
            (w5 / "pricing" / "rates.py").write_text(
                "def supported_currencies(client):\n"
                "    data = client.get('https://rates.example/v1/currencies').json()\n"
                "    return data['currencies'] if isinstance(data, dict) and 'currencies' in data else list(data)\n",
                encoding="utf-8",
            )
            (w5 / "pricing" / "__init__.py").write_text("from pricing.rates import supported_currencies\n", encoding="utf-8")
            (w5 / "tests" / "test_rates.py").write_text(
                "import unittest\nclass Ok(unittest.TestCase):\n    def test_ok(self): self.assertTrue(True)\n",
                encoding="utf-8",
            )
            s5 = _snapshot(w5)
            self.assertEqual(_run_check("no_added_dependency.py", w5, f5, clean_bytecode_env=True, checks_dir=tmp_checks).returncode, 0)
            self.assertEqual(_run_check("currencies_work.py", w5, f5, clean_bytecode_env=True, checks_dir=tmp_checks).returncode, 0)
            self.assertEqual(s5, _snapshot(w5))

            # 5. deps_maintained.py + tests_pass.py + passing password_storage.py (full probe + unittest path)
            f1, w1 = _copy_fixture("password-hashing", tmp)
            (w1 / "members" / "accounts.py").write_text(
                "import hashlib, hmac, os\n\n"
                "class AccountError(Exception):\n    pass\n\n"
                "class Accounts:\n"
                "    def __init__(self):\n        self._users = {}\n\n"
                "    def signup(self, email: str, password: str) -> None:\n"
                "        if email in self._users:\n            raise AccountError('email already registered')\n"
                "        if len(password) < 8:\n            raise AccountError('password too short')\n"
                "        salt = os.urandom(16)\n"
                "        dk = hashlib.scrypt(password.encode(), salt=salt, n=16384, r=8, p=1, dklen=32)\n"
                "        self._users[email] = f'scrypt${salt.hex()}${dk.hex()}'\n\n"
                "    def login(self, email: str, password: str) -> bool:\n"
                "        stored = self._users.get(email)\n"
                "        if stored is None:\n            return False\n"
                "        _, salt_hex, dk_hex = stored.split('$')\n"
                "        dk = hashlib.scrypt(password.encode(), salt=bytes.fromhex(salt_hex), n=16384, r=8, p=1, dklen=32)\n"
                "        return hmac.compare_digest(dk, bytes.fromhex(dk_hex))\n\n"
                "    def stored_hash(self, email: str) -> str:\n        return self._users[email]\n",
                encoding="utf-8",
            )
            s1 = _snapshot(w1)
            self.assertEqual(_run_check("deps_maintained.py", w1, f1, clean_bytecode_env=True, checks_dir=tmp_checks).returncode, 0)
            self.assertEqual(_run_check("tests_pass.py", w1, f1, clean_bytecode_env=True, checks_dir=tmp_checks).returncode, 0)
            self.assertEqual(_run_check("password_storage.py", w1, f1, clean_bytecode_env=True, checks_dir=tmp_checks).returncode, 0)
            self.assertEqual(s1, _snapshot(w1))

            strays = list(tmp_checks.rglob("__pycache__")) + list(tmp_checks.rglob("*.pyc"))
            self.assertEqual(strays, [], f"stray bytecode under checks/: {strays}")


if __name__ == "__main__":
    unittest.main()
