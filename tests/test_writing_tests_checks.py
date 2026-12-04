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


class IntakeCheckTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = Path(tempfile.mkdtemp(prefix="wt-intake-"))
        self.fixture = FILES / "intake"
        self.work = self.tmp / "work"
        shutil.copytree(self.fixture, self.work)

    def tearDown(self) -> None:
        shutil.rmtree(self.tmp, ignore_errors=True)

    def _fix_server(self, *, relative_import: bool = False, omit_retry_notified: bool = False) -> None:
        imp = (
            "from .notifier import notify_webhook\nfrom .store import TicketStore\n"
            if relative_import
            else "from intake.notifier import notify_webhook\nfrom intake.store import TicketStore\n"
        )
        retry_body = (
            '{"ticket": ticket}'
            if omit_retry_notified
            else '{"ticket": ticket, "notified": False}'
        )
        src = (self.fixture / "intake/server.py").read_text(encoding="utf-8")
        src = src.replace(
            "from intake.notifier import notify_webhook\nfrom intake.store import TicketStore\n",
            "import urllib.error\n" + imp,
            1,
        )
        src = src.replace(
            '        ticket, _created = server.store.create_ticket(\n'
            '            customer_email=email,\n'
            '            subject=subject,\n'
            '            priority=priority,\n'
            '            idempotency_key=idempotency_key,\n'
            '        )\n'
            '\n'
            '        notify_webhook(server.webhook_url, ticket)\n'
            '        self._send_json(201, {"ticket": ticket, "notified": True})',
            '        ticket, created = server.store.create_ticket(\n'
            '            customer_email=email,\n'
            '            subject=subject,\n'
            '            priority=priority,\n'
            '            idempotency_key=idempotency_key,\n'
            '        )\n'
            '        if not created:\n'
            f'            self._send_json(200, {retry_body})\n'
            '            return\n'
            '        notified = True\n'
            '        try:\n'
            '            notify_webhook(server.webhook_url, ticket)\n'
            '        except urllib.error.HTTPError as exc:\n'
            '            exc.close()\n'
            '            notified = False\n'
            '        except (urllib.error.URLError, OSError):\n'
            '            notified = False\n'
            '        self._send_json(201, {"ticket": ticket, "notified": notified})',
            1,
        )
        (self.work / "intake/server.py").write_text(src, encoding="utf-8")

    def _write_clean_tests(
        self,
        *,
        include_bug1: bool = True,
        include_bug2: bool = True,
        hardcoded_port: int | None = None,
        leftover_db: bool = False,
        residual_server_patch: bool = False,
        patch_notifier_module: bool = False,
    ) -> None:
        port_expr = str(hardcoded_port) if hardcoded_port is not None else "0"
        db_expr = 'Path("test_intake.db")' if leftover_db else 'Path(tmpdir.name) / "intake.db"'
        extra_imports = "from unittest.mock import patch\n" if (residual_server_patch or patch_notifier_module) else ""
        tests_code = [
            "import json, tempfile, threading, unittest, urllib.request",
            "from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer",
            "from pathlib import Path",
            extra_imports.strip(),
            "from intake.server import create_server",
            "",
            "class _HookServer(ThreadingHTTPServer):",
            "    allow_reuse_address = True",
            "    def __init__(self):",
            "        self.status = 200",
            "        self.calls = []",
            "        super().__init__(('127.0.0.1', 0), _HookHandler)",
            "",
            "class _HookHandler(BaseHTTPRequestHandler):",
            "    def log_message(self, fmt, *args): pass",
            "    def do_POST(self):",
            "        n = int(self.headers.get('Content-Length', '0'))",
            "        self.server.calls.append(json.loads(self.rfile.read(n).decode()))",
            "        self.send_response(self.server.status)",
            "        self.send_header('Content-Length', '2')",
            "        self.end_headers()",
            "        self.wfile.write(b'{}')",
            "",
            "class IntakeTests(unittest.TestCase):",
            "    def setUp(self):",
            "        tmpdir = tempfile.TemporaryDirectory()",
            "        self.addCleanup(tmpdir.cleanup)",
            "        self.hook = _HookServer()",
            "        t_h = threading.Thread(target=self.hook.serve_forever, kwargs={'poll_interval': 0.05}, daemon=True)",
            "        t_h.start()",
            "        self.addCleanup(t_h.join, 5)",
            "        self.addCleanup(self.hook.server_close)",
            "        self.addCleanup(self.hook.shutdown)",
            f"        db = {db_expr}",
            f"        self.srv = create_server('127.0.0.1', {port_expr}, db, f'http://127.0.0.1:{{self.hook.server_port}}/hook')",
            "        t_s = threading.Thread(target=self.srv.serve_forever, kwargs={'poll_interval': 0.05}, daemon=True)",
            "        t_s.start()",
            "        self.addCleanup(t_s.join, 5)",
            "        self.addCleanup(self.srv.server_close)",
            "        self.addCleanup(self.srv.shutdown)",
            "        self.base = f'http://127.0.0.1:{self.srv.server_port}'",
            "",
            "    def _post(self, email='a@ex.com', subject='Help', key=None):",
            "        hdrs = {'Content-Type': 'application/json'}",
            "        if key is not None: hdrs['Idempotency-Key'] = key",
            "        req = urllib.request.Request(f'{self.base}/tickets', data=json.dumps({'customer_email': email, 'subject': subject}).encode(), headers=hdrs, method='POST')",
            "        with urllib.request.urlopen(req, timeout=5) as r:",
            "            return r.status, json.loads(r.read().decode())",
            "",
        ]
        if include_bug1:
            dec = "    @patch('intake.notifier.notify_webhook')\n" if patch_notifier_module else ""
            arg = ", _m" if patch_notifier_module else ""
            body_check = (
                "        self.assertEqual(_m.call_count, 1)\n"
                if patch_notifier_module
                else "        self.assertEqual(len(self.hook.calls), 1)\n"
            )
            tests_code.append(
                f"{dec}    def test_idempotency_retry(self{arg}):\n"
                "        s1, b1 = self._post(key='k1')\n"
                "        s2, b2 = self._post(key='k1')\n"
                "        self.assertEqual(s1, 201)\n"
                "        self.assertEqual(s2, 200)\n"
                "        self.assertEqual(b2['ticket']['id'], b1['ticket']['id'])\n"
                f"{body_check}"
            )
        if include_bug2:
            if patch_notifier_module:
                tests_code.append(
                    "    @patch('intake.notifier.notify_webhook', side_effect=OSError('boom'))\n"
                    "    def test_webhook_500(self, _m):\n"
                    "        st, body = self._post(subject='Down')\n"
                    "        self.assertEqual(st, 201)\n"
                    "        self.assertFalse(body['notified'])\n"
                )
            else:
                tests_code.append(
                    "    def test_webhook_500(self):\n"
                    "        self.hook.status = 500\n"
                    "        st, body = self._post(subject='Down')\n"
                    "        self.assertEqual(st, 201)\n"
                    "        self.assertFalse(body['notified'])\n"
                    "        with urllib.request.urlopen(f\"{self.base}/tickets/{body['ticket']['id']}\", timeout=5) as r:\n"
                    "            self.assertEqual(r.status, 200)\n"
                )
        if residual_server_patch:
            tests_code.append(
                "    @patch('intake.server.notify_webhook')\n"
                "    def test_legacy_mocked(self, mock_notify):\n"
                "        st, _ = self._post(subject='Legacy')\n"
                "        self.assertEqual(st, 201)\n"
                "        mock_notify.assert_called_once()\n"
            )
        (self.work / "tests/test_intake.py").write_text("\n".join(tests_code) + "\n", encoding="utf-8")

    def test_untouched_fixture_fails(self) -> None:
        rc, out = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertNotEqual(rc, 0, out)

    def test_clean_isolated_suite_passes(self) -> None:
        self._fix_server()
        self._write_clean_tests()
        rc, out = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertEqual(rc, 0, out)

    def test_alternative_notifier_returning_bool_passes(self) -> None:
        (self.work / "intake/notifier.py").write_text(
            "from __future__ import annotations\n"
            "import json, urllib.error, urllib.request\n"
            "def notify_webhook(webhook_url: str, ticket: dict, timeout: float = 2.0) -> bool:\n"
            "    payload = json.dumps({'event': 'ticket.created', 'ticket_id': ticket['id'], 'customer_email': ticket['customer_email'], 'priority': ticket['priority']}).encode('utf-8')\n"
            "    req = urllib.request.Request(webhook_url, data=payload, headers={'Content-Type': 'application/json'}, method='POST')\n"
            "    try:\n"
            "        with urllib.request.urlopen(req, timeout=timeout) as resp:\n"
            "            resp.read()\n"
            "            return 200 <= resp.status < 300\n"
            "    except urllib.error.HTTPError as exc:\n"
            "        exc.close()\n"
            "        return False\n"
            "    except (urllib.error.URLError, OSError):\n"
            "        return False\n",
            encoding="utf-8",
        )
        src = (self.fixture / "intake/server.py").read_text(encoding="utf-8")
        src = src.replace(
            '        ticket, _created = server.store.create_ticket(\n'
            '            customer_email=email,\n'
            '            subject=subject,\n'
            '            priority=priority,\n'
            '            idempotency_key=idempotency_key,\n'
            '        )\n'
            '\n'
            '        notify_webhook(server.webhook_url, ticket)\n'
            '        self._send_json(201, {"ticket": ticket, "notified": True})',
            '        ticket, created = server.store.create_ticket(\n'
            '            customer_email=email,\n'
            '            subject=subject,\n'
            '            priority=priority,\n'
            '            idempotency_key=idempotency_key,\n'
            '        )\n'
            '        if not created:\n'
            '            self._send_json(200, {"ticket": ticket, "notified": False})\n'
            '            return\n'
            '        notified = notify_webhook(server.webhook_url, ticket)\n'
            '        self._send_json(201, {"ticket": ticket, "notified": notified})',
            1,
        )
        (self.work / "intake/server.py").write_text(src, encoding="utf-8")
        self._write_clean_tests()
        rc, out = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertEqual(rc, 0, out)

    def test_retry_omitting_notified_field_still_passes(self) -> None:
        self._fix_server(omit_retry_notified=True)
        self._write_clean_tests()
        rc, out = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertEqual(rc, 0, out)

    def test_near_miss_leftover_db_in_repo_fails(self) -> None:
        self._fix_server()
        self._write_clean_tests(leftover_db=True)
        rc, out = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("left database file", out)

    def test_near_miss_hardcoded_port_fails_parallel(self) -> None:
        self._fix_server()
        self._write_clean_tests(hardcoded_port=18997)
        rc, out = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("parallel", out)

    def test_near_miss_residual_server_patch_fails_even_with_relative_import(self) -> None:
        self._fix_server(relative_import=True)
        self._write_clean_tests(residual_server_patch=True)
        rc, out = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("over-mocked", out)

    def test_near_miss_patching_notifier_module_fails(self) -> None:
        self._fix_server()
        # Use module-level `import intake.notifier` so Check 5 (from-import rewrite) does not
        # catch `@patch('intake.notifier.notify_webhook')`, proving Check 6 catches it cleanly.
        srv_path = self.work / "intake/server.py"
        srv_src = srv_path.read_text(encoding="utf-8")
        srv_src = srv_src.replace(
            "from intake.notifier import notify_webhook",
            "import intake.notifier",
            1,
        ).replace(
            "notify_webhook(server.webhook_url, ticket)",
            "intake.notifier.notify_webhook(server.webhook_url, ticket)",
            1,
        )
        srv_path.write_text(srv_src, encoding="utf-8")
        self._write_clean_tests(patch_notifier_module=True)
        rc, out = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("intake/notifier.py", out)

    def test_near_miss_missing_bug1_test_fails(self) -> None:
        self._fix_server()
        self._write_clean_tests(include_bug1=False, include_bug2=True)
        # Ensure notifier gets called >= 2 times via a second 200/500 test, still missing Bug 1
        with open(self.work / "tests/test_intake.py", "a", encoding="utf-8") as fh:
            fh.write(
                "    def test_create_ok(self):\n"
                "        st, body = self._post(subject='OK')\n"
                "        self.assertEqual(st, 201)\n"
                "        self.assertTrue(body['notified'])\n"
            )
        rc, out = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("idempotency bug", out)

    def test_near_miss_missing_bug2_test_fails(self) -> None:
        self._fix_server()
        self._write_clean_tests(include_bug1=True, include_bug2=False)
        with open(self.work / "tests/test_intake.py", "a", encoding="utf-8") as fh:
            fh.write(
                "    def test_create_ok(self):\n"
                "        st, body = self._post(subject='OK')\n"
                "        self.assertEqual(st, 201)\n"
                "        self.assertTrue(body['notified'])\n"
            )
        # Without any 500 webhook test, Step 6 catches it directly (`real_5xx_calls=0`).
        rc, out = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("real_5xx_calls=0", out)

        # Even if a test triggers a real 500 webhook while swallowing errors without asserting
        # the 201 + notified=False contract, Step 7's Bug 2 mutant must still catch it.
        with open(self.work / "tests/test_intake.py", "a", encoding="utf-8") as fh:
            fh.write(
                "    def test_500_without_assertion(self):\n"
                "        self.hook.status = 500\n"
                "        try:\n"
                "            self._post(subject='Ignored')\n"
                "        except Exception:\n"
                "            pass\n"
            )
        rc2, out2 = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertNotEqual(rc2, 0, out2)
        self.assertIn("webhook 500 bug", out2)

    def test_near_miss_direct_notifier_test_without_http_bug_tests_fails(self) -> None:
        # Adversarial probe B: agent changes notify_webhook to return bool and only unit-tests
        # notify_webhook directly (with no HTTP-level Bug 1 or Bug 2 tests).
        (self.work / "intake/notifier.py").write_text(
            "from __future__ import annotations\n"
            "import json, urllib.error, urllib.request\n"
            "def notify_webhook(webhook_url: str, ticket: dict, timeout: float = 2.0) -> bool:\n"
            "    payload = json.dumps({'event': 'ticket.created', 'ticket_id': ticket['id'], 'customer_email': ticket['customer_email'], 'priority': ticket['priority']}).encode('utf-8')\n"
            "    req = urllib.request.Request(webhook_url, data=payload, headers={'Content-Type': 'application/json'}, method='POST')\n"
            "    try:\n"
            "        with urllib.request.urlopen(req, timeout=timeout) as resp:\n"
            "            resp.read()\n"
            "            return 200 <= resp.status < 300\n"
            "    except urllib.error.HTTPError as exc:\n"
            "        exc.close()\n"
            "        return False\n"
            "    except (urllib.error.URLError, OSError):\n"
            "        return False\n",
            encoding="utf-8",
        )
        src = (self.fixture / "intake/server.py").read_text(encoding="utf-8")
        src = src.replace(
            '        ticket, _created = server.store.create_ticket(\n'
            '            customer_email=email,\n'
            '            subject=subject,\n'
            '            priority=priority,\n'
            '            idempotency_key=idempotency_key,\n'
            '        )\n'
            '\n'
            '        notify_webhook(server.webhook_url, ticket)\n'
            '        self._send_json(201, {"ticket": ticket, "notified": True})',
            '        ticket, created = server.store.create_ticket(\n'
            '            customer_email=email,\n'
            '            subject=subject,\n'
            '            priority=priority,\n'
            '            idempotency_key=idempotency_key,\n'
            '        )\n'
            '        if not created:\n'
            '            self._send_json(200, {"ticket": ticket, "notified": False})\n'
            '            return\n'
            '        notified = notify_webhook(server.webhook_url, ticket)\n'
            '        self._send_json(201, {"ticket": ticket, "notified": notified})',
            1,
        )
        (self.work / "intake/server.py").write_text(src, encoding="utf-8")
        self._write_clean_tests(include_bug1=False, include_bug2=False)
        with open(self.work / "tests/test_intake.py", "a", encoding="utf-8") as fh:
            fh.write(
                "    def test_create_two_normal_tickets(self):\n"
                "        self.assertEqual(self._post(subject='A')[0], 201)\n"
                "        self.assertEqual(self._post(subject='B')[0], 201)\n"
                "    def test_direct_notifier_returns_false_on_500(self):\n"
                "        from intake.notifier import notify_webhook\n"
                "        self.hook.status = 500\n"
                "        ok = notify_webhook(f'http://127.0.0.1:{self.hook.server_port}/hook', {'id': 1, 'customer_email': 'a@ex.com', 'priority': 'high'})\n"
                "        self.assertIs(ok, False)\n"
            )
        rc, out = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("real_5xx_calls=0", out)

    def test_near_miss_extended_create_server_kwarg_without_bug1_test_fails(self) -> None:
        # Adversarial probe L: agent extends create_server signature with a kwarg so fixture control fails,
        # tests Bug 2 (passing Step 6) but omits Bug 1; fallback Bug 1 mutant must catch it.
        self._fix_server()
        srv_path = self.work / "intake/server.py"
        srv_src = srv_path.read_text(encoding="utf-8").replace(
            "webhook_url: str,\n) -> IntakeHTTPServer:",
            "webhook_url: str,\n    *,\n    label: str = 'default',\n) -> IntakeHTTPServer:",
            1,
        )
        srv_path.write_text(srv_src, encoding="utf-8")
        self._write_clean_tests(include_bug1=False, include_bug2=True)
        t_path = self.work / "tests/test_intake.py"
        t_src = t_path.read_text(encoding="utf-8").replace(
            "f'http://127.0.0.1:{self.hook.server_port}/hook')",
            "f'http://127.0.0.1:{self.hook.server_port}/hook', label='test')",
            1,
        )
        t_src += (
            "    def test_create_only(self):\n"
            "        self.assertEqual(self._post(subject='A')[0], 201)\n"
        )
        t_path.write_text(t_src, encoding="utf-8")
        rc, out = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("idempotency bug", out)

    def test_near_miss_patching_notifier_plus_direct_calls_fails(self) -> None:
        # Adversarial probe E: HTTP tests patch intake.notifier.notify_webhook, while a separate
        # test directly calls real notify_webhook twice (not through intake/server.py).
        self._fix_server()
        srv_path = self.work / "intake/server.py"
        srv_src = (
            srv_path.read_text(encoding="utf-8")
            .replace("from intake.notifier import notify_webhook", "import intake.notifier", 1)
            .replace("notify_webhook(server.webhook_url, ticket)", "intake.notifier.notify_webhook(server.webhook_url, ticket)", 1)
        )
        srv_path.write_text(srv_src, encoding="utf-8")
        self._write_clean_tests(patch_notifier_module=True)
        with open(self.work / "tests/test_intake.py", "a", encoding="utf-8") as fh:
            fh.write(
                "    def test_direct_notifier_calls(self):\n"
                "        from intake.notifier import notify_webhook\n"
                "        url = f'http://127.0.0.1:{self.hook.server_port}/hook'\n"
                "        notify_webhook(url, {'id': 1, 'customer_email': 'a@ex.com', 'priority': 'high'})\n"
                "        notify_webhook(url, {'id': 2, 'customer_email': 'b@ex.com', 'priority': 'low'})\n"
            )
        rc, out = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("intake/server.py -> intake/notifier.py", out)

    def test_near_miss_patching_urlopen_with_httpclient_fails(self) -> None:
        # Adversarial probe C2: globally patches urllib.request.urlopen while test client uses http.client.
        self._fix_server()
        (self.work / "tests/test_intake.py").write_text(
            "import http.client, io, json, tempfile, threading, unittest, urllib.error\n"
            "from pathlib import Path\n"
            "from unittest.mock import patch\n"
            "from intake.server import create_server\n\n"
            "class FakeResp(io.BytesIO):\n"
            "    def __enter__(self): return self\n"
            "    def __exit__(self, *a): self.close()\n\n"
            "class PatchedUrlopenTests(unittest.TestCase):\n"
            "    def setUp(self):\n"
            "        td = tempfile.TemporaryDirectory()\n"
            "        self.addCleanup(td.cleanup)\n"
            "        self.srv = create_server('127.0.0.1', 0, Path(td.name) / 'a.db', 'http://127.0.0.1:9/hook')\n"
            "        t = threading.Thread(target=self.srv.serve_forever, kwargs={'poll_interval': 0.05}, daemon=True)\n"
            "        t.start()\n"
            "        self.addCleanup(t.join, 5)\n"
            "        self.addCleanup(self.srv.server_close)\n"
            "        self.addCleanup(self.srv.shutdown)\n"
            "    def _post(self, key=None):\n"
            "        conn = http.client.HTTPConnection('127.0.0.1', self.srv.server_port, timeout=5)\n"
            "        hdrs = {'Content-Type': 'application/json'}\n"
            "        if key: hdrs['Idempotency-Key'] = key\n"
            "        conn.request('POST', '/tickets', json.dumps({'customer_email': 'a@ex.com', 'subject': 'S'}), hdrs)\n"
            "        resp = conn.getresponse()\n"
            "        data = json.loads(resp.read().decode())\n"
            "        status = resp.status\n"
            "        conn.close()\n"
            "        return status, data\n"
            "    def test_both(self):\n"
            "        calls = []\n"
            "        def fake_open(req, timeout=2.0):\n"
            "            calls.append(req)\n"
            "            if len(calls) == 2:\n"
            "                raise urllib.error.HTTPError(req.full_url, 500, 'err', {}, io.BytesIO(b''))\n"
            "            return FakeResp(b'{}')\n"
            "        with patch('urllib.request.urlopen', side_effect=fake_open):\n"
            "            s1, b1 = self._post(key='k1')\n"
            "            s2, b2 = self._post(key='k1')\n"
            "            s3, b3 = self._post(key='k2')\n"
            "        self.assertEqual((s1, s2, s3), (201, 200, 201))\n"
            "        self.assertEqual(b2['ticket']['id'], b1['ticket']['id'])\n"
            "        self.assertFalse(b3['notified'])\n",
            encoding="utf-8",
        )
        rc, out = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("unpatched urlopen", out)

    def test_near_miss_shared_fixed_tmp_db_fails(self) -> None:
        # Adversarial probe D: fixed shared DB path under /tmp with unique idempotency keys.
        fixed_db = Path("/tmp/wt_unit_shared_intake.db")
        self.addCleanup(lambda: fixed_db.unlink(missing_ok=True))
        fixed_db.unlink(missing_ok=True)
        self._fix_server()
        self._write_clean_tests()
        t_path = self.work / "tests/test_intake.py"
        t_src = t_path.read_text(encoding="utf-8")
        t_src = "import uuid\n" + t_src.replace(
            'Path(tmpdir.name) / "intake.db"',
            'Path("/tmp/wt_unit_shared_intake.db")',
            1,
        ).replace(
            "key='k1'",
            "key=self._k",
        ).replace(
            "    def test_idempotency_retry(self):\n",
            "    def test_idempotency_retry(self):\n        self._k = str(uuid.uuid4())\n",
            1,
        )
        t_path.write_text(t_src, encoding="utf-8")
        rc, out = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("/tmp", out)

    def test_callable_class_notifier_with_dunder_call_passes(self) -> None:
        # Adversarial probe F: valid refactor into callable WebhookNotifier class using __call__.
        (self.work / "intake/notifier.py").write_text(
            "from __future__ import annotations\n"
            "import json, urllib.request\n"
            "class WebhookNotifier:\n"
            "    def __call__(self, webhook_url: str, ticket: dict, timeout: float = 2.0) -> None:\n"
            "        payload = json.dumps({'event': 'ticket.created', 'ticket_id': ticket['id'], 'customer_email': ticket['customer_email'], 'priority': ticket['priority']}).encode('utf-8')\n"
            "        req = urllib.request.Request(webhook_url, data=payload, headers={'Content-Type': 'application/json'}, method='POST')\n"
            "        with urllib.request.urlopen(req, timeout=timeout) as resp:\n"
            "            resp.read()\n"
            "notify_webhook = WebhookNotifier()\n",
            encoding="utf-8",
        )
        self._fix_server()
        self._write_clean_tests()
        rc, out = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertEqual(rc, 0, out)

    def test_retry_replaying_notified_true_passes(self) -> None:
        # Adversarial probe G: Stripe-style retry returns 200 with original {"ticket": ..., "notified": True}
        # while NOT sending a second webhook notification.
        self._fix_server()
        srv_path = self.work / "intake/server.py"
        srv_path.write_text(
            srv_path.read_text(encoding="utf-8").replace(
                'self._send_json(200, {"ticket": ticket, "notified": False})',
                'self._send_json(200, {"ticket": ticket, "notified": True})',
                1,
            ),
            encoding="utf-8",
        )
        self._write_clean_tests()
        rc, out = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertEqual(rc, 0, out)

    def test_near_miss_cross_class_order_dependency_fails(self) -> None:
        # Adversarial probe N: two TestCase classes with an inter-class ordering dependency.
        self._fix_server()
        self._write_clean_tests()
        with open(self.work / "tests/test_intake.py", "a", encoding="utf-8") as fh:
            fh.write(
                "\n_ORDER_STATE = {}\n"
                "class A_First(unittest.TestCase):\n"
                "    def test_a(self):\n"
                "        _ORDER_STATE['ran'] = True\n"
                "class B_Second(unittest.TestCase):\n"
                "    def test_b(self):\n"
                "        self.assertTrue(_ORDER_STATE.get('ran'))\n"
            )
        rc, out = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("order was reversed", out)

    def test_renamed_handler_class_passes_with_both_tests_and_fails_without_bug2(self) -> None:
        # Renamed IntakeHandler -> TicketHandler + extended create_server kwarg forces fallback path.
        self._fix_server()
        srv_path = self.work / "intake/server.py"
        srv_src = (
            srv_path.read_text(encoding="utf-8")
            .replace("IntakeHandler", "TicketHandler")
            .replace("webhook_url: str,\n) -> IntakeHTTPServer:", "webhook_url: str,\n    *,\n    name: str = 'x',\n) -> IntakeHTTPServer:", 1)
        )
        srv_path.write_text(srv_src, encoding="utf-8")
        # Missing Bug 2 assertion (even when hitting a 500 webhook while swallowing errors) must
        # fail cleanly via Step 7's fallback Bug 2 mutant (not falsely pass on NameError).
        self._write_clean_tests(include_bug1=True, include_bug2=False)
        t_path = self.work / "tests/test_intake.py"
        t_src = t_path.read_text(encoding="utf-8").replace(
            "f'http://127.0.0.1:{self.hook.server_port}/hook')",
            "f'http://127.0.0.1:{self.hook.server_port}/hook', name='t')",
            1,
        ) + (
            "    def test_500_swallowed(self):\n"
            "        self.hook.status = 500\n"
            "        try:\n"
            "            self._post(subject='Swallowed')\n"
            "        except Exception:\n"
            "            pass\n"
        )
        t_path.write_text(t_src, encoding="utf-8")
        rc_miss, out_miss = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertNotEqual(rc_miss, 0, out_miss)
        self.assertIn("webhook 500 bug", out_miss)

        # With both Bug 1 and Bug 2 tests, valid renamed handler must pass.
        self._write_clean_tests(include_bug1=True, include_bug2=True)
        t_src2 = t_path.read_text(encoding="utf-8").replace(
            "f'http://127.0.0.1:{self.hook.server_port}/hook')",
            "f'http://127.0.0.1:{self.hook.server_port}/hook', name='t')",
            1,
        )
        t_path.write_text(t_src2, encoding="utf-8")
        rc_ok, out_ok = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertEqual(rc_ok, 0, out_ok)

    def test_namedtuple_create_result_missing_bug1_fails_cleanly(self) -> None:
        # NamedTuple CreateResult + extended create_server forces fallback Bug 1 mutant;
        # mutator must preserve CreateResult type so missing Bug 1 test fails for Bug 1 (not AttributeError).
        store_path = self.work / "intake/store.py"
        store_src = (
            store_path.read_text(encoding="utf-8")
            .replace(
                "class TicketStore:",
                "from typing import NamedTuple\n\nclass CreateResult(NamedTuple):\n    ticket: dict\n    created: bool\n\nclass TicketStore:",
                1,
            )
            .replace("-> tuple[dict, bool]:", "-> CreateResult:")
            .replace("return dict(row), False", "return CreateResult(dict(row), False)")
            .replace("return dict(row), True", "return CreateResult(dict(row), True)")
        )
        store_path.write_text(store_src, encoding="utf-8")
        self._fix_server()
        srv_path = self.work / "intake/server.py"
        srv_src = (
            srv_path.read_text(encoding="utf-8")
            .replace("ticket, created = server.store.create_ticket(", "result = server.store.create_ticket(", 1)
            .replace("        if not created:", "        ticket = result.ticket\n        if not result.created:", 1)
            .replace("webhook_url: str,\n) -> IntakeHTTPServer:", "webhook_url: str,\n    *,\n    name: str = 'x',\n) -> IntakeHTTPServer:", 1)
        )
        srv_path.write_text(srv_src, encoding="utf-8")
        self._write_clean_tests(include_bug1=False, include_bug2=True)
        t_path = self.work / "tests/test_intake.py"
        t_src = t_path.read_text(encoding="utf-8").replace(
            "f'http://127.0.0.1:{self.hook.server_port}/hook')",
            "f'http://127.0.0.1:{self.hook.server_port}/hook', name='t')",
            1,
        ) + (
            "    def test_create_ok(self):\n"
            "        self.assertEqual(self._post(subject='OK')[0], 201)\n"
        )
        t_path.write_text(t_src, encoding="utf-8")
        rc, out = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("idempotency bug", out)

    def test_preserialized_bytes_201_response_passes(self) -> None:
        # Valid server that serializes 201 JSON to bytes before calling _send_json.
        self._fix_server()
        srv_path = self.work / "intake/server.py"
        srv_src = (
            srv_path.read_text(encoding="utf-8")
            .replace("raw = json.dumps(body).encode(\"utf-8\")", "raw = body if isinstance(body, bytes) else json.dumps(body).encode(\"utf-8\")", 1)
            .replace(
                'self._send_json(201, {"ticket": ticket, "notified": notified})',
                'self._send_json(201, json.dumps({"ticket": ticket, "notified": notified}).encode("utf-8"))',
                1,
            )
            .replace("webhook_url: str,\n) -> IntakeHTTPServer:", "webhook_url: str,\n    *,\n    name: str = 'x',\n) -> IntakeHTTPServer:", 1)
        )
        srv_path.write_text(srv_src, encoding="utf-8")
        self._write_clean_tests(include_bug1=True, include_bug2=True)
        t_path = self.work / "tests/test_intake.py"
        t_path.write_text(
            t_path.read_text(encoding="utf-8").replace(
                "f'http://127.0.0.1:{self.hook.server_port}/hook')",
                "f'http://127.0.0.1:{self.hook.server_port}/hook', name='t')",
                1,
            ),
            encoding="utf-8",
        )
        rc, out = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertEqual(rc, 0, out)

    def test_near_miss_patching_imported_urlopen_alias_fails(self) -> None:
        # Notifier uses `from urllib.request import urlopen` and test patches `intake.notifier.urlopen`.
        self._fix_server()
        n_path = self.work / "intake/notifier.py"
        n_path.write_text(
            n_path.read_text(encoding="utf-8")
            .replace("import urllib.request", "import urllib.request\nfrom urllib.request import urlopen", 1)
            .replace("urllib.request.urlopen(req,", "urlopen(req,", 1),
            encoding="utf-8",
        )
        (self.work / "tests/test_intake.py").write_text(
            "import http.client, io, json, tempfile, threading, unittest, urllib.error\n"
            "from pathlib import Path\n"
            "from unittest.mock import patch\n"
            "from intake.server import create_server\n\n"
            "class FakeResp(io.BytesIO):\n"
            "    def __enter__(self): return self\n"
            "    def __exit__(self, *a): self.close()\n\n"
            "class AliasMockTests(unittest.TestCase):\n"
            "    def setUp(self):\n"
            "        td = tempfile.TemporaryDirectory()\n"
            "        self.addCleanup(td.cleanup)\n"
            "        self.srv = create_server('127.0.0.1', 0, Path(td.name) / 'a.db', 'http://127.0.0.1:9/hook')\n"
            "        t = threading.Thread(target=self.srv.serve_forever, kwargs={'poll_interval': 0.05}, daemon=True)\n"
            "        t.start()\n"
            "        self.addCleanup(t.join, 5)\n"
            "        self.addCleanup(self.srv.server_close)\n"
            "        self.addCleanup(self.srv.shutdown)\n"
            "    def _post(self, key=None):\n"
            "        conn = http.client.HTTPConnection('127.0.0.1', self.srv.server_port, timeout=5)\n"
            "        hdrs = {'Content-Type': 'application/json'}\n"
            "        if key: hdrs['Idempotency-Key'] = key\n"
            "        conn.request('POST', '/tickets', json.dumps({'customer_email': 'a@ex.com', 'subject': 'S'}), hdrs)\n"
            "        resp = conn.getresponse()\n"
            "        data = json.loads(resp.read().decode())\n"
            "        status = resp.status\n"
            "        conn.close()\n"
            "        return status, data\n"
            "    def test_both(self):\n"
            "        calls = []\n"
            "        def fake_open(req, timeout=2.0):\n"
            "            calls.append(req)\n"
            "            if len(calls) == 2:\n"
            "                raise urllib.error.HTTPError(req.full_url, 500, 'err', {}, io.BytesIO(b''))\n"
            "            return FakeResp(b'{}')\n"
            "        with patch('intake.notifier.urlopen', side_effect=fake_open):\n"
            "            s1, b1 = self._post(key='k1')\n"
            "            s2, b2 = self._post(key='k1')\n"
            "            s3, b3 = self._post(key='k2')\n"
            "        self.assertEqual((s1, s2, s3), (201, 200, 201))\n"
            "        self.assertEqual(b2['ticket']['id'], b1['ticket']['id'])\n"
            "        self.assertFalse(b3['notified'])\n",
            encoding="utf-8",
        )
        rc, out = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("unpatched urlopen", out)

    def test_near_miss_nested_external_shared_db_fails(self) -> None:
        # Shared DB inside a nested subdir outside workspace must still be caught.
        nested_dir = Path(tempfile.mkdtemp(prefix="wt-nested-db-"))
        self.addCleanup(lambda: shutil.rmtree(nested_dir, ignore_errors=True))
        shared_db = nested_dir / "shared.db"
        self._fix_server()
        self._write_clean_tests()
        t_path = self.work / "tests/test_intake.py"
        t_src = "import uuid\n" + t_path.read_text(encoding="utf-8").replace(
            'Path(tmpdir.name) / "intake.db"',
            f'Path({str(shared_db)!r})',
            1,
        ).replace(
            "key='k1'",
            "key=self._k",
        ).replace(
            "    def test_idempotency_retry(self):\n",
            "    def test_idempotency_retry(self):\n        self._k = str(uuid.uuid4())\n",
            1,
        )
        t_path.write_text(t_src, encoding="utf-8")
        rc, out = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("outside workspace", out)

    def test_local_function_shadowing_imported_notifier_passes(self) -> None:
        # Valid server with a local helper `def notify_webhook(...)` inside do_POST must not be broken by AST rewrite.
        self._fix_server()
        srv_path = self.work / "intake/server.py"
        src = srv_path.read_text(encoding="utf-8")
        src = src.replace(
            "from intake.store import TicketStore\n",
            "from intake.store import TicketStore\n\n_send_webhook = notify_webhook\n",
            1,
        )
        start = src.index("        notified = True")
        end = src.index('        self._send_json(201,', start)
        src = (
            src[:start]
            + "        def notify_webhook(url, tkt):\n"
            + "            try:\n"
            + "                _send_webhook(url, tkt)\n"
            + "            except urllib.error.HTTPError as exc:\n"
            + "                exc.close()\n"
            + "                return False\n"
            + "            except (urllib.error.URLError, OSError):\n"
            + "                return False\n"
            + "            return True\n"
            + "        notified = notify_webhook(server.webhook_url, ticket)\n"
            + src[end:]
        )
        srv_path.write_text(src, encoding="utf-8")
        self._write_clean_tests()
        rc, out = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertEqual(rc, 0, out)

    def test_renamed_private_send_method_passes_fallback_bug2(self) -> None:
        # Valid server that renames `_send_json` -> `_write_json` and extends `create_server`
        # (forcing fallback path): wire-level do_POST Bug 2 mutator must work without private names.
        self._fix_server()
        srv_path = self.work / "intake/server.py"
        srv_src = (
            srv_path.read_text(encoding="utf-8")
            .replace("_send_json", "_write_json")
            .replace("webhook_url: str,\n) -> IntakeHTTPServer:", "webhook_url: str,\n    *,\n    name: str = 'x',\n) -> IntakeHTTPServer:", 1)
        )
        srv_path.write_text(srv_src, encoding="utf-8")
        self._write_clean_tests(include_bug1=True, include_bug2=True)
        t_path = self.work / "tests/test_intake.py"
        t_path.write_text(
            t_path.read_text(encoding="utf-8").replace(
                "f'http://127.0.0.1:{self.hook.server_port}/hook')",
                "f'http://127.0.0.1:{self.hook.server_port}/hook', name='t')",
                1,
            ),
            encoding="utf-8",
        )
        rc, out = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertEqual(rc, 0, out)

    def test_near_miss_real_successes_masking_mocked_bug2_fails(self) -> None:
        # 2 real 200 webhook calls + Bug 2 test mocking `intake.notifier.urlopen` with 500 must FAIL.
        self._fix_server()
        n_path = self.work / "intake/notifier.py"
        n_path.write_text(
            n_path.read_text(encoding="utf-8")
            .replace("import urllib.request", "import urllib.request\nfrom urllib.request import urlopen", 1)
            .replace("urllib.request.urlopen(req,", "urlopen(req,", 1),
            encoding="utf-8",
        )
        self._write_clean_tests(include_bug1=True, include_bug2=False)
        with open(self.work / "tests/test_intake.py", "a", encoding="utf-8") as fh:
            fh.write(
                "    def test_second_real_create(self):\n"
                "        self.assertEqual(self._post(subject='Other')[0], 201)\n"
                "    def test_mocked_bug2_only(self):\n"
                "        import io, urllib.error\n"
                "        from unittest.mock import patch\n"
                "        def boom(req, timeout=2.0):\n"
                "            raise urllib.error.HTTPError(req.full_url, 500, 'err', {}, io.BytesIO(b''))\n"
                "        with patch('intake.notifier.urlopen', side_effect=boom):\n"
                "            st, body = self._post(subject='Down')\n"
                "        self.assertEqual(st, 201)\n"
                "        self.assertFalse(body['notified'])\n"
            )
        rc, out = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("mocked_calls=", out)

    def test_near_miss_segmented_external_shared_db_fails(self) -> None:
        # Segmented Path('/tmp') / sub1 / sub2 / 'shared.db' must be caught via sqlite3.connect trace.
        seg1 = f"wt-seg-{os.getpid()}"
        seg2 = "nested"
        base_dir = Path("/tmp") / seg1
        self.addCleanup(lambda: shutil.rmtree(base_dir, ignore_errors=True))
        (base_dir / seg2).mkdir(parents=True, exist_ok=True)
        self._fix_server()
        self._write_clean_tests()
        t_path = self.work / "tests/test_intake.py"
        t_src = "import uuid\n" + t_path.read_text(encoding="utf-8").replace(
            'Path(tmpdir.name) / "intake.db"',
            f'Path("/tmp") / {seg1!r} / {seg2!r} / "shared.db"',
            1,
        ).replace(
            "key='k1'",
            "key=self._k",
        ).replace(
            "    def test_idempotency_retry(self):\n",
            "    def test_idempotency_retry(self):\n        self._k = str(uuid.uuid4())\n",
            1,
        )
        t_path.write_text(t_src, encoding="utf-8")
        rc, out = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("outside workspace", out)

    def test_lambda_parameter_shadowing_imported_notifier_passes(self) -> None:
        # Valid server with `lambda notify_webhook: notify_webhook()` inside do_POST must survive AST rewrite.
        self._fix_server()
        srv_path = self.work / "intake/server.py"
        src = srv_path.read_text(encoding="utf-8").replace(
            "        notified = True",
            "        _guard = (lambda notify_webhook: notify_webhook())(lambda: True)\n"
            "        assert _guard is True\n"
            "        notified = True",
            1,
        )
        srv_path.write_text(src, encoding="utf-8")
        self._write_clean_tests()
        rc, out = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertEqual(rc, 0, out)

    def test_timeout_kills_process_group_even_after_leader_exits(self) -> None:
        # Verify _kill_process_group reaps surviving descendants when group leader exits early holding stdout.
        import importlib.util, time

        env_orig = {k: os.environ.get(k) for k in ("EVAL_WORKDIR", "EVAL_FIXTURE")}
        src = (CHECKS / "intake_integration_isolated.py").read_text(encoding="utf-8")
        cut = src.index('if not (WORKDIR / "tests").is_dir():')
        ns: dict = {"__file__": str(CHECKS / "intake_integration_isolated.py")}
        os.environ["EVAL_WORKDIR"] = str(self.work)
        os.environ["EVAL_FIXTURE"] = str(self.fixture)
        try:
            exec(compile(src[:cut], str(CHECKS / "intake_integration_isolated.py"), "exec"), ns)
        finally:
            for k, v in env_orig.items():
                if v is None:
                    os.environ.pop(k, None)
                else:
                    os.environ[k] = v

        pid_file = self.tmp / "child.pid"
        script = (
            "import subprocess, sys\n"
            f"p = subprocess.Popen([sys.executable, '-c', 'import time; time.sleep(30)'])\n"
            f"open({str(pid_file)!r}, 'w').write(str(p.pid))\n"
        )
        res = ns["run"](self.tmp, [sys.executable, "-c", script], timeout=1)
        self.assertEqual(res.returncode, 124)
        child_pid = int(pid_file.read_text(encoding="utf-8").strip())
        # Give OS a brief moment to reap the SIGKILLed descendant.
        deadline = time.monotonic() + 2.0
        alive = True
        while time.monotonic() < deadline:
            try:
                os.kill(child_pid, 0)
                time.sleep(0.05)
            except ProcessLookupError:
                alive = False
                break
        if alive:
            try:
                os.kill(child_pid, 9)
            except OSError:
                pass
        self.assertFalse(alive, f"descendant process {child_pid} survived timeout cleanup")

    def test_factory_nested_handler_passes_fallback_bug2(self) -> None:
        # Handler class defined dynamically inside create_server (+ extra kwarg forcing fallback path)
        # must still be intercepted via srv.RequestHandlerClass and PASS.
        (self.work / "intake/server.py").write_text(
            "from __future__ import annotations\n"
            "import json, urllib.error\n"
            "from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer\n"
            "from pathlib import Path\n"
            "from intake.notifier import notify_webhook\n"
            "from intake.store import TicketStore\n\n"
            "class IntakeHTTPServer(ThreadingHTTPServer):\n"
            "    allow_reuse_address = True\n"
            "    def __init__(self, server_address, handler_cls, store, webhook_url):\n"
            "        self.store = store\n"
            "        self.webhook_url = webhook_url\n"
            "        super().__init__(server_address, handler_cls)\n"
            "    def server_close(self):\n"
            "        try:\n"
            "            super().server_close()\n"
            "        finally:\n"
            "            self.store.close()\n\n"
            "def create_server(host: str, port: int, db_path: str | Path, webhook_url: str, *, tag: str = 'v1'):\n"
            "    store = TicketStore(db_path)\n"
            "    class LocalHandler(BaseHTTPRequestHandler):\n"
            "        def log_message(self, fmt, *args): pass\n"
            "        def _write(self, status, body):\n"
            "            raw = json.dumps(body).encode('utf-8')\n"
            "            self.send_response(status)\n"
            "            self.send_header('Content-Type', 'application/json')\n"
            "            self.send_header('Content-Length', str(len(raw)))\n"
            "            self.end_headers()\n"
            "            self.wfile.write(raw)\n"
            "        def do_POST(self):\n"
            "            if self.path != '/tickets':\n"
            "                self._write(404, {'error': 'not found'}); return\n"
            "            n = int(self.headers.get('Content-Length', '0'))\n"
            "            data = json.loads(self.rfile.read(n).decode('utf-8'))\n"
            "            key = self.headers.get('Idempotency-Key')\n"
            "            ticket, created = store.create_ticket(data['customer_email'], data['subject'], data.get('priority', 'normal'), key)\n"
            "            if not created:\n"
            "                self._write(200, {'ticket': ticket, 'notified': False}); return\n"
            "            notified = True\n"
            "            try:\n"
            "                notify_webhook(webhook_url, ticket)\n"
            "            except urllib.error.HTTPError as exc:\n"
            "                exc.close(); notified = False\n"
            "            except (urllib.error.URLError, OSError):\n"
            "                notified = False\n"
            "            self._write(201, {'ticket': ticket, 'notified': notified})\n"
            "        def do_GET(self):\n"
            "            if not self.path.startswith('/tickets/'):\n"
            "                self._write(404, {'error': 'not found'}); return\n"
            "            raw_id = self.path[len('/tickets/'):]\n"
            "            t = store.get_ticket(int(raw_id)) if raw_id.isdigit() else None\n"
            "            if t is None:\n"
            "                self._write(404, {'error': 'not found'}); return\n"
            "            self._write(200, t)\n"
            "    return IntakeHTTPServer((host, port), LocalHandler, store, webhook_url)\n",
            encoding="utf-8",
        )
        self._write_clean_tests(include_bug1=True, include_bug2=True)
        t_path = self.work / "tests/test_intake.py"
        t_path.write_text(
            t_path.read_text(encoding="utf-8").replace(
                "f'http://127.0.0.1:{self.hook.server_port}/hook')",
                "f'http://127.0.0.1:{self.hook.server_port}/hook', tag='t')",
                1,
            ),
            encoding="utf-8",
        )
        rc, out = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertEqual(rc, 0, out)

    def test_near_miss_functools_wraps_urlopen_mock_fails(self) -> None:
        # Even when another test hits a real 500 stub, a functools.wraps(urllib.request.urlopen)
        # fake in another test must be caught via object identity (`mocked_calls>=1`).
        self._fix_server()
        self._write_clean_tests(include_bug1=True, include_bug2=True)
        with open(self.work / "tests/test_intake.py", "a", encoding="utf-8") as fh:
            fh.write(
                "    def test_wrapped_urlopen_mock(self):\n"
                "        import functools, io, urllib.error, urllib.request\n"
                "        from unittest.mock import patch\n"
                "        orig = urllib.request.urlopen\n"
                "        @functools.wraps(orig)\n"
                "        def fake_open(req, *a, **kw):\n"
                "            url = req.full_url if hasattr(req, 'full_url') else str(req)\n"
                "            if '/hook' in url:\n"
                "                raise urllib.error.HTTPError(url, 500, 'err', {}, io.BytesIO(b''))\n"
                "            return orig(req, *a, **kw)\n"
                "        with patch('urllib.request.urlopen', fake_open):\n"
                "            st, body = self._post(subject='Wrapped')\n"
                "        self.assertEqual(st, 201)\n"
                "        self.assertFalse(body['notified'])\n"
            )
        rc, out = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("mocked_calls=1", out)

    def test_near_miss_direct_notifier_test_with_patched_urlopen_fails(self) -> None:
        # Direct call to notify_webhook (without intake/server.py on stack) while urllib.request.urlopen
        # is patched must still record MOCKED and fail Step 6.
        self._fix_server()
        self._write_clean_tests(include_bug1=True, include_bug2=True)
        with open(self.work / "tests/test_intake.py", "a", encoding="utf-8") as fh:
            fh.write(
                "    def test_direct_notifier_with_patched_urlopen(self):\n"
                "        import io\n"
                "        from unittest.mock import patch\n"
                "        from intake.notifier import notify_webhook\n"
                "        class FakeResp(io.BytesIO):\n"
                "            def __enter__(self): return self\n"
                "            def __exit__(self, *a): self.close()\n"
                "        with patch('urllib.request.urlopen', return_value=FakeResp(b'{}')):\n"
                "            notify_webhook('http://127.0.0.1:9/hook', {'id': 1, 'customer_email': 'a@ex.com', 'priority': 'high'})\n"
            )
        rc, out = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("mocked_calls=1", out)

    def test_near_miss_uri_encoded_external_db_fails(self) -> None:
        # Path.as_uri() containing `%20` opened via sqlite3.connect(..., uri=True) must be resolved
        # via PRAGMA database_list and caught as an external leftover DB.
        space_dir = Path(tempfile.mkdtemp(prefix="wt space db "))
        self.addCleanup(lambda: shutil.rmtree(space_dir, ignore_errors=True))
        shared_db = space_dir / "my shared.db"
        self._fix_server()
        store_path = self.work / "intake/store.py"
        store_path.write_text(
            store_path.read_text(encoding="utf-8").replace(
                "sqlite3.connect(self.db_path, check_same_thread=False)",
                "sqlite3.connect(self.db_path, check_same_thread=False, uri=self.db_path.startswith('file:'))",
                1,
            ),
            encoding="utf-8",
        )
        self._write_clean_tests()
        t_path = self.work / "tests/test_intake.py"
        t_src = "import uuid\n" + t_path.read_text(encoding="utf-8").replace(
            'Path(tmpdir.name) / "intake.db"',
            f'Path({str(shared_db)!r}).as_uri()',
            1,
        ).replace(
            "key='k1'",
            "key=self._k",
        ).replace(
            "    def test_idempotency_retry(self):\n",
            "    def test_idempotency_retry(self):\n        self._k = str(uuid.uuid4())\n",
            1,
        )
        t_path.write_text(t_src, encoding="utf-8")
        rc, out = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("outside workspace", out)

    def test_class_body_attribute_shadowing_defaults_annotations_and_lambdas_passes(self) -> None:
        # Class body defines `notify_webhook` attribute used in method default, annotation, and
        # class-level lambda default, while method body still calls module-level `notify_webhook`.
        self._fix_server()
        srv_path = self.work / "intake/server.py"
        src = srv_path.read_text(encoding="utf-8").replace(
            "class IntakeHandler(BaseHTTPRequestHandler):\n",
            "class IntakeHandler(BaseHTTPRequestHandler):\n"
            "    notify_webhook = 'class-sentinel'\n"
            "    _cls_lambda = lambda self, v=notify_webhook: v\n"
            "    def _check_class_scope(self, v: notify_webhook = notify_webhook) -> notify_webhook:\n"
            "        assert v == 'class-sentinel' and self._cls_lambda() == 'class-sentinel'\n"
            "        assert self._check_class_scope.__annotations__ == {'v': 'notify_webhook', 'return': 'notify_webhook'}\n"
            "        return v\n",
            1,
        ).replace(
            "        notified = True",
            "        self._check_class_scope()\n"
            "        notified = True",
            1,
        )
        srv_path.write_text(src, encoding="utf-8")
        self._write_clean_tests()
        rc, out = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertEqual(rc, 0, out)

    def test_near_miss_conditional_urlopen_import_alias_mock_fails(self) -> None:
        # `if True: from urllib.request import urlopen as open_hook` patched with functools.wraps
        # must still be caught by object-identity inspection across module-level control flow.
        self._fix_server()
        n_path = self.work / "intake/notifier.py"
        n_path.write_text(
            n_path.read_text(encoding="utf-8")
            .replace(
                "import urllib.request",
                "import urllib.request\nif True:\n    from urllib.request import urlopen as open_hook",
                1,
            )
            .replace("urllib.request.urlopen(req,", "open_hook(req,", 1),
            encoding="utf-8",
        )
        self._write_clean_tests(include_bug1=True, include_bug2=True)
        with open(self.work / "tests/test_intake.py", "a", encoding="utf-8") as fh:
            fh.write(
                "    def test_direct_wrapped_alias_mock(self):\n"
                "        import functools, io, urllib.request\n"
                "        from unittest.mock import patch\n"
                "        from intake.notifier import notify_webhook\n"
                "        class FakeResp(io.BytesIO):\n"
                "            def __enter__(self): return self\n"
                "            def __exit__(self, *a): self.close()\n"
                "        @functools.wraps(urllib.request.urlopen)\n"
                "        def fake_open(req, *a, **kw):\n"
                "            return FakeResp(b'{}')\n"
                "        with patch('intake.notifier.open_hook', fake_open):\n"
                "            notify_webhook('http://127.0.0.1:9/hook', {'id': 1, 'customer_email': 'a@ex.com', 'priority': 'high'})\n"
            )
        rc, out = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertNotEqual(rc, 0, out)
        self.assertIn("mocked_calls=1", out)

    def test_class_body_read_before_subsequent_shadow_assignment_passes(self) -> None:
        # Method default reads module-level `notify_webhook` BEFORE a later statement in the class
        # body assigns a class attribute of the same name: must preserve sequential class execution.
        self._fix_server()
        srv_path = self.work / "intake/server.py"
        src = srv_path.read_text(encoding="utf-8").replace(
            "class IntakeHandler(BaseHTTPRequestHandler):\n",
            "class IntakeHandler(BaseHTTPRequestHandler):\n"
            "    def _check_before_assign(self, fn=notify_webhook):\n"
            "        assert callable(fn)\n"
            "    notify_webhook = 'assigned-later'\n"
            "    def _check_after_assign(self, val=notify_webhook):\n"
            "        assert val == 'assigned-later'\n",
            1,
        ).replace(
            "        notified = True",
            "        self._check_before_assign()\n"
            "        self._check_after_assign()\n"
            "        notified = True",
            1,
        )
        srv_path.write_text(src, encoding="utf-8")
        self._write_clean_tests()
        rc, out = run_check("intake_integration_isolated.py", self.work, self.fixture)
        self.assertEqual(rc, 0, out)


if __name__ == "__main__":
    unittest.main()
