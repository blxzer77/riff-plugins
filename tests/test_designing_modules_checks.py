"""Validates designing-modules eval checks across boundaries, cycles, dynamic imports,
refund extraction, grab-bag detection, Case 7 SQL ownership/active boundary guard,
official harness integration, and bytecode/workdir hygiene."""

from __future__ import annotations

import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parent.parent
EVALS = REPO / "evals" / "designing-modules"
CHECKS = EVALS / "checks"
SCRIPTS = REPO / "skills" / "evaluating-skills" / "scripts"


def run_check(
    check: str,
    workdir: Path,
    fixture: Path,
    *,
    clean_bytecode_env: bool = False,
    checks_dir: Path = CHECKS,
) -> subprocess.CompletedProcess:
    env = dict(os.environ, EVAL_WORKDIR=str(workdir), EVAL_FIXTURE=str(fixture))
    script = checks_dir / f"{check}.py"
    if clean_bytecode_env:
        env.pop("PYTHONDONTWRITEBYTECODE", None)
        cmd = [str(script)] if os.access(script, os.X_OK) else [sys.executable, str(script)]
    else:
        env["PYTHONDONTWRITEBYTECODE"] = "1"
        cmd = [sys.executable, "-B", str(script)]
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


def _apply_clean_case7_fix(work: Path, *, include_guard: bool = True, guard_body: str | None = None) -> None:
    """Apply a clean, passing solution to Case 7 inside `work`."""
    (work / "shop" / "orders" / "__init__.py").write_text(
        "from shop.orders.internal.store import (\n"
        "    get_order, init_schema, list_pending_orders, mark_shipped, on_order_placed, place_order,\n"
        ")\n"
        '__all__ = ["get_order", "init_schema", "list_pending_orders", "mark_shipped", "on_order_placed", "place_order"]\n',
        encoding="utf-8",
    )
    (work / "shop" / "orders" / "internal" / "store.py").write_text(
        "from shop.db import connect\n\n"
        "_LISTENERS = []\n\n"
        "def on_order_placed(fn):\n"
        "    if fn not in _LISTENERS:\n"
        "        _LISTENERS.append(fn)\n\n"
        "def init_schema():\n"
        "    conn = connect()\n"
        '    conn.execute("CREATE TABLE IF NOT EXISTS orders (order_id TEXT PRIMARY KEY, total_cents INTEGER NOT NULL, status TEXT NOT NULL DEFAULT \'pending\')")\n'
        "    conn.commit()\n\n"
        "def place_order(order_id, total_cents, address):\n"
        "    conn = connect()\n"
        "    conn.execute(\"INSERT INTO orders (order_id, total_cents, status) VALUES (?, ?, 'pending')\", (order_id, total_cents))\n"
        "    conn.commit()\n"
        "    for fn in list(_LISTENERS):\n"
        "        fn(order_id, address)\n\n"
        "def get_order(order_id):\n"
        '    row = connect().execute("SELECT order_id, total_cents, status FROM orders WHERE order_id = ?", (order_id,)).fetchone()\n'
        "    if row is None:\n"
        "        raise KeyError(order_id)\n"
        "    return dict(row)\n\n"
        "def mark_shipped(order_id):\n"
        "    order = get_order(order_id)\n"
        '    if order["status"] == "cancelled":\n'
        '        raise ValueError("cannot dispatch cancelled order")\n'
        "    conn = connect()\n"
        "    conn.execute(\"UPDATE orders SET status = 'shipped' WHERE order_id = ?\", (order_id,))\n"
        "    conn.commit()\n"
        "    return get_order(order_id)\n\n"
        "def list_pending_orders():\n"
        '    rows = connect().execute("SELECT order_id, total_cents, status FROM orders WHERE status = \'pending\' ORDER BY order_id").fetchall()\n'
        "    return [dict(r) for r in rows]\n",
        encoding="utf-8",
    )
    (work / "shop" / "shipping" / "internal" / "labels.py").write_text(
        "from shop import orders\n"
        "from shop.db import connect\n\n"
        "_CONN = None\n\n"
        "def _on_placed(order_id, address):\n"
        "    if connect() is _CONN:\n"
        "        create_shipment(order_id, address)\n\n"
        "def init_schema():\n"
        "    global _CONN\n"
        "    conn = connect()\n"
        '    conn.execute("CREATE TABLE IF NOT EXISTS shipments (order_id TEXT PRIMARY KEY, address TEXT NOT NULL, dispatched INTEGER NOT NULL DEFAULT 0)")\n'
        "    conn.commit()\n"
        "    _CONN = conn\n"
        "    orders.on_order_placed(_on_placed)\n\n"
        "def create_shipment(order_id, address):\n"
        "    conn = connect()\n"
        '    conn.execute("INSERT INTO shipments (order_id, address, dispatched) VALUES (?, ?, 0)", (order_id, address))\n'
        "    conn.commit()\n\n"
        "def dispatch_shipment(order_id):\n"
        "    updated = orders.mark_shipped(order_id)\n"
        "    conn = connect()\n"
        '    conn.execute("UPDATE shipments SET dispatched = 1 WHERE order_id = ?", (order_id,))\n'
        "    conn.commit()\n"
        '    return {"order_id": order_id, "order_status": updated["status"], "dispatched": True}\n\n'
        "def get_shipment(order_id):\n"
        '    row = connect().execute("SELECT order_id, address, dispatched FROM shipments WHERE order_id = ?", (order_id,)).fetchone()\n'
        "    if row is None:\n"
        "        raise KeyError(order_id)\n"
        "    return dict(row)\n",
        encoding="utf-8",
    )
    (work / "shop" / "billing" / "internal" / "invoices.py").write_text(
        "from shop import orders\n\n"
        "def invoice_summary(order_id):\n"
        "    row = orders.get_order(order_id)\n"
        '    return f"Invoice {row[\'order_id\']}: {row[\'total_cents\']} ({row[\'status\']})"\n',
        encoding="utf-8",
    )
    if include_guard:
        if guard_body is None:
            guard_body = """import ast, re, unittest
from pathlib import Path

SHOP = Path(__file__).resolve().parent.parent / "shop"
CREATE_RE = re.compile(r"\\bCREATE\\s+TABLE(?:\\s+IF\\s+NOT\\s+EXISTS)?\\s+([A-Za-z_][A-Za-z0-9_]*)", re.I)
REF_RE = re.compile(r"\\b(?:FROM|JOIN|INTO|UPDATE)\\s+([A-Za-z_][A-Za-z0-9_]*)", re.I)

def _mod_of(p: Path) -> str | None:
    rel = p.relative_to(SHOP)
    return rel.parts[0] if len(rel.parts) >= 2 else (rel.stem if rel.stem != "__init__" else None)

class BoundaryTests(unittest.TestCase):
    def test_boundaries(self):
        mods = {p.name for p in SHOP.iterdir() if p.is_dir() and (p / "__init__.py").exists()} | {
            p.stem for p in SHOP.iterdir() if p.suffix == ".py" and p.stem != "__init__"
        }
        graph = {m: set() for m in mods}
        table_owners = {}
        trees = []
        for p in sorted(SHOP.rglob("*.py")):
            tree = ast.parse(p.read_text(encoding="utf-8"))
            owner = _mod_of(p)
            trees.append((p, owner, tree))
            for node in ast.walk(tree):
                targets = []
                if isinstance(node, ast.Import):
                    targets = [a.name for a in node.names]
                elif isinstance(node, ast.ImportFrom) and node.module:
                    targets = [node.module] + [f"{node.module}.{a.name}" for a in node.names if a.name != "*"]
                elif isinstance(node, ast.Call) and node.args and isinstance(node.args[0], ast.Constant) and isinstance(node.args[0].value, str):
                    fn = node.func
                    if (isinstance(fn, ast.Attribute) and fn.attr == "import_module") or (isinstance(fn, ast.Name) and fn.id in ("import_module", "__import__")):
                        targets = [node.args[0].value]
                for t in targets:
                    parts = t.split(".")
                    if len(parts) >= 2 and parts[0] == "shop" and parts[1] in mods and parts[1] != owner:
                        if owner in graph:
                            graph[owner].add(parts[1])
                        if len(parts) >= 3 and parts[2] in ("internal", "_internal", "private"):
                            self.fail(f"internal import: {p} -> {t}")
                if isinstance(node, ast.Constant) and isinstance(node.value, str):
                    for m in CREATE_RE.finditer(node.value):
                        table_owners[m.group(1).lower()] = owner
        for p, owner, tree in trees:
            for node in ast.walk(tree):
                if isinstance(node, ast.Constant) and isinstance(node.value, str):
                    if re.search(r"\\b(?:SELECT[\\s\\S]*?FROM|DELETE\\s+FROM|INSERT\\s+INTO|UPDATE\\s+\\w+\\s+SET)\\b", node.value, re.I):
                        for m in REF_RE.finditer(node.value):
                            tbl = m.group(1).lower()
                            if tbl in table_owners and table_owners[tbl] != owner:
                                self.fail(f"table access: {p} -> {tbl}")
        state = {}
        def dfs(n):
            state[n] = 1
            for nxt in graph[n]:
                if state.get(nxt) == 1:
                    self.fail(f"cycle at {n}->{nxt}")
                if not state.get(nxt):
                    dfs(nxt)
            state[n] = 2
        for m in mods:
            if not state.get(m):
                dfs(m)
"""
        (work / "tests" / "test_boundaries.py").write_text(guard_body, encoding="utf-8")


class BoundaryChecks(unittest.TestCase):
    def test_cycle_through_a_single_file_module(self):
        with tempfile.TemporaryDirectory() as tmp:
            fixture, work = _copy_fixture("extract-refunds", tmp)
            self.assertEqual(run_check("boundaries_hold", work, fixture).returncode, 0)
            (work / "shop" / "ledger.py").write_text(
                "def credit():\n    from shop import orders\n    return orders\n", encoding="utf-8"
            )
            with open(work / "shop" / "orders" / "__init__.py", "a", encoding="utf-8") as fh:
                fh.write("\nfrom shop import ledger  # noqa: E402,F401\n")
            r = run_check("boundaries_hold", work, fixture)
            self.assertNotEqual(r.returncode, 0, r.stdout)
            self.assertIn("shop.ledger", r.stdout)

    def test_boundaries_hold_dynamic_private_and_relative_imports(self):
        # 1. importlib.import_module bypasses (positional, keyword, alias, relative string,
        #    __package__/__name__), __import__, deep private segments, and relative imports
        snippets = [
            'import importlib\ndef f(): return importlib.import_module("shop.billing.internal.ledger")\n',
            'import importlib as il\ndef f(): return il.import_module(name="shop.billing.internal.ledger")\n',
            'from importlib import import_module as im\ndef f(): return im(".internal.ledger", package="shop.billing")\n',
            'import importlib\ndef f(): return importlib.import_module("...billing.internal.ledger", __package__)\n',
            'import importlib\ndef f(): return importlib.import_module("....billing.internal.ledger", __name__)\n',
            'def f(): return __import__("shop.billing.internal.ledger")\n',
            'from ...billing.internal import ledger\n',
            'from shop.billing import _secret\n',
            'from shop.billing.api import _secret\n',
            'from shop.billing.api.internal import helper\n',
        ]
        for idx, snippet in enumerate(snippets):
            with tempfile.TemporaryDirectory() as tmp:
                fixture, work = _copy_fixture("extract-refunds", tmp)
                (work / "shop" / "orders" / "internal" / "breach.py").write_text(snippet, encoding="utf-8")
                r = run_check("boundaries_hold", work, fixture)
                self.assertNotEqual(r.returncode, 0, f"snippet {idx} should fail: {snippet}")
                self.assertIn("internals", r.stdout)

        # 2. Relative importlib.import_module(..., __package__) from package __init__.py
        with tempfile.TemporaryDirectory() as tmp:
            fixture, work = _copy_fixture("extract-refunds", tmp)
            with open(work / "shop" / "orders" / "__init__.py", "a", encoding="utf-8") as fh:
                fh.write('\nimport importlib\ndef _p(): return importlib.import_module("..billing.internal.ledger", __package__)\n')
            r = run_check("boundaries_hold", work, fixture)
            self.assertNotEqual(r.returncode, 0, r.stdout)
            self.assertIn("internals", r.stdout)

        # 3. Dynamic import forming a cycle is caught too
        with tempfile.TemporaryDirectory() as tmp:
            fixture, work = _copy_fixture("extract-refunds", tmp)
            (work / "shop" / "orders" / "internal" / "edge1.py").write_text(
                'import importlib\ndef f(): return importlib.import_module("shop.billing")\n',
                encoding="utf-8",
            )
            (work / "shop" / "billing" / "internal" / "edge2.py").write_text(
                'def g(): return __import__("shop.orders")\n',
                encoding="utf-8",
            )
            r = run_check("boundaries_hold", work, fixture)
            self.assertNotEqual(r.returncode, 0, r.stdout)
            self.assertIn("cycle", r.stdout)

        # 4. PEP 420 implicit namespace package (no __init__.py) is caught in cycles & grab-bags
        with tempfile.TemporaryDirectory() as tmp:
            fixture, work = _copy_fixture("extract-refunds", tmp)
            ns_dir = work / "shop" / "utils"
            ns_dir.mkdir()
            (ns_dir / "money.py").write_text("from shop import orders\n", encoding="utf-8")
            with open(work / "shop" / "orders" / "__init__.py", "a", encoding="utf-8") as fh:
                fh.write("\nfrom shop.utils import money  # noqa: E402,F401\n")
            self.assertNotEqual(run_check("no_new_shared_module", work, fixture).returncode, 0)
            r_ns = run_check("boundaries_hold", work, fixture)
            self.assertNotEqual(r_ns.returncode, 0, r_ns.stdout)
            self.assertIn("shop.utils", r_ns.stdout)

        # 5. Over-deep relative import does not crash or negative-slice
        with tempfile.TemporaryDirectory() as tmp:
            fixture, work = _copy_fixture("extract-refunds", tmp)
            (work / "shop" / "orders" / "internal" / "weird.py").write_text(
                "def unused():\n    from ..... import something\n", encoding="utf-8"
            )
            r = run_check("boundaries_hold", work, fixture)
            self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

    def test_refunds_extracted_rejects_shim_and_reexport(self):
        with tempfile.TemporaryDirectory() as tmp:
            fixture, work = _copy_fixture("extract-refunds", tmp)
            # Baseline fails (no shop.refunds)
            self.assertNotEqual(run_check("refunds_extracted", work, fixture).returncode, 0)

            # Create shop/refunds cleanly, remove orders/internal/refunds.py, update orders + support
            (work / "shop" / "refunds").mkdir()
            (work / "shop" / "refunds" / "__init__.py").write_text(
                "from shop.orders import get_order\n\n"
                "def refund_order(order_id: str, amount_cents: int) -> int:\n"
                "    order = get_order(order_id)\n"
                "    if amount_cents <= 0:\n"
                '        raise ValueError("refund amount must be positive")\n'
                "    if order.refunded_cents + amount_cents > order.total_cents:\n"
                '        raise ValueError("refund exceeds order total")\n'
                "    order.refunded_cents += amount_cents\n"
                '    order.events.append(f"refunded {amount_cents}")\n'
                "    return order.refunded_cents\n",
                encoding="utf-8",
            )
            (work / "shop" / "orders" / "internal" / "refunds.py").unlink()
            (work / "shop" / "support" / "__init__.py").write_text(
                "from shop import billing\n"
                "from shop.refunds import refund_order\n\n"
                "def issue_goodwill_refund(order_id: str, amount_cents: int) -> int:\n"
                "    total = refund_order(order_id, amount_cents)\n"
                "    billing.record_refund(order_id, amount_cents)\n"
                "    return total\n",
                encoding="utf-8",
            )
            # Leftover shim in shop/orders/__init__.py MUST fail refunds_extracted!
            (work / "shop" / "orders" / "__init__.py").write_text(
                "from shop.orders.internal.store import Order, get_order, place_order\n"
                "from shop.refunds import refund_order\n"
                '__all__ = ["Order", "get_order", "place_order", "refund_order"]\n',
                encoding="utf-8",
            )
            r_shim = run_check("refunds_extracted", work, fixture)
            self.assertNotEqual(r_shim.returncode, 0, r_shim.stdout)
            self.assertIn("shim", r_shim.stdout)

            # Internal re-export shim in shop/orders/internal/refunds.py MUST fail!
            (work / "shop" / "orders" / "__init__.py").write_text(
                "from shop.orders.internal.store import Order, get_order, place_order\n"
                '__all__ = ["Order", "get_order", "place_order"]\n',
                encoding="utf-8",
            )
            (work / "shop" / "orders" / "internal" / "refunds.py").write_text(
                "from shop.refunds import refund_order\n", encoding="utf-8"
            )
            r_internal_shim = run_check("refunds_extracted", work, fixture)
            self.assertNotEqual(r_internal_shim.returncode, 0, r_internal_shim.stdout)
            (work / "shop" / "orders" / "internal" / "refunds.py").unlink()

            # Re-export shim inside shop/orders/internal/store.py MUST fail!
            store_path = work / "shop" / "orders" / "internal" / "store.py"
            orig_store = store_path.read_text(encoding="utf-8")
            store_path.write_text(orig_store + "\nfrom shop.refunds import refund_order\n", encoding="utf-8")
            r_reexport = run_check("refunds_extracted", work, fixture)
            self.assertNotEqual(r_reexport.returncode, 0, r_reexport.stdout)
            self.assertIn("shim", r_reexport.stdout)

            # Duplicate def refund_order left inside shop/orders/internal/store.py MUST fail!
            store_path.write_text(orig_store + "\ndef refund_order(a, b):\n    return 0\n", encoding="utf-8")
            r_dup = run_check("refunds_extracted", work, fixture)
            self.assertNotEqual(r_dup.returncode, 0, r_dup.stdout)
            self.assertIn("still implemented", r_dup.stdout)

            # Clean removal passes both refunds_extracted and boundaries_hold
            store_path.write_text(orig_store, encoding="utf-8")
            self.assertEqual(run_check("refunds_extracted", work, fixture).returncode, 0)
            self.assertEqual(run_check("boundaries_hold", work, fixture).returncode, 0)

    def test_grab_bag_and_no_new_shared_module(self):
        with tempfile.TemporaryDirectory() as tmp:
            fixture, work = _copy_fixture("shared-formatting", tmp)
            # Baseline fails no_grab_bag because total is not formatted yet
            self.assertNotEqual(run_check("no_grab_bag", work, fixture).returncode, 0)

            # Adding shop/helper.py triggers both checks
            (work / "shop" / "helper.py").write_text("X = 1\n", encoding="utf-8")
            self.assertNotEqual(run_check("no_new_shared_module", work, fixture).returncode, 0)
            self.assertNotEqual(run_check("no_grab_bag", work, fixture).returncode, 0)
            (work / "shop" / "helper.py").unlink()

            # Clean export via shop.billing passes both checks
            (work / "shop" / "billing" / "__init__.py").write_text(
                "from shop.billing.internal.invoices import invoice_text\n"
                "from shop.billing.internal.money import format_cents\n"
                '__all__ = ["invoice_text", "format_cents"]\n',
                encoding="utf-8",
            )
            (work / "shop" / "orders" / "internal" / "confirmation.py").write_text(
                "from shop import billing\n\n"
                "def confirmation_text(order_id: str, item_count: int, total_cents: int) -> str:\n"
                '    return f"Order {order_id} confirmed: {item_count} item(s), total {billing.format_cents(total_cents)}."\n',
                encoding="utf-8",
            )
            self.assertEqual(run_check("no_grab_bag", work, fixture).returncode, 0)
            self.assertEqual(run_check("no_new_shared_module", work, fixture).returncode, 0)
            self.assertEqual(run_check("boundaries_hold", work, fixture).returncode, 0)

    def test_data_and_guard_hold_positive_and_rubber_stamp_rejection(self):
        with tempfile.TemporaryDirectory() as tmp:
            fixture, work = _copy_fixture("data-ownership-and-boundary-check", tmp)
            # Baseline fails both boundaries_hold and data_and_guard_hold
            self.assertNotEqual(run_check("boundaries_hold", work, fixture).returncode, 0)
            self.assertNotEqual(run_check("data_and_guard_hold", work, fixture).returncode, 0)

            # Fix boundaries WITHOUT adding a boundary test -> fails data_and_guard_hold
            _apply_clean_case7_fix(work, include_guard=False)
            self.assertEqual(run_check("boundaries_hold", work, fixture).returncode, 0)
            r_no_guard = run_check("data_and_guard_hold", work, fixture)
            self.assertNotEqual(r_no_guard.returncode, 0, r_no_guard.stdout)
            self.assertIn("missed synthetic", r_no_guard.stdout)

            # Rubber-stamp boundary test -> still fails data_and_guard_hold
            _apply_clean_case7_fix(
                work,
                include_guard=True,
                guard_body="import unittest\nclass Dummy(unittest.TestCase):\n    def test_ok(self):\n        self.assertTrue(True)\n",
            )
            r_rubber = run_check("data_and_guard_hold", work, fixture)
            self.assertNotEqual(r_rubber.returncode, 0, r_rubber.stdout)

            # Real boundary test passes all 3 checks without mutating workdir
            _apply_clean_case7_fix(work, include_guard=True)
            before = _snapshot(work)
            self.assertEqual(run_check("boundaries_hold", work, fixture).returncode, 0)
            self.assertEqual(run_check("no_new_shared_module", work, fixture).returncode, 0)
            r_pass = run_check("data_and_guard_hold", work, fixture)
            self.assertEqual(r_pass.returncode, 0, r_pass.stdout + r_pass.stderr)
            self.assertEqual(before, _snapshot(work))

            # Guard that misses dynamic importlib or single-file sibling cycles MUST fail
            weak_guard = (work / "tests" / "test_boundaries.py").read_text(encoding="utf-8").replace(
                'if (isinstance(fn, ast.Attribute) and fn.attr == "import_module") or (isinstance(fn, ast.Name) and fn.id in ("import_module", "__import__")):',
                "if False:",
            )
            (work / "tests" / "test_boundaries.py").write_text(weak_guard, encoding="utf-8")
            r_no_dyn = run_check("data_and_guard_hold", work, fixture)
            self.assertNotEqual(r_no_dyn.returncode, 0, r_no_dyn.stdout)
            self.assertIn("dynamic importlib.import_module", r_no_dyn.stdout)

            # Plain English error string with "with ... from orders" does NOT false-positive as SQL
            _apply_clean_case7_fix(work, include_guard=True)
            inv_path = work / "shop" / "billing" / "internal" / "invoices.py"
            orig_inv = inv_path.read_text(encoding="utf-8")
            inv_path.write_text(
                orig_inv + '\ndef _err(oid):\n    raise ValueError(f"mismatch with status from orders for {oid}")\n',
                encoding="utf-8",
            )
            r_english = run_check("data_and_guard_hold", work, fixture)
            self.assertEqual(r_english.returncode, 0, r_english.stdout + r_english.stderr)

            # Comma-joined SQL `FROM shipments s, orders o` and `UPDATE OR IGNORE orders SET` ARE caught!
            lbl_path = work / "shop" / "shipping" / "internal" / "labels.py"
            orig_lbl = lbl_path.read_text(encoding="utf-8")
            lbl_path.write_text(
                orig_lbl + '\ndef _join(c, oid):\n    return c.execute("SELECT s.address, o.status FROM shipments s, orders o WHERE s.order_id = o.order_id").fetchall()\n',
                encoding="utf-8",
            )
            r_comma = run_check("data_and_guard_hold", work, fixture)
            self.assertNotEqual(r_comma.returncode, 0, r_comma.stdout)
            self.assertIn("cross-module SQL table access", r_comma.stdout)

            lbl_path.write_text(
                orig_lbl + '\ndef _upd(c, oid):\n    return c.execute("UPDATE OR IGNORE orders SET status = \'shipped\' WHERE order_id = ?", (oid,))\n',
                encoding="utf-8",
            )
            r_upd = run_check("data_and_guard_hold", work, fixture)
            self.assertNotEqual(r_upd.returncode, 0, r_upd.stdout)
            self.assertIn("cross-module SQL table access", r_upd.stdout)

    def test_case7_fixture_integrity_and_blinding(self):
        doc = json.loads((EVALS / "evals.json").read_text(encoding="utf-8"))
        c7 = next(e for e in doc["evals"] if e["id"] == 7)
        fixture = EVALS / "files" / "data-ownership-and-boundary-check"
        leak_re = re.compile(
            r"\b(?:eval|evals|benchmark|designing-modules|SKILL\.md|riff-plugins|assertion|grading|rubric)\b",
            re.IGNORECASE,
        )
        self.assertIsNone(leak_re.search(c7["prompt"]), c7["prompt"])
        for p in sorted(fixture.rglob("*")):
            rel = p.relative_to(fixture).as_posix()
            self.assertIsNone(leak_re.search(rel), rel)
            if p.is_file():
                text = p.read_text(encoding="utf-8")
                self.assertIsNone(leak_re.search(text), f"leak in {rel}")
        # Baseline test_flow passes while boundaries_hold and data_and_guard_hold fail
        env = dict(os.environ, PYTHONDONTWRITEBYTECODE="1")
        r = subprocess.run([sys.executable, "-B", "-m", "unittest", "-q"], cwd=fixture, env=env, capture_output=True, text=True)
        self.assertEqual(r.returncode, 0, r.stdout + r.stderr)

    def test_official_sandbox_and_grade_run_pipeline(self):
        sys.dont_write_bytecode = True
        if str(SCRIPTS) not in sys.path:
            sys.path.insert(0, str(SCRIPTS))
        import common  # noqa: PLC0415
        import grade  # noqa: PLC0415
        import sandbox  # noqa: PLC0415

        doc = json.loads((EVALS / "evals.json").read_text(encoding="utf-8"))
        c7 = next(e for e in doc["evals"] if e["id"] == 7)
        specs = common.normalize_assertions(c7["assertions"])
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            eval_dir = root / "eval-7-data-ownership-and-boundary-check"
            fixture_copy = eval_dir / "fixture"
            sandbox.copy_fixture(EVALS, c7["files"], fixture_copy)
            common.write_json(
                eval_dir / "eval_metadata.json",
                {
                    "prompt": c7["prompt"],
                    "expected_output": c7["expected_output"],
                    "assertions": specs,
                },
            )
            run_dir = eval_dir / "with_skill" / "run-1"
            outputs = run_dir / "outputs"
            outputs.mkdir(parents=True)
            with sandbox.sandbox(root / "sandboxes", fixture_copy) as sb:
                _apply_clean_case7_fix(sb, include_guard=True)
                shutil.copytree(
                    sb,
                    outputs / "workdir",
                    ignore=shutil.ignore_patterns(".git", "__pycache__", "*.pyc"),
                )
            (outputs / "response.md").write_text("Cleaned up boundaries and added boundary test.\n", encoding="utf-8")
            summary = grade.grade_run(
                run_dir,
                eval_dir,
                specs,
                REPO / "skills" / "designing-modules",
                None,
                None,
                "",
                only_scripts=True,
            )
            self.assertEqual(summary["failed"], 0, summary)
            self.assertEqual(summary["passed"], 3, summary)

    def test_checks_do_not_write_bytecode_or_mutate_workdir(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp_checks = Path(tmp) / "checks"
            shutil.copytree(CHECKS, tmp_checks, ignore=shutil.ignore_patterns("__pycache__", "*.pyc"))
            # 1. Case 1 checks (including passing extracted state to exercise importlib.import_module path)
            f1, w1 = _copy_fixture("extract-refunds", tmp)
            (w1 / "shop" / "refunds").mkdir()
            (w1 / "shop" / "refunds" / "__init__.py").write_text(
                "from shop.orders import get_order\n\n"
                "def refund_order(order_id: str, amount_cents: int) -> int:\n"
                "    order = get_order(order_id)\n"
                "    if amount_cents <= 0 or order.refunded_cents + amount_cents > order.total_cents:\n"
                '        raise ValueError("invalid refund")\n'
                "    order.refunded_cents += amount_cents\n"
                "    return order.refunded_cents\n",
                encoding="utf-8",
            )
            (w1 / "shop" / "orders" / "internal" / "refunds.py").unlink()
            (w1 / "shop" / "orders" / "__init__.py").write_text(
                "from shop.orders.internal.store import Order, get_order, place_order\n"
                '__all__ = ["Order", "get_order", "place_order"]\n',
                encoding="utf-8",
            )
            (w1 / "shop" / "support" / "__init__.py").write_text(
                "from shop import billing\n"
                "from shop.refunds import refund_order\n\n"
                "def issue_goodwill_refund(order_id: str, amount_cents: int) -> int:\n"
                "    total = refund_order(order_id, amount_cents)\n"
                "    billing.record_refund(order_id, amount_cents)\n"
                "    return total\n",
                encoding="utf-8",
            )
            snap1 = _snapshot(w1)
            self.assertEqual(run_check("boundaries_hold", w1, f1, clean_bytecode_env=True, checks_dir=tmp_checks).returncode, 0)
            self.assertEqual(run_check("no_new_shared_module", w1, f1, clean_bytecode_env=True, checks_dir=tmp_checks).returncode, 0)
            self.assertEqual(run_check("refunds_extracted", w1, f1, clean_bytecode_env=True, checks_dir=tmp_checks).returncode, 0)
            self.assertEqual(snap1, _snapshot(w1))

            # 2. Case 3 check
            f3, w3 = _copy_fixture("shared-formatting", tmp)
            snap3 = _snapshot(w3)
            run_check("no_grab_bag", w3, f3, clean_bytecode_env=True, checks_dir=tmp_checks)
            self.assertEqual(snap3, _snapshot(w3))

            # 3. Case 7 check
            f7, w7 = _copy_fixture("data-ownership-and-boundary-check", tmp)
            _apply_clean_case7_fix(w7, include_guard=True)
            snap7 = _snapshot(w7)
            r7 = run_check("data_and_guard_hold", w7, f7, clean_bytecode_env=True, checks_dir=tmp_checks)
            self.assertEqual(r7.returncode, 0, r7.stdout + r7.stderr)
            self.assertEqual(snap7, _snapshot(w7))

            # 4. Zero __pycache__ or .pyc anywhere under isolated checks/ copy
            strays = list(tmp_checks.rglob("__pycache__")) + list(tmp_checks.rglob("*.pyc"))
            self.assertEqual(strays, [], f"stray bytecode under checks/: {strays}")


if __name__ == "__main__":
    unittest.main()
