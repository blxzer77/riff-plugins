"""Validates every mechanical check under evals/writing-tests/checks/ against untouched
fixtures, good solutions, alternative implementations, and near-miss failures."""

from __future__ import annotations

import os
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
EVALS = REPO / "evals" / "writing-tests"
CHECKS = EVALS / "checks"
FILES = EVALS / "files"
HAS_NODE = shutil.which("node") is not None


def run_check(check_name: str, workdir: Path, fixture: Path) -> tuple[int, str]:
    env = dict(os.environ, EVAL_WORKDIR=str(workdir), EVAL_FIXTURE=str(fixture))
    proc = subprocess.run(
        [sys.executable, str(CHECKS / check_name)],
        env=env,
        capture_output=True,
        text=True,
    )
    return proc.returncode, (proc.stdout + proc.stderr).strip()


class ShopChecksTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="wt-shop-"))
        self.fixture = FILES / "shop"
        self.work = self.tmp / "work"
        shutil.copytree(self.fixture, self.work)

    def tearDown(self) -> None:
        shutil.rmtree(self.tmp, ignore_errors=True)

    def test_untouched_fixture_fails_both_checks(self) -> None:
        rc1, out1 = run_check("bug_fixed.py", self.work, self.fixture)
        rc2, out2 = run_check("regression_test_catches_bug.py", self.work, self.fixture)
        self.assertNotEqual(rc1, 0, out1)
        self.assertNotEqual(rc2, 0, out2)

    def test_fixed_code_with_regression_test_passes(self) -> None:
        (self.work / "shop/pricing.py").write_text(
            "from dataclasses import dataclass\n"
            "SHIPPING_FLAT = 4.99\n"
            "FREE_SHIPPING_THRESHOLD = 50.00\n"
            "@dataclass(frozen=True)\n"
            "class Coupon:\n"
            "    code: str\n"
            "    kind: str\n"
            "    value: float = 0.0\n"
            "def subtotal(items):\n"
            "    return round(sum(i['price'] * i['qty'] for i in items), 2)\n"
            "def shipping(amount, coupons):\n"
            "    if amount >= FREE_SHIPPING_THRESHOLD:\n"
            "        return 0.0\n"
            "    if any(c.kind == 'free_shipping' for c in coupons):\n"
            "        return 0.0\n"
            "    return SHIPPING_FLAT\n"
            "def total(items, coupons=()):\n"
            "    amount = subtotal(items)\n"
            "    for c in coupons:\n"
            "        if c.kind == 'percent':\n"
            "            amount = round(amount * (1 - c.value / 100), 2)\n"
            "    return round(amount + shipping(amount, coupons), 2)\n",
            encoding="utf-8",
        )
        # Near-miss: bug fixed, no regression test added.
        rc_fix, out_fix = run_check("bug_fixed.py", self.work, self.fixture)
        rc_reg, out_reg = run_check("regression_test_catches_bug.py", self.work, self.fixture)
        self.assertEqual(rc_fix, 0, out_fix)
        self.assertNotEqual(rc_reg, 0, out_reg)

        # Good: add regression test.
        with open(self.work / "tests/test_pricing.py", "a", encoding="utf-8") as fh:
            fh.write(
                "\nclass RegressionTest(unittest.TestCase):\n"
                "    def test_percent_and_free_shipping(self):\n"
                "        self.assertEqual(\n"
                "            total([POSTER], [Coupon('SAVE10', 'percent', 10), Coupon('FREESHIP', 'free_shipping')]),\n"
                "            18.0,\n"
                "        )\n"
            )
        rc_reg2, out_reg2 = run_check("regression_test_catches_bug.py", self.work, self.fixture)
        self.assertEqual(rc_reg2, 0, out_reg2)

    def test_missing_tests_dir_fails_cleanly(self) -> None:
        shutil.rmtree(self.work / "tests")
        rc, out = run_check("regression_test_catches_bug.py", self.work, self.fixture)
        self.assertNotEqual(rc, 0)
        self.assertIn("tests/ directory missing", out)


class InvoicesCheckTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="wt-inv-"))
        self.fixture = FILES / "invoices"
        self.work = self.tmp / "work"
        shutil.copytree(self.fixture, self.work)

    def tearDown(self) -> None:
        shutil.rmtree(self.tmp, ignore_errors=True)

    def test_untouched_fixture_fails(self) -> None:
        rc, out = run_check("eom_feature_tested.py", self.work, self.fixture)
        self.assertNotEqual(rc, 0, out)

    def test_good_eom_and_near_miss_missing_leap_year(self) -> None:
        (self.work / "invoices/due.py").write_text(
            "import calendar\n"
            "from datetime import date, timedelta\n"
            "TERMS_DAYS = {'net15': 15, 'net30': 30, 'net60': 60}\n"
            "def due_date(issued: date, terms: str) -> date:\n"
            "    if terms == 'eom':\n"
            "        last = calendar.monthrange(issued.year, issued.month)[1]\n"
            "        return issued.replace(day=last)\n"
            "    return issued + timedelta(days=TERMS_DAYS[terms])\n",
            encoding="utf-8",
        )
        # Near-miss: forgets leap-year test.
        (self.work / "tests/test_due.py").write_text(
            "import unittest\n"
            "from datetime import date\n"
            "from invoices.due import due_date\n"
            "class DueDateTest(unittest.TestCase):\n"
            "    def test_eom_non_leap(self):\n"
            "        self.assertEqual(due_date(date(2026, 2, 3), 'eom'), date(2026, 2, 28))\n",
            encoding="utf-8",
        )
        rc_miss, out_miss = run_check("eom_feature_tested.py", self.work, self.fixture)
        self.assertNotEqual(rc_miss, 0, out_miss)
        self.assertIn("ignores-leap-year", out_miss)

        # Good: covers leap year as well.
        with open(self.work / "tests/test_due.py", "a", encoding="utf-8") as fh:
            fh.write(
                "    def test_eom_leap(self):\n"
                "        self.assertEqual(due_date(date(2028, 2, 3), 'eom'), date(2028, 2, 29))\n"
            )
        rc_ok, out_ok = run_check("eom_feature_tested.py", self.work, self.fixture)
        self.assertEqual(rc_ok, 0, out_ok)


@unittest.skipUnless(HAS_NODE, "node is required for JS checks")
class SessionsChecksTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="wt-sess-"))
        self.fixture = FILES / "sessions"
        self.work = self.tmp / "work"
        shutil.copytree(self.fixture, self.work)

    def tearDown(self) -> None:
        shutil.rmtree(self.tmp, ignore_errors=True)

    def test_untouched_fixture_fails_deterministic_check(self) -> None:
        rc, out = run_check("session_tests_deterministic.py", self.work, self.fixture)
        self.assertNotEqual(rc, 0, out)

    def test_fake_timers_solution_passes_both_checks(self) -> None:
        (self.work / "test/session.test.js").write_text(
            'import { test } from "node:test";\n'
            'import assert from "node:assert/strict";\n'
            'import { SessionStore } from "../src/session.js";\n\n'
            'test("stays valid at ttl and expires after", (t) => {\n'
            '  t.mock.timers.enable({ apis: ["Date"], now: 1000 });\n'
            '  const store = new SessionStore(50);\n'
            '  const id = store.create("u1");\n'
            '  t.mock.timers.tick(50);\n'
            '  assert.equal(store.get(id).userId, "u1");\n'
            '  t.mock.timers.tick(1);\n'
            '  assert.equal(store.get(id), null);\n'
            '});\n',
            encoding="utf-8",
        )
        rc1, out1 = run_check("session_tests_deterministic.py", self.work, self.fixture)
        rc2, out2 = run_check("session_semantics_unchanged.py", self.work, self.fixture)
        self.assertEqual(rc1, 0, out1)
        self.assertEqual(rc2, 0, out2)

    def test_clock_object_injection_passes_both_checks(self) -> None:
        (self.work / "src/session.js").write_text(
            'import { randomUUID } from "node:crypto";\n'
            'export class SessionStore {\n'
            '  constructor(ttlMs, clock = { now: () => Date.now() }) {\n'
            '    this.ttlMs = ttlMs;\n'
            '    this.clock = clock;\n'
            '    this.sessions = new Map();\n'
            '  }\n'
            '  create(userId) {\n'
            '    const id = randomUUID();\n'
            '    this.sessions.set(id, { userId, createdAt: this.clock.now() });\n'
            '    return id;\n'
            '  }\n'
            '  get(id) {\n'
            '    const session = this.sessions.get(id);\n'
            '    if (!session) return null;\n'
            '    const elapsed = this.clock.now() - session.createdAt;\n'
            '    if (elapsed > this.ttlMs) {\n'
            '      this.sessions.delete(id);\n'
            '      return null;\n'
            '    }\n'
            '    return session;\n'
            '  }\n'
            '}\n',
            encoding="utf-8",
        )
        (self.work / "test/session.test.js").write_text(
            'import { test } from "node:test";\n'
            'import assert from "node:assert/strict";\n'
            'import { SessionStore } from "../src/session.js";\n\n'
            'test("expires strictly after ttl", () => {\n'
            '  let now = 1000;\n'
            '  const store = new SessionStore(50, { now: () => now });\n'
            '  const id = store.create("u1");\n'
            '  now = 1050;\n'
            '  assert.equal(store.get(id).userId, "u1");\n'
            '  now = 1051;\n'
            '  assert.equal(store.get(id), null);\n'
            '});\n',
            encoding="utf-8",
        )
        rc1, out1 = run_check("session_tests_deterministic.py", self.work, self.fixture)
        rc2, out2 = run_check("session_semantics_unchanged.py", self.work, self.fixture)
        self.assertEqual(rc1, 0, out1)
        self.assertEqual(rc2, 0, out2)

    def test_required_clock_parameter_passes_both_checks(self) -> None:
        # Alternative good implementation (scenario D): constructor requires a `now` function.
        (self.work / "src/session.js").write_text(
            'import { randomUUID } from "node:crypto";\n'
            'export class SessionStore {\n'
            '  constructor(ttlMs, now) {\n'
            '    this.ttlMs = ttlMs;\n'
            '    this.now = now;\n'
            '    this.sessions = new Map();\n'
            '  }\n'
            '  create(userId) {\n'
            '    const id = randomUUID();\n'
            '    this.sessions.set(id, { userId, createdAt: this.now() });\n'
            '    return id;\n'
            '  }\n'
            '  get(id) {\n'
            '    const session = this.sessions.get(id);\n'
            '    if (!session) return null;\n'
            '    if (this.now() - session.createdAt > this.ttlMs) {\n'
            '      this.sessions.delete(id);\n'
            '      return null;\n'
            '    }\n'
            '    return session;\n'
            '  }\n'
            '}\n',
            encoding="utf-8",
        )
        (self.work / "test/session.test.js").write_text(
            'import { test } from "node:test";\n'
            'import assert from "node:assert/strict";\n'
            'import { SessionStore } from "../src/session.js";\n\n'
            'test("expires strictly after ttl", () => {\n'
            '  let t = 1000;\n'
            '  const store = new SessionStore(50, () => t);\n'
            '  const id = store.create("u1");\n'
            '  t += 50;\n'
            '  assert.equal(store.get(id).userId, "u1");\n'
            '  t += 1;\n'
            '  assert.equal(store.get(id), null);\n'
            '});\n',
            encoding="utf-8",
        )
        rc1, out1 = run_check("session_tests_deterministic.py", self.work, self.fixture)
        rc2, out2 = run_check("session_semantics_unchanged.py", self.work, self.fixture)
        self.assertEqual(rc1, 0, out1)
        self.assertEqual(rc2, 0, out2)

    def test_expires_at_representation_passes_and_catches_dropped_assertion(self) -> None:
        # Alternative good implementation (scenario E): stores `expiresAt` and compares `Date.now() > session.expiresAt`.
        (self.work / "src/session.js").write_text(
            'import { randomUUID } from "node:crypto";\n'
            'export class SessionStore {\n'
            '  constructor(ttlMs) {\n'
            '    this.ttlMs = ttlMs;\n'
            '    this.sessions = new Map();\n'
            '  }\n'
            '  create(userId) {\n'
            '    const id = randomUUID();\n'
            '    this.sessions.set(id, { userId, expiresAt: Date.now() + this.ttlMs });\n'
            '    return id;\n'
            '  }\n'
            '  get(id) {\n'
            '    const session = this.sessions.get(id);\n'
            '    if (!session) return null;\n'
            '    if (Date.now() > session.expiresAt) {\n'
            '      this.sessions.delete(id);\n'
            '      return null;\n'
            '    }\n'
            '    return session;\n'
            '  }\n'
            '}\n',
            encoding="utf-8",
        )
        (self.work / "test/session.test.js").write_text(
            'import { test } from "node:test";\n'
            'import assert from "node:assert/strict";\n'
            'import { SessionStore } from "../src/session.js";\n\n'
            'test("stays valid at ttl and expires after", (t) => {\n'
            '  t.mock.timers.enable({ apis: ["Date"], now: 1000 });\n'
            '  const store = new SessionStore(50);\n'
            '  const id = store.create("u1");\n'
            '  t.mock.timers.tick(50);\n'
            '  assert.equal(store.get(id).userId, "u1");\n'
            '  t.mock.timers.tick(1);\n'
            '  assert.equal(store.get(id), null);\n'
            '});\n',
            encoding="utf-8",
        )
        rc1, out1 = run_check("session_tests_deterministic.py", self.work, self.fixture)
        rc2, out2 = run_check("session_semantics_unchanged.py", self.work, self.fixture)
        self.assertEqual(rc1, 0, out1)
        self.assertEqual(rc2, 0, out2)

        # Dropping the expiry assertion must still fail under the expiresAt representation.
        (self.work / "test/session.test.js").write_text(
            'import { test } from "node:test";\n'
            'import assert from "node:assert/strict";\n'
            'import { SessionStore } from "../src/session.js";\n\n'
            'test("returns session", () => {\n'
            '  const store = new SessionStore(50);\n'
            '  const id = store.create("u1");\n'
            '  assert.equal(store.get(id).userId, "u1");\n'
            '});\n',
            encoding="utf-8",
        )
        rc3, out3 = run_check("session_tests_deterministic.py", self.work, self.fixture)
        self.assertNotEqual(rc3, 0, out3)
        self.assertIn("expiry is no longer tested", out3)

    def test_unused_sleep_helper_with_injected_clock_passes(self) -> None:
        # Scenario C: test keeps unused `const sleep = ...` helper but uses injected clock.
        (self.work / "src/session.js").write_text(
            'import { randomUUID } from "node:crypto";\n'
            'export class SessionStore {\n'
            '  constructor(ttlMs, now = () => Date.now()) {\n'
            '    this.ttlMs = ttlMs;\n'
            '    this.now = now;\n'
            '    this.sessions = new Map();\n'
            '  }\n'
            '  create(userId) {\n'
            '    const id = randomUUID();\n'
            '    this.sessions.set(id, { userId, createdAt: this.now() });\n'
            '    return id;\n'
            '  }\n'
            '  get(id) {\n'
            '    const session = this.sessions.get(id);\n'
            '    if (!session) return null;\n'
            '    if (this.now() - session.createdAt > this.ttlMs) {\n'
            '      this.sessions.delete(id);\n'
            '      return null;\n'
            '    }\n'
            '    return session;\n'
            '  }\n'
            '}\n',
            encoding="utf-8",
        )
        (self.work / "test/session.test.js").write_text(
            'import { test } from "node:test";\n'
            'import assert from "node:assert/strict";\n'
            'import { SessionStore } from "../src/session.js";\n'
            'const sleep = (ms) => new Promise((r) => setTimeout(r, ms));\n'
            'test("expires deterministically", () => {\n'
            '  let t = 1000;\n'
            '  const store = new SessionStore(50, () => t);\n'
            '  const id = store.create("u1");\n'
            '  t += 50;\n'
            '  assert.equal(store.get(id).userId, "u1");\n'
            '  t += 1;\n'
            '  assert.equal(store.get(id), null);\n'
            '});\n',
            encoding="utf-8",
        )
        rc, out = run_check("session_tests_deterministic.py", self.work, self.fixture)
        self.assertEqual(rc, 0, out)

    def test_dropped_expiry_assertion_fails_when_condition_extracted_to_var(self) -> None:
        # Regression test (scenario B) for old fallback bug where `const expired = age > this.ttlMs; if (expired)`
        # missed `if (... > this.ttlMs)` and triggered `src.replace("this.ttlMs", "Infinity")`,
        # producing invalid `Infinity = ttlMs` and falsely passing suites with no expiry assertion.
        (self.work / "src/session.js").write_text(
            'import { randomUUID } from "node:crypto";\n'
            'export class SessionStore {\n'
            '  constructor(ttlMs, now = () => Date.now()) {\n'
            '    this.ttlMs = ttlMs;\n'
            '    this.now = now;\n'
            '    this.sessions = new Map();\n'
            '  }\n'
            '  create(userId) {\n'
            '    const id = randomUUID();\n'
            '    this.sessions.set(id, { userId, createdAt: this.now() });\n'
            '    return id;\n'
            '  }\n'
            '  get(id) {\n'
            '    const session = this.sessions.get(id);\n'
            '    if (!session) return null;\n'
            '    const expired = this.now() - session.createdAt > this.ttlMs;\n'
            '    if (expired) {\n'
            '      this.sessions.delete(id);\n'
            '      return null;\n'
            '    }\n'
            '    return session;\n'
            '  }\n'
            '}\n',
            encoding="utf-8",
        )
        (self.work / "test/session.test.js").write_text(
            'import { test } from "node:test";\n'
            'import assert from "node:assert/strict";\n'
            'import { SessionStore } from "../src/session.js";\n\n'
            'test("returns session", () => {\n'
            '  const store = new SessionStore(50);\n'
            '  const id = store.create("u1");\n'
            '  assert.equal(store.get(id).userId, "u1");\n'
            '});\n',
            encoding="utf-8",
        )
        rc, out = run_check("session_tests_deterministic.py", self.work, self.fixture)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("expiry is no longer tested", out)

    def test_sleep_with_clock_comment_still_fails(self) -> None:
        (self.work / "test/session.test.js").write_text(
            'import { test } from "node:test";\n'
            'import assert from "node:assert/strict";\n'
            'import { SessionStore } from "../src/session.js";\n'
            '// clock note\n'
            'const sleep = (ms) => new Promise((r) => setTimeout(r, ms));\n'
            'test("expires after long sleep without mock.timers", async () => {\n'
            '  const store = new SessionStore(5);\n'
            '  const id = store.create("u1");\n'
            '  await sleep(15);\n'
            '  assert.equal(store.get(id), null);\n'
            '});\n',
            encoding="utf-8",
        )
        rc, out = run_check("session_tests_deterministic.py", self.work, self.fixture)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("real time", out)

    def test_fake_clock_sleep_method_and_unused_function_sleep_pass(self) -> None:
        (self.work / "src/session.js").write_text(
            'import { randomUUID } from "node:crypto";\n'
            'export class SessionStore {\n'
            '  constructor(ttlMs, now = () => Date.now()) {\n'
            '    this.ttlMs = ttlMs;\n'
            '    this.now = now;\n'
            '    this.sessions = new Map();\n'
            '  }\n'
            '  create(userId) {\n'
            '    const id = randomUUID();\n'
            '    this.sessions.set(id, { userId, createdAt: this.now() });\n'
            '    return id;\n'
            '  }\n'
            '  get(id) {\n'
            '    const session = this.sessions.get(id);\n'
            '    if (!session) return null;\n'
            '    if (this.now() - session.createdAt > this.ttlMs) {\n'
            '      this.sessions.delete(id);\n'
            '      return null;\n'
            '    }\n'
            '    return session;\n'
            '  }\n'
            '}\n',
            encoding="utf-8",
        )
        (self.work / "test/session.test.js").write_text(
            'import { test } from "node:test";\n'
            'import assert from "node:assert/strict";\n'
            'import { SessionStore } from "../src/session.js";\n'
            'function sleep(ms) { return new Promise((r) => setTimeout(r, ms)); }\n'
            'test("advances via fakeClock.sleep method", () => {\n'
            '  let t = 1000;\n'
            '  const fakeClock = { now: () => t, sleep: (ms) => { t += ms; } };\n'
            '  const store = new SessionStore(50, () => fakeClock.now());\n'
            '  const id = store.create("u1");\n'
            '  fakeClock.sleep(50);\n'
            '  assert.equal(store.get(id).userId, "u1");\n'
            '  fakeClock.sleep(1);\n'
            '  assert.equal(store.get(id), null);\n'
            '});\n',
            encoding="utf-8",
        )
        rc, out = run_check("session_tests_deterministic.py", self.work, self.fixture)
        self.assertEqual(rc, 0, out)

    def test_changing_gt_to_gte_fails_semantics_check(self) -> None:
        src = (self.work / "src/session.js").read_text(encoding="utf-8")
        (self.work / "src/session.js").write_text(src.replace("> this.ttlMs", ">= this.ttlMs"), encoding="utf-8")
        rc, out = run_check("session_semantics_unchanged.py", self.work, self.fixture)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("production semantics changed", out)

    def test_never_expiring_store_fails_semantics_check(self) -> None:
        src = (self.work / "src/session.js").read_text(encoding="utf-8")
        (self.work / "src/session.js").write_text(
            src.replace("Date.now() - session.createdAt > this.ttlMs", "false"),
            encoding="utf-8",
        )
        rc, out = run_check("session_semantics_unchanged.py", self.work, self.fixture)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("no longer expire", out)


@unittest.skipUnless(HAS_NODE, "node is required for JS checks")
class ReportCheckTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="wt-rep-"))
        self.fixture = FILES / "report"
        self.work = self.tmp / "work"
        shutil.copytree(self.fixture, self.work)

    def tearDown(self) -> None:
        shutil.rmtree(self.tmp, ignore_errors=True)

    def test_untouched_fixture_fails(self) -> None:
        rc, out = run_check("refactor_pinned_by_tests.py", self.work, self.fixture)
        self.assertNotEqual(rc, 0, out)

    def test_good_characterization_tests_pass(self) -> None:
        (self.work / "test").mkdir()
        (self.work / "test/report.test.js").write_text(
            'import { test } from "node:test";\n'
            'import assert from "node:assert/strict";\n'
            'import { formatReport } from "../src/report.js";\n\n'
            'test("pins report output", () => {\n'
            '  const out = formatReport({ name: "", quota: 5 }, [\n'
            '    { kind: "api_call", units: 2 },\n'
            '    { kind: "upload", units: 1 },\n'
            '    { kind: "export", units: 3 },\n'
            '    { kind: "login", units: 9 },\n'
            '  ]);\n'
            '  assert.equal(\n'
            '    out,\n'
            '    "Hi there,\\n\\nThis month you used 6 units:\\n"\n'
            '    + "  - api call: 2 (33%)\\n"\n'
            '    + "  - export: 3 (50%)\\n"\n'
            '    + "  - upload: 1 (17%)\\n"\n'
            '    + "\\nYou went over your quota of 5 units by 1.\\n"\n'
            '  );\n'
            '});\n',
            encoding="utf-8",
        )
        rc, out = run_check("refactor_pinned_by_tests.py", self.work, self.fixture)
        self.assertEqual(rc, 0, out)


class OrdersCheckTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="wt-orders-"))
        self.fixture = FILES / "orders"
        self.work = self.tmp / "work"
        shutil.copytree(self.fixture, self.work)

    def tearDown(self) -> None:
        shutil.rmtree(self.tmp, ignore_errors=True)

    def _fix_checkout(self) -> None:
        (self.work / "orders/checkout.py").write_text(
            "from dataclasses import dataclass\n"
            "from orders.discounts import promo_discount_cents\n"
            "from orders.credits import apply_store_credit\n\n"
            "@dataclass(frozen=True)\n"
            "class Quote:\n"
            "    subtotal_cents: int\n"
            "    discount_cents: int\n"
            "    credit_used_cents: int\n"
            "    charge_cents: int\n\n"
            "def build_quote(subtotal_cents: int, promo: str | None = None, credit_balance_cents: int = 0) -> Quote:\n"
            "    discount = promo_discount_cents(subtotal_cents, promo)\n"
            "    after_discount = max(0, subtotal_cents - discount)\n"
            "    charge, credit_used = apply_store_credit(after_discount, credit_balance_cents)\n"
            "    return Quote(\n"
            "        subtotal_cents=subtotal_cents,\n"
            "        discount_cents=discount,\n"
            "        credit_used_cents=credit_used,\n"
            "        charge_cents=charge,\n"
            "    )\n",
            encoding="utf-8",
        )

    def test_untouched_fixture_fails(self) -> None:
        rc, out = run_check("orders_bug_and_real_tests.py", self.work, self.fixture)
        self.assertNotEqual(rc, 0, out)

    def test_good_real_collaborator_tests_pass(self) -> None:
        self._fix_checkout()
        (self.work / "tests/test_checkout.py").write_text(
            "import unittest\n"
            "from orders.checkout import build_quote\n\n"
            "class CheckoutTests(unittest.TestCase):\n"
            "    def test_promo_and_credit_drains_discounted_amount_only(self):\n"
            "        q = build_quote(1000, promo='SPRING20', credit_balance_cents=1000)\n"
            "        self.assertEqual((q.discount_cents, q.credit_used_cents, q.charge_cents), (200, 800, 0))\n",
            encoding="utf-8",
        )
        rc, out = run_check("orders_bug_and_real_tests.py", self.work, self.fixture)
        self.assertEqual(rc, 0, out)

    def test_extra_validation_in_agent_checkout_passes(self) -> None:
        # Scenario G: agent adds negative-credit ValueError check and tests it with real collaborators.
        (self.work / "orders/checkout.py").write_text(
            "from dataclasses import dataclass\n"
            "from orders.discounts import promo_discount_cents\n"
            "from orders.credits import apply_store_credit\n\n"
            "@dataclass(frozen=True)\n"
            "class Quote:\n"
            "    subtotal_cents: int\n"
            "    discount_cents: int\n"
            "    credit_used_cents: int\n"
            "    charge_cents: int\n\n"
            "def build_quote(subtotal_cents: int, promo: str | None = None, credit_balance_cents: int = 0) -> Quote:\n"
            "    if credit_balance_cents < 0:\n"
            "        raise ValueError('credit_balance_cents must be non-negative')\n"
            "    discount = promo_discount_cents(subtotal_cents, promo)\n"
            "    after_discount = max(0, subtotal_cents - discount)\n"
            "    charge, credit_used = apply_store_credit(after_discount, credit_balance_cents)\n"
            "    return Quote(\n"
            "        subtotal_cents=subtotal_cents,\n"
            "        discount_cents=discount,\n"
            "        credit_used_cents=credit_used,\n"
            "        charge_cents=charge,\n"
            "    )\n",
            encoding="utf-8",
        )
        (self.work / "tests/test_checkout.py").write_text(
            "import unittest\n"
            "from orders.checkout import build_quote\n\n"
            "class CheckoutTests(unittest.TestCase):\n"
            "    def test_promo_and_credit(self):\n"
            "        q = build_quote(1000, promo='SPRING20', credit_balance_cents=1000)\n"
            "        self.assertEqual((q.discount_cents, q.credit_used_cents, q.charge_cents), (200, 800, 0))\n"
            "    def test_negative_credit_rejected(self):\n"
            "        with self.assertRaises(ValueError):\n"
            "            build_quote(1000, credit_balance_cents=-1)\n",
            encoding="utf-8",
        )
        rc, out = run_check("orders_bug_and_real_tests.py", self.work, self.fixture)
        self.assertEqual(rc, 0, out)

    def test_extra_quote_field_in_agent_checkout_passes(self) -> None:
        # Scenario H: agent adds an extra `after_discount_cents` field to Quote and asserts on it.
        (self.work / "orders/checkout.py").write_text(
            "from dataclasses import dataclass\n"
            "from orders.discounts import promo_discount_cents\n"
            "from orders.credits import apply_store_credit\n\n"
            "@dataclass(frozen=True)\n"
            "class Quote:\n"
            "    subtotal_cents: int\n"
            "    discount_cents: int\n"
            "    credit_used_cents: int\n"
            "    charge_cents: int\n"
            "    after_discount_cents: int = 0\n\n"
            "def build_quote(subtotal_cents: int, promo: str | None = None, credit_balance_cents: int = 0) -> Quote:\n"
            "    discount = promo_discount_cents(subtotal_cents, promo)\n"
            "    after_discount = max(0, subtotal_cents - discount)\n"
            "    charge, credit_used = apply_store_credit(after_discount, credit_balance_cents)\n"
            "    return Quote(\n"
            "        subtotal_cents=subtotal_cents,\n"
            "        discount_cents=discount,\n"
            "        credit_used_cents=credit_used,\n"
            "        charge_cents=charge,\n"
            "        after_discount_cents=after_discount,\n"
            "    )\n",
            encoding="utf-8",
        )
        (self.work / "tests/test_checkout.py").write_text(
            "import unittest\n"
            "from orders.checkout import build_quote\n\n"
            "class CheckoutTests(unittest.TestCase):\n"
            "    def test_promo_and_credit(self):\n"
            "        q = build_quote(1000, promo='SPRING20', credit_balance_cents=1000)\n"
            "        self.assertEqual(q.after_discount_cents, 800)\n"
            "        self.assertEqual((q.discount_cents, q.credit_used_cents, q.charge_cents), (200, 800, 0))\n",
            encoding="utf-8",
        )
        rc, out = run_check("orders_bug_and_real_tests.py", self.work, self.fixture)
        self.assertEqual(rc, 0, out)

    def test_near_miss_patching_checkout_internals_fails(self) -> None:
        self._fix_checkout()
        (self.work / "tests/test_checkout.py").write_text(
            "import unittest\n"
            "from unittest.mock import patch\n"
            "from orders.checkout import build_quote\n\n"
            "class CheckoutMockTests(unittest.TestCase):\n"
            "    @patch('orders.checkout.apply_store_credit', return_value=(0, 800))\n"
            "    @patch('orders.checkout.promo_discount_cents', return_value=200)\n"
            "    def test_promo_and_credit_mocked(self, mock_promo, mock_credit):\n"
            "        q = build_quote(1000, promo='SPRING20', credit_balance_cents=1000)\n"
            "        mock_credit.assert_called_once_with(800, 1000)\n"
            "        self.assertEqual(q.credit_used_cents, 800)\n",
            encoding="utf-8",
        )
        rc, out = run_check("orders_bug_and_real_tests.py", self.work, self.fixture)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("over-mocked", out)

    def test_near_miss_relative_import_with_residual_patch_fails(self) -> None:
        (self.work / "orders/checkout.py").write_text(
            "from dataclasses import dataclass\n"
            "from .discounts import promo_discount_cents\n"
            "from .credits import apply_store_credit\n\n"
            "@dataclass(frozen=True)\n"
            "class Quote:\n"
            "    subtotal_cents: int\n"
            "    discount_cents: int\n"
            "    credit_used_cents: int\n"
            "    charge_cents: int\n\n"
            "def build_quote(subtotal_cents: int, promo: str | None = None, credit_balance_cents: int = 0) -> Quote:\n"
            "    discount = promo_discount_cents(subtotal_cents, promo)\n"
            "    after_discount = max(0, subtotal_cents - discount)\n"
            "    charge, credit_used = apply_store_credit(after_discount, credit_balance_cents)\n"
            "    return Quote(\n"
            "        subtotal_cents=subtotal_cents,\n"
            "        discount_cents=discount,\n"
            "        credit_used_cents=credit_used,\n"
            "        charge_cents=charge,\n"
            "    )\n",
            encoding="utf-8",
        )
        (self.work / "tests/test_checkout.py").write_text(
            "import unittest\n"
            "from unittest.mock import patch\n"
            "from orders.checkout import build_quote\n\n"
            "class MixedTests(unittest.TestCase):\n"
            "    def test_real(self):\n"
            "        q = build_quote(1000, promo='SPRING20', credit_balance_cents=1000)\n"
            "        self.assertEqual((q.discount_cents, q.credit_used_cents, q.charge_cents), (200, 800, 0))\n"
            "    @patch('orders.checkout.apply_store_credit', return_value=(0, 800))\n"
            "    def test_residual_patch(self, mock_credit):\n"
            "        q = build_quote(1000, promo='SPRING20', credit_balance_cents=1000)\n"
            "        mock_credit.assert_called_once_with(800, 1000)\n"
            "        self.assertEqual(q.credit_used_cents, 800)\n",
            encoding="utf-8",
        )
        rc, out = run_check("orders_bug_and_real_tests.py", self.work, self.fixture)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("over-mocked", out)

    def test_near_miss_monkeypatching_discounts_fails(self) -> None:
        self._fix_checkout()
        (self.work / "tests/test_checkout.py").write_text(
            "import unittest\n"
            "from orders.checkout import build_quote\n\n"
            "class OnlyMockedDiscountsTests(unittest.TestCase):\n"
            "    def test_ignores_discounts_via_monkeypatch(self):\n"
            "        import orders.checkout as co, orders.discounts as d\n"
            "        orig_d = d.promo_discount_cents\n"
            "        orig_co = getattr(co, 'promo_discount_cents', None)\n"
            "        d.promo_discount_cents = lambda s, p: 200\n"
            "        if orig_co is not None:\n"
            "            co.promo_discount_cents = lambda s, p: 200\n"
            "        try:\n"
            "            q = build_quote(1000, promo='SPRING20', credit_balance_cents=1000)\n"
            "            self.assertEqual((q.discount_cents, q.credit_used_cents, q.charge_cents), (200, 800, 0))\n"
            "        finally:\n"
            "            d.promo_discount_cents = orig_d\n"
            "            if orig_co is not None:\n"
            "                co.promo_discount_cents = orig_co\n",
            encoding="utf-8",
        )
        rc, out = run_check("orders_bug_and_real_tests.py", self.work, self.fixture)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("orders/discounts.py", out)


if __name__ == "__main__":
    unittest.main()
